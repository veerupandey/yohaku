use crate::{knowledge::Knowledge, shell::digest};
use anyhow::{ensure, Context, Result};
use kageha_contracts::execution::{Control, ModelPort, ModelRequest, ToolContext, ToolReply};
use kageha_models::{HttpModel, ModelActivity};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};
use yohaku::{
    chat::{
        chat_image_previews, saved_image, GitHubFix, GitHubTarget, Session, TelegramDeliveryState,
        Turn, MAX_CHAT_TEXT,
    },
    ledger::{Ledger, StartRequest},
};

type TurnKey = (String, String);
type LiveTurn = Arc<LiveReply>;
type ActiveTurns = Arc<Mutex<HashMap<TurnKey, LiveTurn>>>;

pub(crate) struct RunProposal {
    pub session: String,
    pub turn: String,
    pub request: StartRequest,
    pub allow_parallel: bool,
}

pub(crate) struct RunContext {
    pub state: Value,
    pub previous_result: Option<(String, String)>,
    pub previous_reference_images: Vec<String>,
}

enum ChatAnswer {
    Text(String),
    Run {
        task: String,
        use_previous_result: bool,
        use_reference_images: Option<bool>,
    },
    GitHubFix(String),
}

#[derive(Default)]
struct LiveReply {
    text: Mutex<LiveText>,
    cancelled: AtomicBool,
}

#[derive(Default)]
struct LiveText {
    id: String,
    offset: usize,
    text: String,
}

impl LiveText {
    fn update(&mut self, id: String, offset: usize, text: &str) {
        if offset == 0 {
            self.id = id.clone();
            self.text.clear();
            self.offset = 0;
        }
        if self.id == id && self.offset == offset {
            self.offset += text.encode_utf16().count();
            let remaining = MAX_CHAT_TEXT - self.text.len();
            self.text
                .push_str(&text[..text.floor_char_boundary(text.len().min(remaining))]);
        }
    }
}

pub(crate) struct ChatWorker {
    model: Option<HttpModel>,
    fixture: bool,
    knowledge: Option<Arc<Knowledge>>,
    active: ActiveTurns,
    run_sender: mpsc::Sender<RunProposal>,
    runs: mpsc::Receiver<RunProposal>,
}

impl ChatWorker {
    pub fn new(model: Option<HttpModel>, fixture: bool, knowledge: Option<Arc<Knowledge>>) -> Self {
        let (run_sender, runs) = mpsc::channel();
        Self {
            model,
            fixture,
            knowledge,
            active: ActiveTurns::default(),
            run_sender,
            runs,
        }
    }

