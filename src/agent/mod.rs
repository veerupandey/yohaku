mod atif;
mod history;
#[cfg(test)]
mod tests;

pub use history::repair_orphaned_tool_calls;

use crate::{
    bash, chrome_cdp, memory,
    model::{self, ModelApiError, ModelClient, ModelReply, ToolCall},
    prompt, secrets,
    session::{self, Meter, SessionPaths},
};
use anyhow::{bail, Result};
use atif::{extract_reasoning_text, AtifWriter};
use history::{adopt_history_edit, attach_in_turn_reasoning};
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    fs,
    path::PathBuf,
    sync::{atomic::{AtomicBool, Ordering}, Arc, Mutex},
};

#[derive(Debug, Clone)]
pub struct SteerMessage {
    pub text: String,
    pub images: Vec<String>,
}

pub type SteerQueue = Arc<Mutex<VecDeque<SteerMessage>>>;

#[derive(Debug, Clone)]
pub struct AgentOptions {
    pub chrome_cdp: Option<String>,
    pub chrome_data_dir: Option<PathBuf>,
    pub max_rounds: usize,
    pub steer_queue: Option<SteerQueue>,
    pub atif_path: Option<PathBuf>,
}

impl Default for AgentOptions {
    fn default() -> Self {
        Self { chrome_cdp: None, chrome_data_dir: None, max_rounds: 100, steer_queue: None, atif_path: None }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct TurnOutput {
    pub session: String,
    pub reply: String,
    pub files: Vec<String>,
    pub meter: Meter,
    pub cancelled: bool,
}

struct TurnState {
    history: Vec<Value>,
    last_good: Vec<Value>,
    meter: Meter,
    reasoning: HashMap<String, Vec<Value>>,
    edited_pending: bool,
    atif: Option<AtifWriter>,
}

pub fn run_turn(
    model: &ModelClient,
    paths: &SessionPaths,
    options: &AgentOptions,
    user_text: &str,
    images: &[String],
    cancelled: &Arc<AtomicBool>,
    mut on_event: impl FnMut(&str),
) -> Result<TurnOutput> {
    paths.ensure_dirs()?;

    let secret_map = secrets::resolve_all(&paths.root);
    let (mut history, corrupt_note) = match paths.load_history() {
        Ok(h) => (repair_orphaned_tool_calls(h), None),
        Err(err) => {
            let backup = paths.session_dir.join(format!("history.corrupt.{}.json", session::now_ms()));
            let _ = fs::rename(&paths.history, &backup);
            let _ = paths.save_history(&[]);
            (Vec::new(), Some(format!("[note] Previous history.json was corrupted ({err}); backed up to {} and reset.\n\n", backup.display())))
        }
    };
    let mut user_msg = json!({"role": "user", "content": match corrupt_note { Some(n) => format!("{n}{user_text}"), None => user_text.to_owned() }});
    if !images.is_empty() { user_msg["images"] = json!(images); }
    history.push(user_msg);
    memory::redact_history_value(&mut history, &secret_map);
    paths.save_history(&history)?;

    let mut meter = paths.load_meter();
    meter.turns += 1;

    let global_mem = memory::load_bounded_memory(&paths.global_memory, memory::MEMORY_MAX_BYTES, &secret_map);
    let session_mem = memory::load_bounded_memory(&paths.memory, memory::MEMORY_MAX_BYTES, &secret_map);
    let (memory_files, memory_omitted) = memory::list_memory_files(&paths.root, 30);
    let skills = session::list_skills(&paths.root);
    let secret_names = secrets::list_names(&paths.root);
    let mut chrome = chrome_cdp::discover(Some(&paths.root), options.chrome_cdp.as_deref(), options.chrome_data_dir.as_deref());
    let sys = prompt::system_prompt(paths, chrome.as_ref(), &global_mem, &session_mem, &memory_files, memory_omitted, &skills, &secret_names);

    let ctx_window = memory::context_window_for_model(model.model_name());
    let atif_user = history.last().and_then(|m| m["content"].as_str()).unwrap_or("");
    let atif = AtifWriter::new(
        options.atif_path.clone().or_else(|| session::env_str("YOHAKU_ATIF_PATH").map(PathBuf::from)),
        &paths.session_id, model.model_name(), &sys, atif_user, &meter,
    );
    let mut state = TurnState { last_good: history.clone(), history, meter, reasoning: HashMap::new(), edited_pending: false, atif };
    let mut no_tool_retries = 0u8;

    for round in 0..options.max_rounds {
        if cancelled.load(Ordering::Relaxed) {
            let _ = paths.save_meter(&state.meter);
            return Ok(TurnOutput { session: paths.session_id.clone(), reply: "Stopped.".into(), files: Vec::new(), meter: state.meter, cancelled: true });
        }
        drain_steer_queue(options, paths, &secret_map, &mut state)?;
        on_event(&format!("thinking (round {})", round + 1));

        let reply = call_with_recovery(model, paths, &sys, ctx_window, &secret_map, &mut state)?;
        state.meter.record_model_call(reply.usage.input_tokens, reply.usage.cached_tokens, reply.usage.output_tokens, reply.usage.duration_ms);
        let reason_txt = extract_reasoning_text(&reply.reasoning);

        if reply.tool_calls.is_empty() {
            let redacted = if reply.text.trim().is_empty() { String::new() } else { secrets::redact(&reply.text, &secret_map) };
            let next_user = (no_tool_retries < 3).then(|| {
                if reply.truncated { Some(json!({"role": "user", "content": "[truncated: max_tokens]"})) }
                else { parse_image_msg(&reply.text, &secret_map) }
            }).flatten();
            if let Some(user_msg) = next_user {
                no_tool_retries += 1;
                if let Some(w) = &mut state.atif {
                    w.record_agent(&reply, reason_txt.as_deref(), &redacted, None, &secret_map, &state.meter);
                    w.push_user(user_msg["content"].as_str().unwrap_or(""), &state.meter);
                }
                for msg in [(reply.truncated && !redacted.is_empty()).then(|| json!({"role": "assistant", "content": redacted})), Some(user_msg)].into_iter().flatten() {
                    state.history.push(msg.clone());
                    state.last_good.push(msg);
                }
                paths.save_history(&state.history)?;
                paths.save_meter(&state.meter)?;
                continue;
            }
            let final_text = if redacted.is_empty() { "Done.".into() } else { redacted };
            if let Some(w) = &mut state.atif { w.record_agent(&reply, reason_txt.as_deref(), &final_text, None, &secret_map, &state.meter); }
            state.history.push(json!({"role": "assistant", "content": final_text}));
            paths.save_history(&state.history)?;
            if options.steer_queue.as_ref().is_some_and(|q| q.lock().ok().is_some_and(|g| !g.is_empty())) {
                state.last_good = state.history.clone();
                continue;
            }
            paths.save_meter(&state.meter)?;
            let files = paths.drain_outbox()?.into_iter().map(|p| p.display().to_string()).collect();
            return Ok(TurnOutput { session: paths.session_id.clone(), reply: final_text, files, meter: state.meter, cancelled: false });
        }
        no_tool_retries = 0;

        if !reply.reasoning.is_empty() { state.reasoning.insert(reply.tool_calls[0].id.clone(), reply.reasoning.clone()); }
        let mut in_flight = json!({"role": "assistant", "content": reply.text, "tool_calls": reply.tool_calls});
        memory::redact_history_value(std::slice::from_mut(&mut in_flight), &secret_map);
        state.history.push(in_flight.clone());
        state.last_good.push(in_flight.clone());
        let saved_bytes = serde_json::to_vec_pretty(&state.history)?;
        let saved_hash = memory::fnv1a_64(&saved_bytes);
        let before_len = state.history.len();
        session::write_atomic(&paths.history, &saved_bytes, false)?;

        if chrome.is_none() { chrome = chrome_cdp::discover(Some(&paths.root), options.chrome_cdp.as_deref(), options.chrome_data_dir.as_deref()); }
        let results: Vec<(String, String)> = std::thread::scope(|scope| {
            // Spawn all tool calls concurrently before joining.
            #[allow(clippy::needless_collect)]
            let handles: Vec<_> = reply.tool_calls.iter().map(|call| {
                let c = chrome.clone();
                scope.spawn(move || execute_call(paths, c.as_ref(), call, cancelled))
            }).collect();
            handles.into_iter().zip(&reply.tool_calls).map(|(h, call)| {
                (call.id.clone(), h.join().unwrap_or_else(|_| json!({"error": "tool thread panicked"}).to_string()))
            }).collect()
        });

        state.meter.tool_calls += reply.tool_calls.len() as u64;
        if let Some(w) = &mut state.atif {
            w.record_agent(&reply, reason_txt.as_deref(), &secrets::redact(&reply.text, &secret_map), Some(&results), &secret_map, &state.meter);
        }

        let (edit_note, extra_after) = adopt_history_edit(paths, &mut state.history, saved_hash, saved_bytes.len(), before_len, in_flight, &results, &secret_map, &mut state.edited_pending, &mut state.meter);
        paths.save_meter(&state.meter)?;
        let meter_line = state.meter.summary_line_with_window(ctx_window, state.history.len() + results.len() + extra_after.len());
        for (idx, (call_id, content)) in results.into_iter().enumerate() {
            let base_body = format!("{content}\n[meter] {meter_line}");
            state.last_good.push(json!({"role": "tool", "tool_call_id": call_id, "content": base_body}));
            let body = if idx == 0 { match &edit_note { Some(n) => format!("{base_body}\n{n}"), None => base_body } } else { base_body };
            state.history.push(json!({"role": "tool", "tool_call_id": call_id, "content": body}));
        }
        state.history.extend(extra_after);
        paths.save_history(&state.history)?;
    }

    let _ = paths.save_meter(&state.meter);
    bail!("Reached max tool rounds ({}) in one turn", options.max_rounds)
}

fn drain_steer_queue(options: &AgentOptions, paths: &SessionPaths, secret_map: &BTreeMap<String, String>, state: &mut TurnState) -> Result<()> {
    let Some(q) = &options.steer_queue else { return Ok(()); };
    let drained: Vec<SteerMessage> = q.lock().map(|mut g| g.drain(..).collect()).unwrap_or_default();
    if drained.is_empty() { return Ok(()); }
    for item in drained {
        let text = secrets::redact(&item.text, secret_map);
        if let Some(w) = &mut state.atif { w.push_user(&text, &state.meter); }
        let mut m = json!({"role": "user", "content": text});
        if !item.images.is_empty() { m["images"] = json!(item.images); }
        state.history.push(m.clone());
        state.last_good.push(m);
    }
    paths.save_history(&state.history)
}

fn call_with_recovery(
    model: &ModelClient, paths: &SessionPaths, sys: &str, ctx_window: u64,
    secret_map: &BTreeMap<String, String>, state: &mut TurnState,
) -> Result<ModelReply> {
    let (mut overflow_trims, mut reverted, mut stripped_imgs) = (0u8, false, false);
    for _attempt in 0..5 {
        let outbound = attach_in_turn_reasoning(&state.history, &state.reasoning);
        match model.complete_with_workspace(&paths.session_id, sys, outbound.as_deref().unwrap_or(&state.history), Some(&paths.workspace)) {
            Ok(r) => {
                state.edited_pending = false;
                state.last_good = state.history.clone();
                return Ok(r);
            }
            Err(err) => {
                if let Some(api_err) = err.downcast_ref::<ModelApiError>() {
                    if !state.reasoning.is_empty() && api_err.is_reasoning_error() {
                        state.reasoning.clear();
                        continue;
                    }
                    if !stripped_imgs && api_err.is_image_error() && model::strip_images_from_history(&mut state.history) > 0 {
                        stripped_imgs = true;
                        paths.save_history(&state.history)?;
                        continue;
                    }
                    if state.edited_pending && !reverted && api_err.is_transcript_rejection() {
                        reverted = true;
                        state.edited_pending = false;
                        state.reasoning.clear();
                        state.history = state.last_good.clone();
                        let snippet = &api_err.body[..session::floor_char_boundary(&api_err.body, 600)];
                        state.history.push(json!({"role": "user", "content": format!("[harness] the API rejected your edited history.json (HTTP {}); restored last accepted history. Error: {snippet}", api_err.status)}));
                        paths.save_history(&state.history)?;
                        continue;
                    }
                    let high_ctx_400 = api_err.is_transcript_rejection() && state.meter.last_context_tokens >= 128_000.min(ctx_window / 2);
                    if overflow_trims < 2 && (api_err.is_context_overflow() || high_ctx_400) && memory::archive_and_trim_history(paths, &mut state.history, &mut state.meter, secret_map).unwrap_or(false) {
                        overflow_trims += 1;
                        state.edited_pending = false;
                        state.reasoning.clear();
                        state.last_good = state.history.clone();
                        paths.save_history(&state.history)?;
                        paths.save_meter(&state.meter)?;
                        continue;
                    }
                }
                return Err(err);
            }
        }
    }
    bail!("model call failed after recovery attempts")
}

fn parse_image_msg(raw: &str, secret_map: &BTreeMap<String, String>) -> Option<Value> {
    let t = raw.trim();
    let s = t.strip_prefix("```").map_or(t, |r| {
        r.split_once('\n').filter(|(l, _)| l.trim().is_empty() || l.trim().eq_ignore_ascii_case("json"))
            .and_then(|(_, b)| b.strip_suffix("```")).map(str::trim).filter(|b| !b.contains("```")).unwrap_or("")
    });
    let Value::Object(obj) = s.starts_with('{').then(|| serde_json::from_str::<Value>(s).ok()).flatten()? else { return None; };
    if obj.get("role").and_then(Value::as_str) != Some("user") || !obj.keys().all(|k| matches!(k.as_str(), "role" | "content" | "images")) { return None; }
    let imgs: Vec<&str> = obj.get("images")?.as_array()?.iter().map(|v| v.as_str().map(str::trim).filter(|p| !p.is_empty())).collect::<Option<Vec<_>>>().filter(|v| !v.is_empty())?;
    let content = match obj.get("content") { None => String::new(), Some(Value::String(c)) => secrets::redact(c, secret_map), _ => return None };
    let note = "[harness: loaded images from your JSON reply; next time append to $YOHAKU_HISTORY via bash]";
    Some(json!({"role": "user", "content": if content.trim().is_empty() { note.into() } else { format!("{content}\n{note}") }, "images": imgs}))
}

fn execute_call(paths: &SessionPaths, chrome: Option<&chrome_cdp::ChromeEndpoints>, call: &ToolCall, cancelled: &Arc<AtomicBool>) -> String {
    if call.name != "bash" { return json!({"error": format!("unknown tool '{}'; only 'bash' is available", call.name)}).to_string(); }
    let Some(command) = call.arguments["command"].as_str() else { return json!({"error": "missing required string argument 'command'"}).to_string(); };
    match bash::run(paths, chrome, command, call.arguments["timeout_s"].as_u64().unwrap_or(120), cancelled) {
        Ok(res) => serde_json::to_string(&res).unwrap_or(res.output),
        Err(err) => json!({"error": format!("{err:#}")}).to_string(),
    }
}
