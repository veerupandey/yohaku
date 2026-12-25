mod atif;
mod history;
#[cfg(test)]
mod tests;

pub use history::{record_observation, repair_orphaned_tool_calls, repair_orphaned_tool_calls_with_runs};

use crate::{bash, chrome_cdp, events, memory, model::{self, ModelApiError, ModelClient, ModelReply, ToolCall}, prompt, secrets, session::{self, Meter, SessionPaths}};
use anyhow::{bail, Result};
use atif::{extract_reasoning_text, AtifWriter};
use history::{adopt_history_edit, attach_in_turn_reasoning, drain_observations, repair_orphaned_tool_calls_for_turn};
use serde::Serialize;
use serde_json::{json, Value};
use std::{collections::{BTreeMap, HashMap, VecDeque}, fs, path::PathBuf, sync::{atomic::{AtomicBool, Ordering}, mpsc, Arc, Mutex}, time::{Duration, Instant}};

pub const DEFAULT_MAX_ROUNDS: usize = 1000;
pub const MAX_ALLOWED_ROUNDS: usize = 10_000;
pub const DEFAULT_CHECKPOINT_ROUNDS: usize = 50;
const WRAP_UP_NOTE: &str = "[harness] Tool execution has ended for this turn. Reply in plain text without calling tools. Report the verified outcome. If unfinished, explain what is complete, what remains, and the next concrete step. Ask a specific question only if user input is needed.";
const WRAP_UP_FALLBACK: &str = "I've paused this run and saved its progress. Reply \"continue\" and I'll pick up from where I left off.";

#[derive(Debug)]
pub struct SteerMessage { pub text: String, pub images: Vec<String>, pub ack_items: Vec<(PathBuf, String)>, pub adopted: Option<mpsc::Sender<()>> }
pub type SteerQueue = Arc<Mutex<VecDeque<SteerMessage>>>;

#[derive(Debug, Clone)]
pub struct AgentOptions { pub chrome_cdp: Option<String>, pub chrome_data_dir: Option<PathBuf>, pub max_rounds: usize, pub checkpoint_rounds: usize, pub steer_queue: Option<SteerQueue>, pub atif_path: Option<PathBuf>, pub ack_items: Vec<(PathBuf, String)> }
impl Default for AgentOptions {
    fn default() -> Self {
        Self { chrome_cdp: None, chrome_data_dir: None, max_rounds: session::env_parse("YOHAKU_MAX_ROUNDS", DEFAULT_MAX_ROUNDS).clamp(1, MAX_ALLOWED_ROUNDS), checkpoint_rounds: session::env_parse("YOHAKU_CHECKPOINT_ROUNDS", DEFAULT_CHECKPOINT_ROUNDS), steer_queue: None, atif_path: None, ack_items: Vec::new() }
    }
}

fn format_elapsed(d: Duration) -> String {
    match d.as_secs() { s if s < 60 => format!("{s}s"), s if s < 3600 => format!("{}m{:02}s", s / 60, s % 60), s => format!("{}h{:02}m", s / 3600, (s % 3600) / 60) }
}