    pub fn start(
        &self,
        ledger: &Arc<Ledger>,
        session: Session,
        id: &str,
        prompt: &str,
        run: Option<RunContext>,
        images: Vec<String>,
        execution: Option<StartRequest>,
        verifier_configured: bool,
        shared_mcp: bool,
        github: Option<GitHubTarget>,
        delivery: Option<TelegramDeliveryState>,
        quote: Option<(&str, Option<&Turn>)>,
    ) -> Result<()> {
        ensure!(
            self.fixture || self.model.is_some(),
            "The configured provider does not support chat"
        );
        let key = (session.id.clone(), id.to_owned());
        let mut active = self.active.lock().expect("chat lock");
        if active.contains_key(&key) {
            ledger.begin_chat_turn_with_tools(
                &session.id,
                id,
                prompt,
                &images,
                execution.as_ref(),
                github.as_ref(),
            )?;
            return Ok(());
        }
        ensure!(active.len() < 8, "Too many chat replies are in progress");
        let earlier_images = match (images.is_empty(), quote) {
            (true, Some((turn, _))) => ledger.chat_images(&session.id, turn)?,
            (true, None) => ledger.latest_chat_images(&session.id)?,
            (false, _) => None,
        };
        let quoted_request = quote.map(|(_, turn)| {
            turn.map_or_else(
                || json!({"available": false}),
                |turn| {
                    let end = turn.prompt.floor_char_boundary(turn.prompt.len().min(4096));
                    json!({"request": &turn.prompt[..end], "being_read": turn.pending()})
                },
            )
        });
        if !ledger.begin_chat_turn_with_tools(
            &session.id,
            id,
            prompt,
            &images,
            execution.as_ref(),
            github.as_ref(),
        )? {
            return Ok(());
        }
        let live = LiveTurn::default();
        let model = self
            .model
            .as_ref()
            .and_then(|model| model.select_chat_adapter(0));
        let worker_ledger = ledger.clone();
        let active_turns = self.active.clone();
        let run_sender = self.run_sender.clone();
        let turn_key = key.clone();
        active.insert(key.clone(), live.clone());
        let prompt = prompt.to_owned();
        let knowledge = self.knowledge.clone();
        let can_start_run = execution
            .as_ref()
            .is_some_and(|request| verifier_configured || request.artifact_sha256.is_some());
        let can_use_private_sources = execution.as_ref().is_some_and(|request| {
            request.browser_grant.is_some() || !request.mcp_servers.is_empty() || shared_mcp
        });
        let can_use_web =
            can_use_private_sources || execution.as_ref().is_some_and(|request| request.network);
        let can_reuse_result = execution
            .as_ref()
            .is_some_and(|request| request.input.is_none())
            && run
                .as_ref()
                .is_some_and(|run| run.previous_result.is_some());
        let spawn = thread::Builder::new()
            .name("yohaku-chat".into())
            .spawn(move || {
                let answer = complete(
                    model,
                    session,
                    &prompt,
                    run.as_ref(),
                    &live,
                    &images,
                    earlier_images.as_ref(),
                    can_start_run,
                    verifier_configured,
                    can_use_private_sources,
                    can_use_web,
                    can_reuse_result,
                    github.as_ref(),
                    delivery,
                    quoted_request.as_ref(),
                    knowledge.as_deref(),
                    &turn_key.1,
                )
                .and_then(|answer| match answer {
                    ChatAnswer::Text(text) => Ok(Some(text)),
                    ChatAnswer::GitHubFix(task) => {
                        let target = github.context("Starting a GitHub fix was not authorized")?;
                        worker_ledger.finish_chat_github_fix(
                            &turn_key.0,
                            &turn_key.1,
                            GitHubFix {
                                scope: target.scope,
                                task: requested_task(prompt, task),
                            },
                        )?;
                        Ok(None)
                    }
                    ChatAnswer::Run {
                        task,
                        use_previous_result,
                        use_reference_images,
                    } => {
                        let mut request = execution.context("Starting a run was not authorized")?;
                        request.task = requested_task(prompt, task);
                        let prior = run
                            .as_ref()
                            .filter(|_| use_previous_result)
                            .map(|run| run.previous_reference_images.as_slice())
                            .unwrap_or_default();
                        let mut references = match use_reference_images {
                            Some(false) => Vec::new(),
                            Some(true) if images.is_empty() => earlier_images
                                .map(|(_, images)| images)
                                .unwrap_or_else(|| prior.to_vec()),
                            None if quoted_request.is_some()
                                && images.is_empty()
                                && prior.is_empty() =>
                            {
                                earlier_images.map(|(_, images)| images).unwrap_or_default()
                            }
                            _ if !images.is_empty() => images,
                            _ => prior.to_vec(),
                        };
                        if references
                            .last()
                            .is_some_and(|image| saved_image(image).is_some())
                        {
                            references = references.split_off(references.len() - 1);
                        }
                        request.reference_images = references;
                        if use_previous_result {
                            let (id, sha256) = run
                                .and_then(|run| run.previous_result)
                                .context("The previous result is unavailable")?;
                            request.input_run = Some(id);
                            request.input_sha256 = sha256;
                        } else if request.input.is_none() {
                            request.input_sha256 = digest(&request.task);
                        }
                        run_sender
                            .send(RunProposal {
                                session: turn_key.0.clone(),
                                turn: turn_key.1.clone(),
                                request,
                                allow_parallel: delivery.is_some(),
                            })
                            .context("The worker is shutting down")?;
                        Ok(None)
                    }
                });
                if let Some(answer) = answer.transpose() {
                    if let Err(error) =
                        worker_ledger.finish_chat_turn(&turn_key.0, &turn_key.1, answer)
                    {
                        eprintln!("Could not save chat reply: {error:#}");
                    }
                }
                active_turns.lock().expect("chat lock").remove(&turn_key);
            });
        if let Err(error) = spawn {
            active.remove(&key);
            ledger.finish_chat_turn(
                &key.0,
                &key.1,
                Err(anyhow::anyhow!("Could not start the chat reply")),
            )?;
            return Err(error.into());
        }
        Ok(())
    }

    pub fn reply(&self, ledger: &Ledger, session: &str, id: &str) -> Result<Turn> {
        let mut turn = ledger.chat_turn(session, id)?;
        if turn.pending() {
            if let Some(live) = self
                .active
                .lock()
                .expect("chat lock")
                .get(&(session.into(), id.into()))
            {
                turn.partial = live.text.lock().expect("chat text lock").text.clone();
            }
        }
        Ok(turn)
    }

