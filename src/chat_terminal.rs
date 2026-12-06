use crate::{
    chat_input::{Editor, Input},
    RunOptions,
};
use anyhow::{ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    fs::File,
    io::{self, BufRead, IsTerminal, Read, Write},
    path::{Path, PathBuf},
    sync::mpsc::{self, RecvTimeoutError},
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;
use yohaku::{
    chat::{Session, Turn, MAX_CHAT_IMAGES, MAX_CHAT_IMAGE_DATA, MAX_CHAT_TEXT},
    client::Client,
    ledger::{now_ms, Phase, Run, StartRequest},
};

const REPLY_POLL: Duration = Duration::from_millis(100);
const SESSION_POLL: Duration = Duration::from_millis(750);
const ARTIFACT_PREVIEW: usize = 4096;
const HELP: &str = "/run TASK  /status  /context  /result  /attach IMAGE  /sessions  /new [NAME]  /resume SESSION  /fork [NAME]  /cancel  /stop  /detach";

struct ReplyView {
    id: String,
    displayed: String,
}

struct Terminal {
    client: Client,
    id: String,
    socket_arg: String,
    options: RunOptions,
    agent: bool,
    images: Vec<String>,
    seen: HashSet<String>,
    reply: Option<ReplyView>,
    run_id: Option<String>,
    phase: Option<Phase>,
    tty: bool,
    editor: Option<Editor>,
    prompt_on_screen: bool,
    reply_line_open: bool,
}

pub(crate) fn open(
    client: Client,
    session: Session,
    socket: Option<&Path>,
    options: RunOptions,
    images: Vec<String>,
    agent: bool,
) -> Result<()> {
    let tty = io::stdin().is_terminal() && io::stdout().is_terminal();
    let editor = (tty && std::env::var("TERM").as_deref() != Ok("dumb"))
        .then(|| {
            Editor::new(
                session
                    .turns
                    .iter()
                    .filter(|turn| !turn.prompt.is_empty())
                    .map(|turn| turn.prompt.clone())
                    .collect(),
            )
        })
        .transpose()
        .context("Open the terminal line editor")?;
    let mut terminal = Terminal {
        client,
        id: session.id.clone(),
        socket_arg: socket
            .map(|path| {
                format!(
                    " --socket '{}'",
                    path.to_string_lossy().replace('\'', "'\\''")
                )
            })
            .unwrap_or_default(),
        options,
        agent,
        images,
        seen: HashSet::new(),
        reply: None,
        run_id: None,
        phase: None,
        tty,
        editor,
        prompt_on_screen: false,
        reply_line_open: false,
    };
    terminal.line(&format!("Yohaku chat {} · /help for commands", terminal.id));
    terminal.update_session(session);
    terminal.poll_run()?;
    terminal.interact()
}

pub(crate) fn load_images(paths: &[PathBuf]) -> Result<Vec<String>> {
    ensure!(
        paths.len() <= MAX_CHAT_IMAGES,
        "Attach at most three images"
    );
    let mut images = Vec::with_capacity(paths.len());
    for path in paths {
        attach_image(&mut images, path)?;
    }
    Ok(images)
}

fn attach_image(images: &mut Vec<String>, path: &Path) -> Result<()> {
    ensure!(
        images.len() < MAX_CHAT_IMAGES,
        "Attach at most three images"
    );
    let remaining = MAX_CHAT_IMAGE_DATA - images.iter().map(String::len).sum::<usize>();
    let open = || format!("Open image {}", path.display());
    ensure!(
        path.metadata().with_context(open)?.is_file(),
        "Use a regular image file"
    );
    let mut bytes = Vec::new();
    File::open(path)
        .with_context(open)?
        .take((remaining * 3 / 4 + 1) as u64)
        .read_to_end(&mut bytes)?;
    let mime = if bytes.starts_with(b"\xff\xd8\xff") {
        "image/jpeg"
    } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else {
        anyhow::bail!("Use a JPEG or PNG image: {}", path.display());
    };
    let image = format!("data:{mime};base64,{}", STANDARD.encode(bytes));
    ensure!(
        image.len() <= remaining,
        "Chat images exceed the attachment limit"
    );
    images.push(image);
    Ok(())
}

pub(crate) fn read_prompt(mut prompt: String) -> Result<String> {
    if prompt == "-" {
        prompt.clear();
        io::stdin()
            .take(MAX_CHAT_TEXT as u64 + 1)
            .read_to_string(&mut prompt)?;
    }
    ensure!(
        !prompt.trim().is_empty() && prompt.len() <= MAX_CHAT_TEXT,
        "Chat prompt must be between 1 byte and 16 KiB"
    );
    Ok(prompt)
}

pub(crate) fn reply_once(
    client: &Client,
    session: &str,
    prompt: &str,
    images: &[String],
    execution: Option<StartRequest>,
    structured: bool,
) -> Result<()> {
    let mut turn = submit(client, session, prompt, images, execution)?;
    if structured {
        write_event(json!({"type":"chat.started","session_id":session,"turn_id":turn.id}))?;
    }
    let mut displayed = String::new();
    while turn.pending() {
        if structured {
            if let Some(delta) = turn
                .partial
                .strip_prefix(displayed.as_str())
                .filter(|s| !s.is_empty())
            {
                write_event(json!({"type":"chat.delta","text":delta}))?;
                displayed = turn.partial;
            }
        }
        thread::sleep(REPLY_POLL);
        turn = client.chat_reply(session, &turn.id)?;
    }
    if let Some(run_id) = turn.run_id {
        if structured {
            write_event(json!({"type":"run.started","run_id":run_id}))?;
        } else {
            eprintln!("Started run {run_id}");
        }
        let deadline = client.status(&run_id)?.request.deadline_unix_ms;
        let wait = Duration::from_millis(deadline.saturating_sub(now_ms()?).saturating_add(10_000));
        let run = client.wait(&run_id, wait)?.with_context(|| {
            format!("Still waiting for run {run_id}. Resume with yohaku wait {run_id}")
        })?;
        if structured {
            write_event(json!({"type":"run.finished","run_id":run_id,"phase":run.phase}))?;
        }
        ensure!(
            run.phase == Phase::Succeeded,
            "Run {run_id} ended in {:?}. {}",
            run.phase,
            client.run_note(&run_id)?.unwrap_or_default()
        );
        if !structured {
            io::stdout().lock().write_all(&client.artifact(run_id)?)?;
        }
        return Ok(());
    }
    let Some(reply) = turn.reply else {
        let error = turn.error.context("Chat ended without a reply")?;
        if structured {
            write_event(json!({"type":"chat.failed","message":error}))?;
        }
        anyhow::bail!("{error}");
    };
    if structured {
        write_event(json!({"type":"chat.completed","text":reply}))?;
    } else {
        println!("{}", plain(reply.trim_end_matches('\n')));
    }
    Ok(())
}

fn write_event(event: Value) -> Result<()> {
    let mut output = io::stdout().lock();
    serde_json::to_writer(&mut output, &event)?;
    output.write_all(b"\n")?;
    output.flush()?;
    Ok(())
}

fn submit(
    client: &Client,
    session: &str,
    prompt: &str,
    images: &[String],
    execution: Option<StartRequest>,
) -> Result<Turn> {
    let key = Uuid::new_v4().to_string();
    let send = || client.chat_say_with_execution(session, &key, prompt, images, execution.clone());
    send().or_else(|error| {
        if error.downcast_ref::<io::Error>().is_some() {
            send()
        } else {
            Err(error)
        }
    })
}

impl Terminal {
    fn interact(&mut self) -> Result<()> {
        let pipe = self.editor.is_none().then(|| {
            let (send, input) = mpsc::sync_channel(1);
            thread::spawn(move || {
                for line in io::stdin().lock().lines() {
                    if send.send(line).is_err() {
                        break;
                    }
                }
            });
            input
        });
        let mut eof = false;
        let mut reconnecting = false;
        let mut next_session_check = Instant::now() + SESSION_POLL;
        let mut next_poll = Instant::now();
        loop {
            self.prompt()?;
            let input = if eof {
                if self.reply.is_none() {
                    break;
                }
                thread::sleep(REPLY_POLL);
                None
            } else if let Some(editor) = &mut self.editor {
                editor.read(REPLY_POLL, HELP)?
            } else if let Some(pipe) = &pipe {
                match pipe.recv_timeout(REPLY_POLL) {
                    Ok(line) => Some(Input::Submit(line?)),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => Some(Input::Eof),
                }
            } else {
                break;
            };
            match input {
                Some(Input::Submit(line)) => {
                    if self.editor.is_some() {
                        self.line(&format!("› {line}"));
                    } else {
                        self.prompt_on_screen = false;
                        self.close_reply_line();
                    }
                    match self.command(&line) {
                        Ok(false) => break,
                        Ok(true) => {}
                        Err(error) => self.line(&format!("Error: {error:#}")),
                    }
                }
                Some(Input::Interrupt) if self.reply.is_some() => {
                    if let Err(error) = self.cancel_reply() {
                        self.line(&format!("Error: {error:#}"));
                    }
                }
                Some(Input::Interrupt) => {
                    if let Some(editor) = &mut self.editor {
                        editor.clear();
                    }
                    self.close_prompt();
                }
                Some(Input::Redraw) => self.close_prompt(),
                Some(Input::Eof) if self.editor.is_some() => break,
                Some(Input::Eof) => eof = true,
                None => {}
            }

            let now = Instant::now();
            if now < next_poll {
                continue;
            }
            let refresh = now >= next_session_check;
            if refresh {
                next_session_check = now + SESSION_POLL;
            }
            match self.poll(refresh) {
                Ok(()) => {
                    reconnecting = false;
                    next_poll = now + REPLY_POLL;
                }
                Err(error) => {
                    if !reconnecting {
                        self.line(&format!("Worker unavailable. Reconnecting… ({error:#})"));
                        reconnecting = true;
                    }
                    if eof {
                        break;
                    }
                    next_poll = now + SESSION_POLL;
                }
            }
        }
        let separator = if self.id.starts_with('-') { "=" } else { " " };
        if let (Some(id), Some(Phase::Queued | Phase::Running)) = (self.run_id.clone(), self.phase)
        {
            self.line(&format!("Run {id} continues on the worker."));
        }
        self.line(&format!(
            "Resume with yohaku chat --resume{separator}{}{}",
            self.id, self.socket_arg
        ));
        Ok(())
    }

    fn command(&mut self, input: &str) -> Result<bool> {
        let input = input.trim();
        let (command, argument) = input
            .split_once(char::is_whitespace)
            .map_or((input, ""), |(command, argument)| {
                (command, argument.trim())
            });
        if matches!(
            command,
            "/status"
                | "/context"
                | "/result"
                | "/sessions"
                | "/detach"
                | "/quit"
                | "/stop"
                | "/help"
                | "/cancel"
        ) {
            ensure!(argument.is_empty(), "Usage: {command}");
        }
        match command {
            "" => {}
            "/detach" | "/quit" => return Ok(false),
            "/help" => self.line(HELP),
            "/cancel" => self.cancel_reply()?,
            "/attach" => {
                if argument == "--clear" {
                    self.images.clear();
                    self.line("Cleared attachments for the next message.");
                } else {
                    ensure!(
                        !argument.is_empty(),
                        "Usage: /attach IMAGE or /attach --clear"
                    );
                    attach_image(&mut self.images, Path::new(argument))?;
                    self.line(&format!(
                        "Images attached to the next message: {}",
                        self.images.len()
                    ));
                }
            }
            "/sessions" => {
                for id in self.client.chats()? {
                    let current = if id == self.id { " (current)" } else { "" };
                    self.line(&format!("{id}{current}"));
                }
            }
            "/new" | "/resume" | "/fork" => {
                let name = (!argument.is_empty()).then(|| argument.to_owned());
                let session = match command {
                    "/new" => self.client.chat(name, true)?,
                    "/fork" => self.client.fork_chat(self.id.clone(), name)?,
                    _ => {
                        ensure!(name.is_some(), "Usage: /resume SESSION");
                        self.client.chat(name, false)?
                    }
                };
                if session.id != self.id {
                    self.switch_session(session)?;
                }
            }
            "/run" => {
                ensure!(!argument.is_empty(), "Usage: /run TASK");
                let request = self.options.request(&self.client, argument.to_owned())?;
                let key = Uuid::new_v4().to_string();
                let run = self
                    .client
                    .chat_run(&self.id, &key, request.clone())
                    .or_else(|error| {
                        if error.downcast_ref::<io::Error>().is_some() {
                            self.client.chat_run(&self.id, &key, request)
                        } else {
                            Err(error)
                        }
                    })?;
                self.run_id = Some(run.id.clone());
                self.phase = None;
                self.report_run(&run)?;
            }
            "/status" | "/context" | "/result" | "/stop" => {
                let session = self.client.chat(Some(self.id.clone()), false)?;
                self.update_session(session);
                let Some(run_id) = self.run_id.clone() else {
                    if command == "/context" {
                        self.launch_context();
                    } else {
                        self.line("No run in this session. Use /run TASK to start one.");
                    }
                    return Ok(true);
                };
                let run = if command == "/stop" {
                    self.client.stop(&run_id)?
                } else {
                    self.client.status(&run_id)?
                };
                if command == "/result" && run.phase == Phase::Succeeded {
                    self.show_result(&run.id)?;
                    return Ok(true);
                }
                self.report_run(&run)?;
                if command == "/status" {
                    let meter = self.client.meter(&run_id)?;
                    self.line(&format!(
                        "{} / {} model calls · {}s remaining · deadline {} ms since epoch",
                        meter.model_calls_used,
                        meter.model_calls_limit,
                        meter.remaining_wall_ms.div_ceil(1000),
                        meter.deadline_unix_ms
                    ));
                    if let Some(count) = meter.active_specialists.filter(|&count| count > 0) {
                        self.line(&format!("Active specialists: {count}"));
                    }
                } else if command == "/context" {
                    self.context(&run);
                }
            }
            command if command.starts_with('/') => {
                self.line("Unknown command. Type /help for commands.")
            }
            _ => {
                ensure!(self.reply.is_none(), "A reply is already in progress");
                let execution = self
                    .agent
                    .then(|| self.options.request(&self.client, input.to_owned()))
                    .transpose()?;
                self.line("Working…");
                let turn = submit(&self.client, &self.id, input, &self.images, execution)?;
                self.images.clear();
                self.seen.insert(turn.id.clone());
                self.render_turn(turn)?;
            }
        }
        Ok(true)
    }

    fn cancel_reply(&mut self) -> Result<()> {
        if let Some(view) = &self.reply {
            let turn = self.client.cancel_chat_reply(&self.id, &view.id)?;
            self.render_turn(turn)?;
        } else {
            self.line("No chat reply in progress.");
        }
        Ok(())
    }

    fn switch_session(&mut self, session: Session) -> Result<()> {
        self.id.clone_from(&session.id);
        self.seen.clear();
        self.reply = None;
        self.images.clear();
        self.run_id = None;
        self.phase = None;
        if let Some(editor) = &mut self.editor {
            editor.reset(
                session
                    .turns
                    .iter()
                    .filter(|turn| !turn.prompt.is_empty())
                    .map(|turn| turn.prompt.clone())
                    .collect(),
            );
        }
        self.line(&format!("Yohaku chat {} · /help for commands", self.id));
        self.update_session(session);
        self.poll_run()
    }

    fn poll(&mut self, refresh: bool) -> Result<()> {
        if let Some(view) = &self.reply {
            let turn = self.client.chat_reply(&self.id, &view.id)?;
            self.render_turn(turn)?;
        }
        if refresh {
            let session = self.client.chat(Some(self.id.clone()), false)?;
            self.update_session(session);
        }
        self.poll_run()
    }

    fn update_session(&mut self, session: Session) {
        if self.run_id != session.run_id {
            self.run_id = session.run_id;
            self.phase = None;
        }
        let mut recent = HashSet::with_capacity(session.turns.len());
        for turn in session.turns {
            recent.insert(turn.id.clone());
            if !self.seen.contains(&turn.id) {
                if !turn.prompt.is_empty() {
                    self.line(&format!("you> {}", turn.prompt));
                }
                if let Some(reply) = turn.reply {
                    self.line(&format!("yohaku> {reply}"));
                } else if let Some(error) = turn.error {
                    self.line(&format!("Reply failed: {error}"));
                } else if self.reply.is_none() {
                    self.reply = Some(ReplyView {
                        id: turn.id,
                        displayed: String::new(),
                    });
                }
            }
        }
        self.seen = recent;
    }

    fn render_turn(&mut self, turn: Turn) -> Result<()> {
        if turn.run_id.is_some() && turn.run_id != self.run_id {
            self.run_id.clone_from(&turn.run_id);
            self.phase = None;
        }
        let mut view = self
            .reply
            .take()
            .filter(|view| view.id == turn.id)
            .unwrap_or_else(|| ReplyView {
                id: turn.id.clone(),
                displayed: String::new(),
            });
        let pending = turn.pending();
        let text = plain(turn.reply.as_deref().unwrap_or(&turn.partial));
        if !text.is_empty() && text != view.displayed {
            self.close_prompt();
            match text.strip_prefix(&view.displayed) {
                Some(rest) => {
                    if view.displayed.is_empty() {
                        print!("yohaku> ");
                    }
                    self.write(rest);
                }
                None => {
                    self.close_reply_line();
                    self.write(&format!("yohaku> {text}"));
                }
            }
            self.reply_line_open = !text.ends_with('\n');
            io::stdout().flush()?;
            view.displayed = text;
        }
        if pending {
            self.reply = Some(view);
        } else {
            self.close_reply_line();
            if let Some(error) = turn.error {
                self.line(&format!("Reply failed: {error}"));
            }
        }
        Ok(())
    }

    fn poll_run(&mut self) -> Result<()> {
        if self
            .phase
            .is_some_and(|phase| matches!(phase, Phase::Failed | Phase::Stopped | Phase::Succeeded))
        {
            return Ok(());
        }
        if let Some(id) = &self.run_id {
            let run = self.client.status(id)?;
            if self.phase != Some(run.phase) {
                self.report_run(&run)?;
            }
        }
        Ok(())
    }

    fn report_run(&mut self, run: &Run) -> Result<()> {
        let phase = match run.phase {
            Phase::Queued => "queued",
            Phase::Running => "running",
            Phase::NeedsReview => "needs review",
            Phase::StopRequested => "stopping",
            Phase::Stopped => "stopped",
            Phase::Succeeded => "verified",
            Phase::Failed => "failed",
        };
        self.line(&format!("Run {} · {phase}", run.id));
        if self.phase != Some(run.phase) && run.phase == Phase::Succeeded {
            self.show_result(&run.id)?;
        }
        if matches!(run.phase, Phase::Failed | Phase::NeedsReview) {
            if let Some(note) = self.client.run_note(&run.id)? {
                self.line(&note);
            }
        }
        self.phase = Some(run.phase);
        Ok(())
    }

    fn show_result(&mut self, id: &str) -> Result<()> {
        let bytes = self.client.artifact(id)?;
        match std::str::from_utf8(&bytes) {
            Ok(text) if bytes.len() <= ARTIFACT_PREVIEW => self.line(text.trim_end_matches('\n')),
            _ => self.line(&format!(
                "Retrieve the {}-byte result with yohaku artifact {}{}",
                bytes.len(),
                id,
                self.socket_arg
            )),
        }
        Ok(())
    }

    fn context(&mut self, run: &Run) {
        let request = &run.request;
        self.line(&format!("Task: {}", request.task));
        if let Some(input) = &request.input {
            self.line(&format!(
                "Input snapshot: {} bytes (sha256 {})",
                input.len(),
                request.input_sha256
            ));
        }
        if let Some(source) = &request.input_run {
            self.line(&format!(
                "Previous result: {source} (sha256 {})",
                request.input_sha256
            ));
        }
        if let Some(revision) = &request.repository_revision {
            self.line(&format!("Git revision: {revision}"));
        }
        self.line(if request.browser_grant.is_some() {
            "Browser: granted tab"
        } else {
            "Browser: no tab grant"
        });
        self.line(if request.network {
            "Network: enabled"
        } else {
            "Network: isolated"
        });
        if let Some(digest) = &request.artifact_sha256 {
            self.line(&format!("Expected result SHA-256: {digest}"));
        } else if request.verifier_sha256.is_some() {
            self.line("Verification: pinned verifier");
        }
    }

    fn launch_context(&mut self) {
        self.line(&format!("Chat {} · no run submitted", self.id));
        if let Some(path) = &self.options.input {
            self.line(&format!("Next run input: {}", path.display()));
        }
        if let Some(id) = &self.options.from_run {
            self.line(&format!("Next run input: verified result of {id}"));
        }
        if let Some(revision) = &self.options.revision {
            self.line(&format!("Next run Git revision: {revision}"));
        }
    }

    fn prompt(&mut self) -> Result<()> {
        if self.tty && !self.reply_line_open && !self.prompt_on_screen {
            if let Some(editor) = &self.editor {
                editor.draw()?;
            } else {
                print!("› ");
                io::stdout().flush()?;
            }
            self.prompt_on_screen = true;
        }
        Ok(())
    }

    fn close_prompt(&mut self) {
        if self.prompt_on_screen {
            if self.editor.is_some() {
                print!("\r\x1b[2K");
            } else {
                println!();
            }
            self.prompt_on_screen = false;
        }
    }

    fn close_reply_line(&mut self) {
        if self.reply_line_open {
            self.write("\n");
            self.reply_line_open = false;
        }
    }

    fn line(&mut self, text: &str) {
        self.close_prompt();
        self.close_reply_line();
        self.write(&format!("{}\n", plain(text)));
        let _ = io::stdout().flush();
    }

    fn write(&self, text: &str) {
        if self.editor.is_some() {
            print!("{}", text.replace('\n', "\r\n"));
        } else {
            print!("{text}");
        }
    }
}

fn plain(text: &str) -> String {
    text.chars()
        .filter(|ch| !ch.is_control() || matches!(ch, '\n' | '\t'))
        .collect()
}