fn budget_harness_note(round_no: usize, max_rounds: usize, checkpoint_rounds: usize, elapsed: &str) -> (Option<String>, bool) {
    match max_rounds.saturating_sub(round_no) {
        1 => (Some("[harness] Last tool round remaining before a hard limit. Complete essential actions now; a text-only reply follows if you use tools.".into()), false),
        5 => (Some("[harness] 5 tool rounds remain before a hard limit. Prioritize finishing and verifying; if it won't finish in time, save resumable state before the limit.".into()), false),
        r if r > 5 && checkpoint_rounds > 0 && round_no.is_multiple_of(checkpoint_rounds) => (
            Some(format!("[harness] Checkpoint: {round_no} rounds, {elapsed} elapsed. Continue autonomously while making progress. If stalled, reassess your approach. Preserve useful progress and request input only when genuinely blocked.")),
            true,
        ),
        _ => (None, false),
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct TurnOutput {
    pub session: String, pub reply: String, pub files: Vec<String>, pub meter: Meter, pub cancelled: bool,
    #[serde(skip_serializing_if = "Option::is_none")] pub stopped_reason: Option<String>,
}

struct TurnState {
    history: Vec<Value>, last_good: Vec<Value>, meter: Meter, reasoning: HashMap<String, Vec<Value>>,
    image_cache: HashMap<String, String>, edited_pending: bool, atif: Option<AtifWriter>,
}

#[allow(clippy::too_many_arguments)]
fn write_turn_state(paths: &SessionPaths, conv_id: &str, turn_id: &str, state: &str, round: usize, calls: &[String], completed: &[String], in_flight: &[String]) {
    let _ = session::write_json(&paths.turn_state_path(), &json!({"conversation_id": conv_id, "turn_id": turn_id, "state": state, "round": round, "updated_at_ms": session::now_ms(), "calls": calls, "completed": completed, "in_flight": in_flight}), true);
}

fn finish_cancelled(paths: &SessionPaths, conv_id: &str, turn_id: &str, round: usize, meter: Meter) -> TurnOutput {
    let _ = paths.save_meter(&meter);
    write_turn_state(paths, conv_id, turn_id, "cancelled", round, &[], &[], &[]);
    TurnOutput { session: paths.session_id.clone(), reply: "Stopped.".into(), files: Vec::new(), meter, cancelled: true, stopped_reason: Some("cancelled".into()) }
}

fn commit_event_acks(paths: &SessionPaths, items: &[(PathBuf, String)]) {
    if items.is_empty() { return; }
    let ids: Vec<String> = items.iter().map(|(_, id)| id.clone()).collect();
    if let Err(e) = events::record_adopted(&paths.root, &paths.session_id, &ids) { eprintln!("adopted event record failed (preserving spool files): {e:#}"); return; }
    for (p, _) in items { if let Err(e) = events::ack(p) { eprintln!("event ack failed {}: {e}", p.display()); } }
}

pub fn run_turn(model: &ModelClient, paths: &SessionPaths, options: &AgentOptions, user_text: &str, images: &[String], cancelled: &Arc<AtomicBool>, mut on_event: impl FnMut(&str)) -> Result<TurnOutput> {
    paths.ensure_dirs()?;
    let (turn_id, conv_id) = (format!("t-{}", &uuid::Uuid::new_v4().simple().to_string()[..10]), paths.conversation_id());
    let secret_map = secrets::resolve_all(&paths.root);
    let secret_needles = secrets::needles(&secret_map);
    let prior_ts = session::read_json::<Value>(&paths.turn_state_path()).filter(|v| v["state"].as_str() == Some("running") && v["conversation_id"].as_str() == Some(conv_id.as_str()));
    let prior_tid = prior_ts.as_ref().and_then(|v| v["turn_id"].as_str()).map(str::to_owned);
    let prior_tr = prior_tid.as_deref().map(|t| (t, prior_ts.as_ref().and_then(|v| v["round"].as_u64()).unwrap_or(1) as usize));
    let prior_calls: Vec<String> = prior_ts.as_ref().map(|v| {
        let ord = session::str_array(&v["calls"]);
        if !ord.is_empty() { ord } else { session::str_array(&v["completed"]).into_iter().chain(session::str_array(&v["in_flight"])).collect() }
    }).unwrap_or_default();
    let (mut history, corrupt_note) = match paths.load_history() {
        Ok(h) => (repair_orphaned_tool_calls_for_turn(paths, prior_tr, h), None),
        Err(err) => {
            let backup = paths.session_dir.join(format!("history.corrupt.{}.json", session::now_ms()));
            let _ = fs::rename(&paths.history, &backup);
            let _ = paths.save_history(&[]);
            (Vec::new(), Some(format!("[note] Previous history.json was corrupted ({err}); backed up to {} and reset.\n\n", backup.display())))
        }
    };
    let (recovered_obs, recovered_obs_paths) = if prior_tr.is_some() && !prior_calls.is_empty() { drain_observations(paths, prior_tr, &prior_calls) } else { (Vec::new(), Vec::new()) };
    history.extend(recovered_obs);
    let max_rounds = options.max_rounds.max(1);
    let mut user_msg = json!({"role": "user", "content": match corrupt_note { Some(n) => format!("{n}{user_text}"), None => user_text.to_owned() }});
    if !images.is_empty() { user_msg["images"] = json!(images); }
    if !options.ack_items.is_empty() { user_msg["event_ids"] = json!(options.ack_items.iter().map(|(_, id)| id.as_str()).collect::<Vec<_>>()); }
    history.push(user_msg);
    memory::redact_history_with_needles(&mut history, &secret_needles);
    paths.save_history(&history)?;
    for p in recovered_obs_paths { let _ = fs::remove_file(p); }
    commit_event_acks(paths, &options.ack_items);

    let mut meter = paths.load_meter();
    meter.turns += 1;
    let (turn_start, start_tools) = (Instant::now(), meter.tool_calls);
    let (global_mem, session_mem) = (memory::load_bounded_memory(&paths.global_memory, memory::MEMORY_MAX_BYTES, &secret_map), memory::load_bounded_memory(&paths.memory, memory::MEMORY_MAX_BYTES, &secret_map));
    let (memory_files, memory_omitted) = memory::list_memory_files(&paths.root, 30);
    let (skills, secret_names) = (session::list_skills(&paths.root), secrets::list_names(&paths.root));
    let mut chrome = chrome_cdp::discover(Some(&paths.root), options.chrome_cdp.as_deref(), options.chrome_data_dir.as_deref());
    let sys = prompt::system_prompt(paths, chrome.as_ref(), &global_mem, &session_mem, &memory_files, memory_omitted, &skills, &secret_names);
    let ctx_window = model.config().context_window.unwrap_or_else(|| memory::context_window_for_model(model.model_name()));
    let atif = AtifWriter::new(options.atif_path.clone().or_else(|| session::env_str("YOHAKU_ATIF_PATH").map(PathBuf::from)), &paths.session_id, model.model_name(), &sys, history.last().and_then(|m| m["content"].as_str()).unwrap_or(""), &meter);
    let mut state = TurnState { last_good: history.clone(), history, meter, reasoning: HashMap::new(), image_cache: HashMap::new(), edited_pending: false, atif };
    let mut no_tool_retries = 0u8;

    for round in 0..max_rounds {
        let round_no = round + 1;
        if cancelled.load(Ordering::Relaxed) { return Ok(finish_cancelled(paths, &conv_id, &turn_id, round_no, state.meter)); }
        drain_steer_queue(options, paths, &secret_needles, &mut state)?;
        write_turn_state(paths, &conv_id, &turn_id, "running", round_no, &[], &[], &[]);
        on_event(&format!("thinking (round {round_no})"));

        let initial_hint = (max_rounds == 1 && round == 0).then_some("[harness] Last tool round (1/1). Complete essential actions now; a text-only reply follows if you use tools.");
        let reply = match call_with_recovery(model, paths, &conv_id, &sys, ctx_window, &secret_map, &secret_needles, &mut state, initial_hint, cancelled) {
            Ok(r) => r,
            Err(_) if cancelled.load(Ordering::Relaxed) => return Ok(finish_cancelled(paths, &conv_id, &turn_id, round_no, state.meter)),
            Err(err) => { write_turn_state(paths, &conv_id, &turn_id, "failed", round_no, &[], &[], &[]); return Err(err); }
        };
        state.meter.record_model_call_priced(reply.usage.input_tokens, reply.usage.cached_tokens, reply.usage.output_tokens, reply.usage.duration_ms, Some(&model.config().pricing));
        let _ = paths.save_meter(&state.meter);
        if cancelled.load(Ordering::Relaxed) { return Ok(finish_cancelled(paths, &conv_id, &turn_id, round_no, state.meter)); }
        let reason_txt = extract_reasoning_text(&reply.reasoning);

        if reply.tool_calls.is_empty() {
            let redacted = if reply.text.trim().is_empty() { String::new() } else { secrets::redact_with_needles(&reply.text, &secret_needles) };
            if reply.truncated {
                if no_tool_retries < 3 {
                    no_tool_retries += 1;
                    if let Some(w) = &mut state.atif { w.record_agent(&reply, reason_txt.as_deref(), &redacted, None, &secret_map, &state.meter); w.push_user("[truncated: max_tokens]", &state.meter); }
                    for msg in [(!redacted.is_empty()).then(|| json!({"role": "assistant", "content": redacted})), Some(json!({"role": "user", "content": "[truncated: max_tokens]"}))].into_iter().flatten() {
                        state.history.push(msg.clone()); state.last_good.push(msg);
                    }
                    paths.save_history(&state.history)?;
                    continue;
                }
                write_turn_state(paths, &conv_id, &turn_id, "failed", round_no, &[], &[], &[]);
                bail!("model output remained truncated after 3 retries");
            }
            let final_text = if redacted.is_empty() { "Done.".into() } else { redacted };
            if let Some(w) = &mut state.atif { w.record_agent(&reply, reason_txt.as_deref(), &final_text, None, &secret_map, &state.meter); }
            state.history.push(json!({"role": "assistant", "content": final_text}));
            paths.save_history(&state.history)?;
            paths.save_meter(&state.meter)?;
            write_turn_state(paths, &conv_id, &turn_id, "completed", round_no, &[], &[], &[]);
            on_event("done");
            let files = paths.drain_outbox()?.into_iter().map(|p| p.display().to_string()).collect();
            return Ok(TurnOutput { session: paths.session_id.clone(), reply: final_text, files, meter: state.meter, cancelled: false, stopped_reason: None });
        }
        no_tool_retries = 0;

        if !reply.reasoning.is_empty() { state.reasoning.insert(reply.tool_calls[0].id.clone(), reply.reasoning.clone()); }
        let mut in_flight = json!({"role": "assistant", "content": reply.text, "tool_calls": reply.tool_calls});
        memory::redact_history_with_needles(std::slice::from_mut(&mut in_flight), &secret_needles);
        state.history.push(in_flight.clone());
        state.last_good.push(in_flight.clone());
        let (saved_bytes, before_len) = (serde_json::to_vec_pretty(&state.history)?, state.history.len());
        let saved_hash = memory::fnv1a_64(&saved_bytes);
        session::write_atomic(&paths.history, &saved_bytes, false)?;

        let call_ids: Vec<String> = reply.tool_calls.iter().map(|c| c.id.clone()).collect();
        write_turn_state(paths, &conv_id, &turn_id, "running", round_no, &call_ids, &[], &call_ids);
        on_event(&format!("running {} tool call(s) (round {round_no})", call_ids.len()));

        if chrome.is_none() { chrome = chrome_cdp::discover(Some(&paths.root), options.chrome_cdp.as_deref(), options.chrome_data_dir.as_deref()); }
        let results: Vec<(String, String)> = std::thread::scope(|scope| {
            let (tx, rx) = mpsc::channel::<(usize, String, String)>();
            for (idx, call) in reply.tool_calls.iter().enumerate() {
                let (c, tx, exec_scope) = (chrome.clone(), tx.clone(), format!("{turn_id}-r{round_no}-i{idx}"));
                scope.spawn(move || {
                    let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| execute_call(paths, c.as_ref(), &exec_scope, call, cancelled)))
                        .unwrap_or_else(|_| json!({"error": "tool thread panicked"}).to_string());
                    let _ = tx.send((idx, call.id.clone(), out));
                });
            }
            drop(tx);
            let mut ordered: Vec<Option<(String, String)>> = vec![None; reply.tool_calls.len()];
            let (mut done_ids, mut pending_ids) = (Vec::new(), call_ids.clone());
            for (idx, id, out) in rx {
                done_ids.push(id.clone()); pending_ids.retain(|x| x != &id);
                write_turn_state(paths, &conv_id, &turn_id, "running", round_no, &call_ids, &done_ids, &pending_ids);
                ordered[idx] = Some((id, out));
            }
            ordered.into_iter().zip(&reply.tool_calls).map(|(opt, call)| opt.unwrap_or_else(|| (call.id.clone(), json!({"error": "tool thread panicked"}).to_string()))).collect()
        });

        state.meter.tool_calls += reply.tool_calls.len() as u64;
        if let Some(w) = &mut state.atif { w.record_agent(&reply, reason_txt.as_deref(), &secrets::redact_with_needles(&reply.text, &secret_needles), Some(&results), &secret_map, &state.meter); }

        let (edit_note, extra_after) = adopt_history_edit(paths, &mut state.history, saved_hash, saved_bytes.len(), before_len, in_flight, &results, &secret_needles, &mut state.edited_pending, &mut state.meter);
        let (observed, obs_paths) = drain_observations(paths, Some((&turn_id, round_no)), &call_ids);
        paths.save_meter(&state.meter)?;
        let (remaining, turn_tools, turn_elapsed) = (max_rounds.saturating_sub(round_no), state.meter.tool_calls.saturating_sub(start_tools), format_elapsed(turn_start.elapsed()));
        let (budget_note, is_checkpoint) = budget_harness_note(round_no, max_rounds, options.checkpoint_rounds, &turn_elapsed);
        if is_checkpoint { on_event(&format!("checkpoint (round {round_no}/{max_rounds}, elapsed {turn_elapsed}, tools {turn_tools})")); }
        let meter_line = format!(
            "round={round_no}/{max_rounds} remaining={remaining} turn_tools={turn_tools} turn_elapsed={turn_elapsed} {}",
            state.meter.summary_line_with_window(ctx_window, state.history.len() + results.len() + extra_after.len() + observed.len())
        );
        let last_idx = results.len().saturating_sub(1);
        for (idx, (call_id, content)) in results.into_iter().enumerate() {
            let mut base = format!("{content}\n[meter] {meter_line}");
            if idx == last_idx { if let Some(n) = &budget_note { base.push('\n'); base.push_str(n); } }
            state.last_good.push(json!({"role": "tool", "tool_call_id": call_id, "content": base}));
            let body = if idx == 0 { match &edit_note { Some(n) => format!("{base}\n{n}"), None => base } } else { base };
            state.history.push(json!({"role": "tool", "tool_call_id": call_id, "content": body}));
        }
        state.history.extend(extra_after);
        for obs in observed { state.last_good.push(obs.clone()); state.history.push(obs); }
        paths.save_history(&state.history)?;
        for p in obs_paths { let _ = fs::remove_file(p); }
    }

    if cancelled.load(Ordering::Relaxed) { return Ok(finish_cancelled(paths, &conv_id, &turn_id, max_rounds, state.meter)); }
    write_turn_state(paths, &conv_id, &turn_id, "finalizing", max_rounds, &[], &[], &[]);
    on_event(&format!("wrapping up (round {max_rounds}/{max_rounds})"));

    let msg = match call_with_recovery(model, paths, &conv_id, &sys, ctx_window, &secret_map, &secret_needles, &mut state, Some(WRAP_UP_NOTE), cancelled) {
        Ok(reply) => {
            state.meter.record_model_call_priced(reply.usage.input_tokens, reply.usage.cached_tokens, reply.usage.output_tokens, reply.usage.duration_ms, Some(&model.config().pricing));
            let _ = paths.save_meter(&state.meter);
            if cancelled.load(Ordering::Relaxed) { return Ok(finish_cancelled(paths, &conv_id, &turn_id, max_rounds, state.meter)); }
            let text = if reply.tool_calls.is_empty() && !reply.truncated && !reply.text.trim().is_empty() {
                secrets::redact_with_needles(&reply.text, &secret_needles)
            } else { WRAP_UP_FALLBACK.to_owned() };
            if let Some(w) = &mut state.atif { w.record_agent(&reply, extract_reasoning_text(&reply.reasoning).as_deref(), &text, None, &secret_map, &state.meter); }
            text
        }
        Err(_) if cancelled.load(Ordering::Relaxed) => return Ok(finish_cancelled(paths, &conv_id, &turn_id, max_rounds, state.meter)),
        Err(err) => {
            if state.edited_pending && err.downcast_ref::<ModelApiError>().is_some_and(ModelApiError::is_transcript_rejection) {
                state.edited_pending = false;
                state.history = state.last_good.clone();
            }
            WRAP_UP_FALLBACK.to_owned()
        }
    };

    state.history.push(json!({"role": "assistant", "content": msg}));
    paths.save_history(&state.history)?;
    let _ = paths.save_meter(&state.meter);
    write_turn_state(paths, &conv_id, &turn_id, "paused", max_rounds, &[], &[], &[]);
    on_event("paused (max_rounds)");
    let files = paths.drain_outbox()?.into_iter().map(|p| p.display().to_string()).collect();
    Ok(TurnOutput { session: paths.session_id.clone(), reply: msg, files, meter: state.meter, cancelled: false, stopped_reason: Some("max_rounds".into()) })
}