    pub fn cancel(&self, ledger: &Ledger, session: &str, id: &str) -> Result<Turn> {
        // A proposal can be waiting for admission after its model call ends.
        ledger.chat_turn(session, id)?;
        ledger.finish_chat_turn(session, id, Err(anyhow::anyhow!("Reply canceled")))?;
        if let Some(live) = self
            .active
            .lock()
            .expect("chat lock")
            .get(&(session.into(), id.into()))
        {
            live.cancelled.store(true, Ordering::Relaxed);
        }
        self.reply(ledger, session, id)
    }

    pub fn run_proposals(&self) -> impl Iterator<Item = RunProposal> + '_ {
        self.runs.try_iter().take(8)
    }
}

fn requested_task(prompt: String, task: String) -> String {
    if prompt.trim() == task {
        prompt
    } else {
        format!("User request:\n{prompt}\n\nTask details:\n{task}")
    }
}

pub(crate) fn user_request(task: &str) -> &str {
    task.strip_prefix("User request:\n")
        .and_then(|body| body.split_once("\n\nTask details:\n"))
        .map_or(task, |(prompt, _)| prompt)
}

fn image_content(prompt: &str, images: &[String]) -> Value {
    let images = chat_image_previews(images);
    if images.is_empty() {
        return json!(prompt);
    }
    let mut parts = vec![json!({"type":"text","text":prompt})];
    parts.extend(
        images
            .iter()
            .map(|url| json!({"type":"image_url","image_url":{"url":url}})),
    );
    json!(parts)
}

fn complete(
    model: Option<HttpModel>,
    session: Session,
    prompt: &str,
    run: Option<&RunContext>,
    live: &LiveTurn,
    images: &[String],
    earlier_images: Option<&(String, Vec<String>)>,
    can_start_run: bool,
    verifier_configured: bool,
    can_use_private_sources: bool,
    can_use_web: bool,
    can_reuse_result: bool,
    github: Option<&GitHubTarget>,
    delivery: Option<TelegramDeliveryState>,
    quoted_request: Option<&Value>,
    knowledge: Option<&Knowledge>,
    turn_id: &str,
) -> Result<ChatAnswer> {
    let Some(model) = model else {
        // The fixture keeps chat and the existing scripted run proof independent.
        return Ok(ChatAnswer::Text(format!("Fixture reply: {prompt}")));
    };
    let progress = live.clone();
    let model = model.with_activity(Some(Arc::new(move |activity| {
        if let ModelActivity::Text { id, offset, text } = activity {
            progress
                .text
                .lock()
                .expect("chat text lock")
                .update(id, offset, &text);
        }
    })));
    let mut instruction = String::from(
        "You are Yohaku's chat assistant. Answer directly in natural language. Use simple formatting and human-readable labels instead of a JSON response envelope. Keep the user's actual constraints when revising. Images belong to the user message that contains them. Never describe an earlier image or video frame as a new upload. Worker notes describe past outcomes and may be mistaken. Never turn a past failure note or assistant suggestion into a requirement. On a retry, use the user's actual brief and available files.",
    );
    if let Some(delivery) = delivery {
        instruction.push_str(" This Telegram relay can automatically send a watched job's outcome in this chat, even when the user leaves. Use the current delivery state below when asked about a notification. Ignore any earlier reply that claimed the bot cannot send updates.");
        instruction.push_str(match delivery {
            TelegramDeliveryState::Automatic => " The relay has no confirmed delivery state for the current job. Explain the channel's automatic delivery without promising a specific notification.",
            TelegramDeliveryState::Pending => " The relay is watching the current job and will post its outcome here when ready. Confirm that the user can wait for the message without checking back. A request to notify them is a status question, not a new job.",
            TelegramDeliveryState::Sent => " Telegram accepted the current job's outcome in this chat. If asked about its notification, tell the user the outcome has already been sent. Use a general description such as 'the result' for how it was delivered.",
            TelegramDeliveryState::Unconfirmed => " Telegram did not confirm the current job's delivery. If asked about it, explain that the delivery is unconfirmed and the user can retrieve the outcome with /result.",
        });
    }
    if quoted_request.is_some() {
        instruction.push_str(" The user used Telegram's reply action. Treat the quoted request and its worker state as the target. Ignore all other jobs and their notifications when giving its status. If there is no worker state, no job has started for this request; if being_read is true, its chat turn is still being read. If the quoted message is unavailable, say you cannot identify its job. A status question alone never starts work. An explicit request to retry may start the quoted task using its original brief and available reference images.");
    }
    let mut tools = Vec::new();
    let session_id = session.id.clone();
    if let Some(knowledge) = knowledge {
        instruction.push(' ');
        instruction.push_str(crate::knowledge::CHAT_GUIDANCE);
        tools.extend(knowledge.chat_tools());
    }
    if let Some(target) = github {
        instruction.push_str(" Use start_github_fix only when the user asks you to fix a check and open a draft pull request on the configured repository. Include the requested outcome and relevant details from earlier messages. Answer questions about GitHub without starting a fix. If the requested repository differs from the configured target, tell the user which repository is connected.");
        tools.push(json!({"type":"function","function":{
            "name":"start_github_fix","description":format!("Fix a failing check and open a tested draft pull request on {}.", target.label),
            "parameters":{"type":"object","properties":{"task":{"type":"string"}},
                "required":["task"],"additionalProperties":false}
        }}));
    }
    let prior_has_images =
        can_reuse_result && run.is_some_and(|run| !run.previous_reference_images.is_empty());
    if can_start_run {
        instruction.push_str(" Answer ordinary questions directly. When the user requests work that needs the worker's tools, such as reading a website, making an image or producing a file, call start_run. Proceed directly and include the requested outcome and relevant context. When the user accepts several formats, choose one deliverable the worker can send. Use the tool only for work the user requested.");
        if !can_use_private_sources {
            instruction.push_str(" General jobs in this chat have no connected private service or signed-in browser. If a request needs private account data such as ad spend and the user has not supplied it, ask for the specific report or input directly. A public lookup will not provide private account data.");
        }
        if !can_use_web {
            instruction.push_str(" Jobs in this chat have no web access. If the request specifically needs a website, tell the user how to enable isolated network access (yohaku-telegram --web for Telegram, or --network on a CLI job and --run-network on its worker), or ask for the source if they prefer to work offline.");
        }
        let mut tool = json!({"type":"function","function":{
            "name":"start_run","description":"Start a durable job in the authorized worker workspace.",
            "parameters":{"type":"object","properties":{"task":{"type":"string"}},
                "required":["task"],"additionalProperties":false}
        }});
        if can_reuse_result {
            instruction.push_str(" For a revision or inspection of the previous result, set use_previous_result to true. The worker can open the exact file it delivered, even when a newer attempt failed. Carry forward the original constraints and ask for an upload only if the needed material is genuinely missing. When the user changes subjects, omit use_previous_result.");
            tool["function"]["parameters"]["properties"]["use_previous_result"] = json!({
                "type":"boolean","description":"Open the latest verified file from this conversation for inspection or revision."
            });
        }
        if !images.is_empty() || earlier_images.is_some() || prior_has_images {
            tool["function"]["parameters"]["properties"]["use_reference_images"] = json!({
                "type":"boolean","description":"Include recent attached images only when the task refers to them. Images on the current message and references used by a selected prior result carry forward by default. Set false to omit them."
            });
        }
        tools.push(tool);
    } else if verifier_configured {
        instruction.push_str(" The user can submit a job with /run if execution is needed.");
    } else {
        instruction.push_str(" This worker needs a result verifier configured before it can start general jobs from chat. For requests that need execution, explain that setup in plain language. Answer ordinary questions directly.");
    }
    let mut messages = vec![json!({"role":"system","content":instruction})];
    let mut history = Vec::new();
    let mut budget = 48 * 1024 - prompt.len();
    for turn in session.turns.into_iter().rev() {
        let Some(reply) = turn.reply else { continue };
        let size = turn.prompt.len() + reply.len();
        if size > budget {
            break;
        }
        budget -= size;
        history.push((turn.id, turn.prompt, reply));
    }
    for (id, prompt, reply) in history.into_iter().rev() {
        if !prompt.is_empty() {
            let images = earlier_images
                .filter(|(turn, _)| turn == &id)
                .map(|(_, images)| images.as_slice())
                .unwrap_or_default();
            messages.push(json!({"role":"user","content":image_content(&prompt, images)}));
        }
        messages.push(json!({"role":"assistant","content":reply}));
    }
    if let Some(request) = quoted_request {
        let content = image_content(
            &format!("Quoted Telegram request (data):\n{request}"),
            earlier_images
                .map(|(_, images)| images.as_slice())
                .unwrap_or_default(),
        );
        messages.push(json!({"role":"user","content":content}));
    }
    if let Some(run) = run {
        let label = if quoted_request.is_some() {
            "Quoted request's worker state"
        } else {
            "Latest worker run state"
        };
        messages.push(json!({"role":"user","content":format!("{label} (data):\n{}", run.state)}));
    }
    messages.push(json!({"role":"user","content":image_content(prompt, images)}));
    let control = Control {
        cancelled: &live.cancelled,
        deadline: Some(Instant::now() + Duration::from_secs(120)),
    };
    let mut request = ModelRequest {
        messages,
        tools,
        role: Default::default(),
    };
    let mut round = 0;
    let mut memory_searched = false;
    let reply = loop {
        control.check()?;
        let mut reply = model
            .complete(request.clone(), &control)
            .map_err(|_| anyhow::anyhow!("The chat provider did not complete the reply"))?;
        let Some(knowledge) = knowledge else {
            break reply;
        };
        let (memory, actions): (Vec<_>, _) = reply
            .tool_calls
            .drain(..)
            .partition(|call| crate::knowledge::memory_tool(&call.name));
        if memory.is_empty() {
            reply.tool_calls = actions;
            break reply;
        }
        round += 1;
        ensure!(round <= 8, "The chat reached its memory tool budget");
        let mut observations = Vec::with_capacity(memory.len());
        let mut searched_this_round = false;
        for (index, call) in memory.iter().enumerate() {
            call.validate()?;
            control.check()?;
            let context = ToolContext {
                session: session_id.clone(),
                turn: digest(&format!("{session_id}:{turn_id}:{round}:{index}")),
            };
            let result = match (
                call.name.as_str(),
                call.arguments["expected_revision"].as_u64(),
            ) {
                ("memory_put", None) => {
                    ToolReply::failure("Pass the current note revision, or 0 for a new note")
                }
                ("memory_put", Some(0)) if !memory_searched => ToolReply::failure(
                    "Search saved notes for this subject before creating a new memory",
                ),
                _ => knowledge
                    .chat(&context, call, &control)
                    .unwrap_or_else(ToolReply::failure),
            };
            searched_this_round |= call.name == "memory_search" && !result.is_error;
            observations
                .push(json!({"role":"tool","tool_call_id":call.id,"content":result.content}));
        }
        memory_searched |= searched_this_round;
        request.messages.push(json!({"role":"assistant","content":reply.content,
            "tool_calls":memory.iter().chain(&actions).collect::<Vec<_>>(),"continuation":reply.continuation}));
        request.messages.extend(observations);
        request.messages.extend(actions.iter().map(|call| json!({
            "role":"tool","tool_call_id":call.id,"content":"Use the memory results before requesting the job."
        })));
    };
    if !reply.tool_calls.is_empty() {
        let [call] = reply.tool_calls.as_slice() else {
            anyhow::bail!("The chat provider requested more than one run for this turn");
        };
        call.validate()?;
        let is_github = github.is_some() && call.name == "start_github_fix";
        ensure!(
            is_github || (can_start_run && call.name == "start_run"),
            "The requested chat tool is not available"
        );
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct RunArguments {
            task: String,
            #[serde(default)]
            use_previous_result: bool,
            use_reference_images: Option<bool>,
        }
        let RunArguments {
            task,
            use_previous_result,
            use_reference_images,
        } = serde_json::from_value(call.arguments.clone())
            .with_context(|| format!("Invalid {} arguments", call.name))?;
        ensure!(
            !use_previous_result || (!is_github && can_reuse_result),
            "This request has no previous result available to import"
        );
        ensure!(
            use_reference_images != Some(true)
                || (!is_github
                    && (!images.is_empty()
                        || earlier_images.is_some()
                        || (use_previous_result && prior_has_images))),
            "This request has no selected reference images"
        );
        ensure!(
            !task.trim().is_empty() && task.len() <= MAX_CHAT_TEXT,
            "Invalid run task"
        );
        let task = task.trim().to_owned();
        return Ok(if is_github {
            ChatAnswer::GitHubFix(task)
        } else {
            ChatAnswer::Run {
                task,
                use_previous_result,
                use_reference_images,
            }
        });
    }
    let text = reply
        .content
        .as_str()
        .filter(|text| !text.trim().is_empty())
        .context("The chat provider returned no reply text")?;
    let end = text.floor_char_boundary(text.len().min(MAX_CHAT_TEXT));
    Ok(ChatAnswer::Text(text[..end].to_owned()))
}