fn drain_steer_queue(options: &AgentOptions, paths: &SessionPaths, secret_needles: &[String], state: &mut TurnState) -> Result<()> {
    let Some(q) = &options.steer_queue else { return Ok(()); };
    let drained: Vec<SteerMessage> = q.lock().map(|mut g| g.drain(..).collect()).unwrap_or_default();
    if drained.is_empty() { return Ok(()); }
    let (mut to_ack, mut adopted_txs) = (Vec::new(), Vec::new());
    for item in drained {
        let text = secrets::redact_with_needles(&item.text, secret_needles);
        if let Some(w) = &mut state.atif { w.push_user(&text, &state.meter); }
        let mut m = json!({"role": "user", "content": text});
        if !item.images.is_empty() { m["images"] = json!(item.images); }
        if !item.ack_items.is_empty() { m["event_ids"] = json!(item.ack_items.iter().map(|(_, id)| id.as_str()).collect::<Vec<_>>()); }
        state.history.push(m.clone()); state.last_good.push(m);
        to_ack.extend(item.ack_items);
        if let Some(tx) = item.adopted { adopted_txs.push(tx); }
    }
    paths.save_history(&state.history)?;
    commit_event_acks(paths, &to_ack);
    for tx in adopted_txs { let _ = tx.send(()); }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn call_with_recovery(
    model: &ModelClient, paths: &SessionPaths, conv_id: &str, sys: &str, ctx_window: u64,
    secret_map: &BTreeMap<String, String>, secret_needles: &[String], state: &mut TurnState,
    transient_note: Option<&str>, cancelled: &AtomicBool,
) -> Result<ModelReply> {
    let (mut overflow_trims, mut reverted, mut stripped_imgs) = (0u8, false, 0u8);
    for _attempt in 0..6 {
        if cancelled.load(Ordering::Relaxed) { bail!("turn cancelled"); }
        let mut outbound = attach_in_turn_reasoning(&state.history, &state.reasoning);
        if let Some(note) = transient_note {
            outbound.get_or_insert_with(|| state.history.clone()).push(json!({"role": "user", "content": note}));
        }
        match model.complete_with_cache(conv_id, sys, outbound.as_deref().unwrap_or(&state.history), Some(&paths.workspace), Some(&mut state.image_cache)) {
            Ok(r) => {
                state.edited_pending = false;
                state.last_good = state.history.clone();
                return Ok(r);
            }
            Err(err) => {
                if let Some(api_err) = err.downcast_ref::<ModelApiError>() {
                    if !state.reasoning.is_empty() && api_err.is_reasoning_error() { state.reasoning.clear(); continue; }
                    if stripped_imgs < 2 && api_err.is_image_error() {
                        let removed = if stripped_imgs == 0 { model::strip_latest_images_from_history(&mut state.history) } else { model::strip_images_from_history(&mut state.history) };
                        if removed > 0 { stripped_imgs += 1; paths.save_history(&state.history)?; continue; }
                    }
                    if state.edited_pending && !reverted && api_err.is_transcript_rejection() {
                        reverted = true; state.edited_pending = false; state.reasoning.clear(); state.history = state.last_good.clone();
                        let snippet = secrets::redact_with_needles(&api_err.body[..session::floor_char_boundary(&api_err.body, 600)], secret_needles);
                        state.history.push(json!({"role": "user", "content": format!("[harness] the API rejected your edited history.json (HTTP {}); restored last accepted history. Error: {snippet}", api_err.status)}));
                        paths.save_history(&state.history)?; continue;
                    }
                    let high_ctx_400 = api_err.is_transcript_rejection() && state.meter.last_context_tokens >= 128_000.min(ctx_window / 2);
                    if overflow_trims < 2 && (api_err.is_context_overflow() || high_ctx_400) && memory::archive_and_trim_history(paths, &mut state.history, &mut state.meter, secret_map).unwrap_or(false) {
                        overflow_trims += 1; state.edited_pending = false; state.reasoning.clear(); state.last_good = state.history.clone();
                        paths.save_history(&state.history)?; paths.save_meter(&state.meter)?; continue;
                    }
                    if stripped_imgs < 2 && api_err.is_transcript_rejection() {
                        let removed = if stripped_imgs == 0 { model::strip_latest_images_from_history(&mut state.history) } else { model::strip_images_from_history(&mut state.history) };
                        if removed > 0 { stripped_imgs += 1; paths.save_history(&state.history)?; continue; }
                    }
                }
                return Err(err);
            }
        }
    }
    bail!("model call failed after recovery attempts")
}

fn execute_call(paths: &SessionPaths, chrome: Option<&chrome_cdp::ChromeEndpoints>, turn_id: &str, call: &ToolCall, cancelled: &Arc<AtomicBool>) -> String {
    if call.name != "bash" { return json!({"error": format!("unknown tool '{}'; only 'bash' is available", call.name)}).to_string(); }
    let Some(command) = call.arguments["command"].as_str() else { return json!({"error": "missing required string argument 'command'"}).to_string(); };
    match bash::run_call_in_turn(paths, chrome, Some(turn_id), &call.id, command, call.arguments["timeout_s"].as_u64().unwrap_or(120), cancelled) {
        Ok(res) => serde_json::to_string(&res).unwrap_or(res.output),
        Err(err) => json!({"error": format!("{err:#}")}).to_string(),
    }
}
