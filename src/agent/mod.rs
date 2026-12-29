mod atif;
mod history;
#[cfg(test)]
mod tests;

pub use history::{record_observation, repair_orphaned_tool_calls, repair_orphaned_tool_calls_with_runs};

use crate::{bash, chrome_cdp, control::{RouteMode, RoutePolicy, RouterEngine, Tier}, diag, events, memory, model::{self, ModelApiError, ModelClient, ModelReply, Protocol, ToolCall}, prompt, secrets, session::{self, Meter, SessionPaths}};
use anyhow::{bail, Result};
use atif::{extract_reasoning_text, AtifWriter};
use history::{adopt_history_edit, assistant_calls_fingerprint, attach_in_turn_reasoning, drain_observations, estimate_reasoning_map_tokens, remap_reasoning_by_source, repair_orphaned_tool_calls_for_turn, ReasoningMap};
use serde::Serialize;
use serde_json::{json, Value};
use std::{collections::{BTreeSet, HashMap, HashSet, VecDeque}, fs, path::PathBuf, sync::{atomic::{AtomicBool, Ordering}, mpsc, Arc, Mutex}, time::{Duration, Instant}};

pub const DEFAULT_MAX_ROUNDS: usize = 1000;
pub const MAX_ALLOWED_ROUNDS: usize = 10_000;
pub const DEFAULT_CHECKPOINT_ROUNDS: usize = 50;
const WRAP_UP_NOTE_DAEMON: &str = "[harness] Tool execution has ended for this turn. Reply in plain text without calling tools. Report the verified outcome. If unfinished, explain what is complete, what remains, and the next concrete step. Ask a specific question only if user input is needed.";
const WRAP_UP_NOTE_HEADLESS: &str = "[harness] Tool execution has ended for this turn. Reply in plain text without calling tools. Report the verified outcome, what is complete, and what remains.";
const WRAP_UP_FALLBACK: &str = "I've paused this run and saved its progress. Reply \"continue\" and I'll pick up from where I left off.";

#[derive(Debug)]
pub struct SteerMessage { pub text: String, pub images: Vec<String>, pub ack_items: Vec<(PathBuf, String)>, pub adopted: Option<mpsc::Sender<()>> }
pub type SteerQueue = Arc<Mutex<VecDeque<SteerMessage>>>;

#[derive(Debug, Clone)]
pub struct AgentOptions {
    pub chrome_cdp: Option<String>, pub chrome_data_dir: Option<PathBuf>, pub max_rounds: usize, pub checkpoint_rounds: usize,
    pub steer_queue: Option<SteerQueue>, pub atif_path: Option<PathBuf>, pub ack_items: Vec<(PathBuf, String)>,
    pub route_policy: RoutePolicy, pub active_tier: Option<Tier>, pub active_spec: Option<String>,
    pub profile_key: Option<String>, pub provider_epoch_suffix: Option<String>,
    pub failover_specs: Vec<(Tier, String)>, pub providers_dir: Option<PathBuf>, pub admission_gen: Option<u64>,
    pub daemon_active: bool,
}
impl Default for AgentOptions {
    fn default() -> Self {
        Self {
            chrome_cdp: None, chrome_data_dir: None,
            max_rounds: session::env_parse("YOHAKU_MAX_ROUNDS", DEFAULT_MAX_ROUNDS).clamp(1, MAX_ALLOWED_ROUNDS),
            checkpoint_rounds: session::env_parse("YOHAKU_CHECKPOINT_ROUNDS", DEFAULT_CHECKPOINT_ROUNDS),
            steer_queue: None, atif_path: None, ack_items: Vec::new(),
            route_policy: RoutePolicy::from_env(), active_tier: None, active_spec: None,
            profile_key: None, provider_epoch_suffix: None, failover_specs: Vec::new(), providers_dir: None, admission_gen: None,
            daemon_active: false,
        }
    }
}

fn format_elapsed(d: Duration) -> String {
    match d.as_secs() { s if s < 60 => format!("{s}s"), s if s < 3600 => format!("{}m{:02}s", s / 60, s % 60), s => format!("{}h{:02}m", s / 3600, (s % 3600) / 60) }
}

fn budget_harness_note(round_no: usize, max_rounds: usize, checkpoint_rounds: usize, elapsed: &str, daemon_active: bool) -> (Option<String>, bool) {
    match max_rounds.saturating_sub(round_no) {
        1 => (Some("[harness] Last tool round remaining before a hard limit. Complete essential actions now; a text-only reply follows if you use tools.".into()), false),
        5 => (Some("[harness] 5 tool rounds remain before a hard limit. Prioritize finishing and verifying; if it won't finish in time, save resumable state before the limit.".into()), false),
        r if r > 5 && checkpoint_rounds > 0 && round_no.is_multiple_of(checkpoint_rounds) => (
            Some(if daemon_active {
                format!("[harness] Checkpoint: {round_no} rounds, {elapsed} elapsed. Continue autonomously while making progress. If stalled, reassess your approach. Preserve useful progress and request input only when genuinely blocked.")
            } else {
                format!("[harness] Checkpoint: {round_no} rounds, {elapsed} elapsed. Continue autonomously; if stalled, reassess your approach and verify deliverables before replying.")
            }),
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

struct ToolResult { id: String, cmd: String, res: std::result::Result<bash::BashResult, String> }
impl ToolResult {
    fn model_content(&self) -> String {
        match &self.res { Ok(b) => b.format_for_model(), Err(e) => e.clone() }
    }
    fn canonical_json(&self) -> String {
        match &self.res { Ok(b) => b.to_canonical_json(), Err(e) => e.clone() }
    }
}

struct TurnState {
    history: Vec<Value>, last_good: Vec<Value>, meter: Meter,
    reasoning: ReasoningMap, last_good_reasoning: ReasoningMap,
    image_cache: HashMap<String, String>, edited_pending: bool, edit_reverted_this_round: bool,
    atif: Option<AtifWriter>, router: RouterEngine,
    failover_client: Option<ModelClient>, active_spec: Option<String>, admission_gen: Option<u64>,
    failover_specs: VecDeque<(Tier, String)>, providers_dir: PathBuf, outbound_conv_id: String,
    seen_outputs: HashMap<(i32, u64, usize), (usize, String)>,
    seen_output_order: VecDeque<(i32, u64, usize)>,
    recent_failures: VecDeque<(usize, i32, u64, Option<u64>)>,
    last_repeat_nudged: Option<(i32, u64)>,
    recent_exact_obs: VecDeque<(usize, u64)>,
    last_obs_nudged: Option<u64>,
}

impl TurnState {
    fn model<'a>(&'a self, base: &'a ModelClient) -> &'a ModelClient { self.failover_client.as_ref().unwrap_or(base) }
    fn clear_seen_outputs(&mut self) { self.seen_outputs.clear(); self.seen_output_order.clear(); }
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
    let _session_lock = crate::control::acquire_session_lock(paths, 2_000)?;
    crate::control::recover_pending_rewind(paths)?;
    let (turn_id, conv_id) = (format!("t-{}", &uuid::Uuid::new_v4().simple().to_string()[..10]), paths.conversation_id());
    let (turn_secrets, turn_redactor) = secrets::resolve_with_redactor(&paths.root);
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
    let (recovered_obs, recovered_obs_paths) = if prior_tr.is_some() && !prior_calls.is_empty() { drain_observations(paths, prior_tr, &prior_calls, &[]) } else { (Vec::new(), Vec::new()) };
    history.extend(recovered_obs);
    let max_rounds = options.max_rounds.max(1);
    let mut user_msg = json!({"role": "user", "content": match corrupt_note { Some(n) => format!("{n}{user_text}"), None => user_text.to_owned() }});
    if !images.is_empty() { user_msg["images"] = json!(images); }
    if !options.ack_items.is_empty() { user_msg["event_ids"] = json!(options.ack_items.iter().map(|(_, id)| id.as_str()).collect::<Vec<_>>()); }
    history.push(user_msg);
    memory::redact_history_with_redactor(&mut history, &turn_redactor);
    paths.save_history(&history)?;
    for p in recovered_obs_paths { let _ = fs::remove_file(p); }
    commit_event_acks(paths, &options.ack_items);

    let mut meter = paths.load_meter();
    meter.turns = meter.turns.saturating_add(1);
    let (turn_start, start_tools) = (Instant::now(), meter.tool_calls);
    let (global_mem, session_mem) = (memory::load_bounded_memory_with_redactor(&paths.global_memory, memory::MEMORY_MAX_BYTES, &turn_redactor), memory::load_bounded_memory_with_redactor(&paths.memory, memory::MEMORY_MAX_BYTES, &turn_redactor));
    let (memory_files, memory_omitted) = memory::list_memory_files(&paths.root, 30);
    let (skills, secret_names) = (session::list_skills(&paths.root), secrets::list_names(&paths.root));
    let mut chrome = chrome_cdp::discover(Some(&paths.root), options.chrome_cdp.as_deref(), options.chrome_data_dir.as_deref());
    let sys = prompt::system_prompt(paths, chrome.as_ref(), &global_mem, &session_mem, &memory_files, memory_omitted, &skills, &secret_names, options.daemon_active);
    let mut ctx_window = model.config().context_window.unwrap_or_else(|| memory::context_window_for_model(model.model_name()));
    let atif = AtifWriter::new(options.atif_path.clone().or_else(|| session::env_str("YOHAKU_ATIF_PATH").map(PathBuf::from)), &paths.session_id, model.model_name(), &sys, history.last().and_then(|m| m["content"].as_str()).unwrap_or(""), &meter);
    let router = RouterEngine::load_or_new(paths, &options.route_policy, options.active_tier, options.profile_key.clone());
    let outbound_conv_id = match options.provider_epoch_suffix.as_deref().filter(|s| !s.is_empty()) {
        Some(suf) => format!("{conv_id}-{suf}"),
        None => conv_id.clone(),
    };
    let mut state = TurnState {
        last_good: history.clone(), history, meter,
        reasoning: HashMap::new(), last_good_reasoning: HashMap::new(),
        image_cache: HashMap::new(), edited_pending: false, edit_reverted_this_round: false, atif, router,
        failover_client: None, active_spec: options.active_spec.clone(), admission_gen: options.admission_gen,
        failover_specs: options.failover_specs.iter().cloned().collect(),
        providers_dir: options.providers_dir.clone().unwrap_or_else(model::providers_dir),
        outbound_conv_id,
        seen_outputs: HashMap::new(), seen_output_order: VecDeque::new(),
        recent_failures: VecDeque::new(), last_repeat_nudged: None,
        recent_exact_obs: VecDeque::new(), last_obs_nudged: None,
    };
    let bash_sessions = bash::SessionPool::default();
    let (mut no_tool_retries, mut empty_retries) = (0u8, 0u8);
    let mut pending_retry_note: Option<String> = None;
    let effective_redactor = || -> Arc<secrets::Redactor> {
        let (fresh_map, fresh_red) = secrets::resolve_with_redactor(&paths.root);
        if fresh_map == turn_secrets { return turn_redactor.clone(); }
        if turn_secrets.is_empty() { return fresh_red; }
        let mut merged = turn_secrets.clone();
        for (k, v) in fresh_map { merged.insert(format!("__fresh_{k}"), v); }
        secrets::redactor_for_map(&merged)
    };

    for round in 0..max_rounds {
        let round_no = round + 1;
        if cancelled.load(Ordering::Relaxed) { return Ok(finish_cancelled(paths, &conv_id, &turn_id, round_no, state.meter)); }
        let redactor = effective_redactor();
        drain_steer_queue(options, paths, &redactor, &mut state)?;
        write_turn_state(paths, &conv_id, &turn_id, "running", round_no, &[], &[], &[]);
        on_event(&format!("thinking (round {round_no})"));

        let retry_note = pending_retry_note.take();
        let initial_hint = retry_note.as_deref().or_else(|| (max_rounds == 1 && round == 0).then_some("[harness] Last tool round (1/1). Complete essential actions now; a text-only reply follows if you use tools."));
        state.edit_reverted_this_round = false;
        let reply = match call_with_recovery(model, paths, &conv_id, &sys, &mut ctx_window, options.route_policy.mode, &redactor, &mut state, initial_hint, None, true, cancelled, &mut on_event) {
            Ok(r) => r,
            Err(_) if cancelled.load(Ordering::Relaxed) => return Ok(finish_cancelled(paths, &conv_id, &turn_id, round_no, state.meter)),
            Err(err) => { write_turn_state(paths, &conv_id, &turn_id, "failed", round_no, &[], &[], &[]); return Err(err); }
        };
        let active_cfg = state.model(model).config().clone();
        state.meter.record_model_call_for_protocol(reply.usage.input_tokens, reply.usage.cache_creation_tokens, reply.usage.cached_tokens, reply.usage.output_tokens, reply.usage.duration_ms, Some(&active_cfg.pricing), active_cfg.protocol == Protocol::Anthropic);
        let last_cache_pct = (reply.usage.input_tokens > 0 && reply.usage.cache_reported)
            .then(|| ((reply.usage.cached_tokens.saturating_mul(100)) / reply.usage.input_tokens).min(100) as u8);
        state.router.observe_model_usage(reply.usage.input_tokens, reply.usage.cached_tokens);
        let _ = paths.save_meter(&state.meter);
        if cancelled.load(Ordering::Relaxed) { return Ok(finish_cancelled(paths, &conv_id, &turn_id, round_no, state.meter)); }
        let reason_txt = extract_reasoning_text(&reply.reasoning);

        // Guard against executing ANY tool call from a truncated or incomplete (content_filter/refusal) batch!
        if (reply.truncated || reply.incomplete) && !reply.tool_calls.is_empty() {
            let note = "[harness] [truncated: tool call response hit max_tokens; issue a shorter command or split into smaller steps]";
            if let Some(w) = &mut state.atif {
                w.record_agent(&reply, reason_txt.as_deref(), &redactor.redact_str(&reply.text), None, &redactor, &state.meter);
                if reply.truncated && no_tool_retries < 3 { w.push_user(note, &state.meter); }
            }
            if !reply.truncated {
                write_turn_state(paths, &conv_id, &turn_id, "failed", round_no, &[], &[], &[]);
                bail!("model response was incomplete (content_filter/refusal); refused to execute partial tool calls");
            }
            if no_tool_retries < 3 {
                no_tool_retries += 1;
                pending_retry_note = Some(note.to_owned());
                continue;
            }
            write_turn_state(paths, &conv_id, &turn_id, "failed", round_no, &[], &[], &[]);
            bail!("model tool call remained truncated after 3 retries");
        }

        if reply.tool_calls.is_empty() {
            let redacted = if reply.text.trim().is_empty() { String::new() } else { redactor.redact_str(&reply.text).into_owned() };
            if reply.truncated {
                if let Some(w) = &mut state.atif {
                    w.record_agent(&reply, reason_txt.as_deref(), &redacted, None, &redactor, &state.meter);
                    if no_tool_retries < 3 { w.push_user("[truncated: max_tokens]", &state.meter); }
                }
                if no_tool_retries < 3 {
                    no_tool_retries += 1;
                    // Only persist partial assistant text when non-empty (and never on Anthropic with thinking enabled where missing thinking block causes 400).
                    if !redacted.is_empty() && active_cfg.protocol != Protocol::Anthropic {
                        let asst = json!({"role": "assistant", "content": redacted});
                        let usr = json!({"role": "user", "content": "[truncated: max_tokens]"});
                        state.history.push(asst.clone()); state.last_good.push(asst);
                        state.history.push(usr.clone()); state.last_good.push(usr);
                        paths.save_history(&state.history)?;
                    } else {
                        pending_retry_note = Some("[harness] [truncated: max_tokens] Continue concisely or run a bash command.".into());
                    }
                    continue;
                }
                write_turn_state(paths, &conv_id, &turn_id, "failed", round_no, &[], &[], &[]);
                bail!("model output remained truncated after 3 retries");
            }
            if reply.incomplete {
                if let Some(w) = &mut state.atif { w.record_agent(&reply, reason_txt.as_deref(), &redacted, None, &redactor, &state.meter); }
                write_turn_state(paths, &conv_id, &turn_id, "failed", round_no, &[], &[], &[]);
                bail!("model response was incomplete; refused to accept partial output");
            }
            if redacted.is_empty() {
                let note = "[harness] Your previous response contained no command or final reply. Run a bash command or provide your final answer.";
                if let Some(w) = &mut state.atif {
                    w.record_agent(&reply, reason_txt.as_deref(), "", None, &redactor, &state.meter);
                    if empty_retries < 2 { w.push_user(note, &state.meter); }
                }
                if empty_retries < 2 {
                    empty_retries += 1;
                    pending_retry_note = Some(note.to_owned());
                    continue;
                }
                write_turn_state(paths, &conv_id, &turn_id, "failed", round_no, &[], &[], &[]);
                bail!("model returned empty completion without a command or reply after retries");
            }
            if let Some(w) = &mut state.atif { w.record_agent(&reply, reason_txt.as_deref(), &redacted, None, &redactor, &state.meter); }
            state.history.push(json!({"role": "assistant", "content": redacted}));
            paths.save_history(&state.history)?;
            state.router.observe_turn_complete();
            state.router.persist(paths);
            paths.save_meter(&state.meter)?;
            write_turn_state(paths, &conv_id, &turn_id, "completed", round_no, &[], &[], &[]);
            on_event("done");
            let files = paths.drain_outbox()?.into_iter().map(|p| p.display().to_string()).collect();
            return Ok(TurnOutput { session: paths.session_id.clone(), reply: redacted, files, meter: state.meter, cancelled: false, stopped_reason: None });
        }
        no_tool_retries = 0; empty_retries = 0;

        let mut in_flight = json!({"role": "assistant", "content": reply.text, "tool_calls": reply.tool_calls});
        memory::redact_history_with_redactor(std::slice::from_mut(&mut in_flight), &redactor);
        let asst_idx = state.history.len();
        let lg_idx = state.last_good.len();
        if !reply.reasoning.is_empty() {
            if let Some(fp) = assistant_calls_fingerprint(&in_flight) {
                let entry = Arc::new((active_cfg.protocol.clone(), active_cfg.model.clone(), reply.reasoning.clone()));
                state.reasoning.insert((asst_idx, fp), entry.clone());
                state.last_good_reasoning.insert((lg_idx, fp), entry);
            }
        }
        state.history.push(in_flight.clone());
        state.last_good.push(in_flight.clone());
        let (saved_bytes, before_len) = (serde_json::to_vec_pretty(&state.history)?, state.history.len());
        let saved_hash = memory::fnv1a_64(&saved_bytes);
        session::write_atomic(&paths.history, &saved_bytes, false)?;

        let call_ids: Vec<String> = reply.tool_calls.iter().map(|c| c.id.clone()).collect();
        write_turn_state(paths, &conv_id, &turn_id, "running", round_no, &call_ids, &[], &call_ids);
        on_event(&format!("running {} tool call(s) (round {round_no})", call_ids.len()));

        if chrome.is_none() { chrome = chrome_cdp::discover(Some(&paths.root), options.chrome_cdp.as_deref(), options.chrome_data_dir.as_deref()); }
        let tool_results: Vec<ToolResult> = std::thread::scope(|scope| {
            let (tx, rx) = mpsc::channel::<(usize, ToolResult)>();
            for (idx, call) in reply.tool_calls.iter().enumerate() {
                let (c, tx, exec_scope, pool_ref) = (chrome.clone(), tx.clone(), format!("{turn_id}-r{round_no}-i{idx}"), &bash_sessions);
                scope.spawn(move || {
                    let tr = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| execute_call(pool_ref, paths, c.as_ref(), &exec_scope, call, cancelled)))
                        .unwrap_or_else(|_| ToolResult { id: call.id.clone(), cmd: String::new(), res: Err(json!({"error": "tool thread panicked"}).to_string()) });
                    let _ = tx.send((idx, tr));
                });
            }
            drop(tx);
            let mut ordered: Vec<Option<ToolResult>> = (0..reply.tool_calls.len()).map(|_| None).collect();
            let (mut done_ids, mut pending_ids) = (Vec::new(), call_ids.clone());
            for (idx, tr) in rx {
                done_ids.push(tr.id.clone()); pending_ids.retain(|x| x != &tr.id);
                write_turn_state(paths, &conv_id, &turn_id, "running", round_no, &call_ids, &done_ids, &pending_ids);
                ordered[idx] = Some(tr);
            }
            ordered.into_iter().zip(&reply.tool_calls).map(|(opt, call)| opt.unwrap_or_else(|| ToolResult {
                id: call.id.clone(), cmd: String::new(), res: Err(json!({"error": "tool thread panicked"}).to_string()),
            })).collect()
        });

        let post_redactor = effective_redactor();
        if !Arc::ptr_eq(&post_redactor, &redactor) {
            memory::redact_history_with_redactor(&mut state.history, &post_redactor);
            memory::redact_history_with_redactor(&mut state.last_good, &post_redactor);
            memory::redact_history_with_redactor(std::slice::from_mut(&mut in_flight), &post_redactor);
        }
        state.meter.tool_calls = state.meter.tool_calls.saturating_add(reply.tool_calls.len() as u64);
        if let Some(w) = &mut state.atif {
            let canon: Vec<(String, String)> = tool_results.iter().map(|t| (t.id.clone(), t.canonical_json())).collect();
            w.record_agent(&reply, reason_txt.as_deref(), &post_redactor.redact_str(&reply.text), Some(&canon), &post_redactor, &state.meter);
        }

        let (edit_note, extra_after) = adopt_history_edit(
            paths, &mut state.history, saved_hash, saved_bytes.len(), before_len, in_flight, &call_ids,
            &post_redactor, &mut state.edited_pending, &mut state.meter, &mut state.reasoning,
        );
        if edit_note.is_some() { state.clear_seen_outputs(); }
        let active_session_dirs = bash_sessions.active_run_dirs();
        let (observed, obs_paths) = drain_observations(paths, Some((&turn_id, round_no)), &call_ids, &active_session_dirs);
        paths.save_meter(&state.meter)?;
        let (remaining, turn_tools, turn_elapsed) = (max_rounds.saturating_sub(round_no), state.meter.tool_calls.saturating_sub(start_tools), format_elapsed(turn_start.elapsed()));
        let (budget_note, is_checkpoint) = budget_harness_note(round_no, max_rounds, options.checkpoint_rounds, &turn_elapsed, options.daemon_active);
        if is_checkpoint { on_event(&format!("checkpoint (round {round_no}/{max_rounds}, elapsed {turn_elapsed}, tools {turn_tools})")); }

        if state.router.enabled {
            let outcomes: Vec<(&str, std::result::Result<&bash::BashResult, &str>)> = tool_results.iter()
                .map(|t| (t.cmd.as_str(), t.res.as_ref().map_err(String::as_str))).collect();
            state.router.observe_tool_round(&outcomes, state.edit_reverted_this_round);
        }

        // Factual 3-repeat observation across >= 3 distinct rounds (failures, timeouts, and identical successful polling loops; 100% uncaged).
        let mut repeat_note: Option<String> = None;
        let (mut round_fail_keys, mut round_obs_keys) = (HashSet::<(i32, u64)>::new(), HashSet::<u64>::new());
        for tr in &tool_results {
            if let Ok(b) = &tr.res {
                if !b.cancelled && (b.timed_out || b.exit_code != 0) {
                    let tail_lines: Vec<&str> = b.output.lines().rev().filter(|l| !l.trim().is_empty()).take(3).collect();
                    let sample: String = tail_lines.into_iter().rev().collect::<Vec<_>>().join("\n");
                    let mut norm = String::new();
                    diag::strip_volatile(&sample, 240, &mut norm);
                    let mut norm_cmd = String::new();
                    diag::strip_volatile(&tr.cmd, 120, &mut norm_cmd);
                    let cmd_err_sig = memory::fnv1a_64(format!("{norm_cmd}\0{norm}\0{}", b.timed_out).as_bytes());
                    let err_only_sig = (!norm.is_empty()).then(|| memory::fnv1a_64(norm.as_bytes()));
                    let key = (b.exit_code, cmd_err_sig);
                    if round_fail_keys.insert(key) {
                        if state.recent_failures.len() >= 12 { state.recent_failures.pop_front(); }
                        state.recent_failures.push_back((round_no, b.exit_code, cmd_err_sig, err_only_sig));
                        let distinct_rounds: BTreeSet<usize> = state.recent_failures.iter()
                            .filter(|&&(_, ec, cs, es)| ec == b.exit_code && (cs == cmd_err_sig || (err_only_sig.is_some() && es == err_only_sig)))
                            .map(|&(r, _, _, _)| r).collect();
                        if distinct_rounds.len() >= 3 && state.last_repeat_nudged != Some(key) {
                            state.last_repeat_nudged = Some(key);
                            let tail: Vec<String> = distinct_rounds.iter().rev().take(3).rev().map(|r| r.to_string()).collect();
                            repeat_note = Some(format!("[harness] Same failure signature (exit={}) observed {} times (rounds {}).", b.exit_code, distinct_rounds.len(), tail.join(", ")));
                        }
                    }
                } else if !b.cancelled && b.exit_code == 0 {
                    let exact_sig = memory::fnv1a_64(format!("{}\0{}", tr.cmd.trim(), b.output).as_bytes());
                    if round_obs_keys.insert(exact_sig) {
                        if state.recent_exact_obs.len() >= 12 { state.recent_exact_obs.pop_front(); }
                        state.recent_exact_obs.push_back((round_no, exact_sig));
                        let matches: Vec<usize> = state.recent_exact_obs.iter().filter(|&&(_, sg)| sg == exact_sig).map(|&(r, _)| r).collect();
                        if matches.len() >= 3 && state.last_obs_nudged != Some(exact_sig) && repeat_note.is_none() {
                            state.last_obs_nudged = Some(exact_sig);
                            let tail: Vec<String> = matches.iter().rev().take(3).rev().map(|r| r.to_string()).collect();
                            repeat_note = Some(format!("[observation] Rounds {} returned identical output for the same command.", tail.join(", ")));
                        }
                    }
                }
            }
        }

        let compact_on = bash::compact_receipts_enabled();
        let last_idx = tool_results.len().saturating_sub(1);
        let mut rendered_bodies: Vec<(String, String)> = Vec::with_capacity(tool_results.len());
        for tr in tool_results {
            let base = if let Ok(b) = &tr.res {
                if compact_on && !b.timed_out && !b.cancelled && b.session_tag.is_none() && b.killed_by_signal.is_none() && !b.bg_process_alive && b.output.len() >= 1024 {
                    let cleaned = bash::clean_terminal_preview(&post_redactor.redact_str(&b.output));
                    let k = (b.exit_code, memory::fnv1a_64(cleaned.as_bytes()), cleaned.len());
                    if let Some((prev_r, prev_s)) = state.seen_outputs.get(&k) {
                        if prev_s.as_str() == cleaned.as_str() && round_no.saturating_sub(*prev_r) <= 12 {
                            format!("exit={} {}ms stdout={} stderr={}\n[identical to round {prev_r} ({} bytes)]", b.exit_code, b.duration_ms, b.stdout_bytes, b.stderr_bytes, cleaned.len())
                        } else {
                            let body = post_redactor.redact_str(&tr.model_content()).into_owned();
                            state.seen_outputs.insert(k, (round_no, cleaned));
                            body
                        }
                    } else {
                        if state.seen_outputs.len() >= 32 {
                            if let Some(old_k) = state.seen_output_order.pop_front() { state.seen_outputs.remove(&old_k); }
                        }
                        state.seen_output_order.push_back(k);
                        state.seen_outputs.insert(k, (round_no, cleaned));
                        post_redactor.redact_str(&tr.model_content()).into_owned()
                    }
                } else { post_redactor.redact_str(&tr.model_content()).into_owned() }
            } else { post_redactor.redact_str(&tr.model_content()).into_owned() };
            rendered_bodies.push((tr.id, base));
        }

        let new_tok_est: u64 = rendered_bodies.iter().map(|(_, b)| memory::estimate_str_tokens(b)).sum();
        let next_ctx_est = state.meter.last_context_tokens.saturating_add(reply.usage.output_tokens).saturating_add(new_tok_est);
        let meter_line = format!(
            "round={round_no}/{max_rounds} remaining={remaining} turn_tools={turn_tools} turn_elapsed={turn_elapsed} {}",
            state.meter.compact_model_line_with_cache(active_cfg.context_window, state.history.len() + rendered_bodies.len() + extra_after.len() + observed.len(), last_cache_pct, Some(next_ctx_est)),
        );
        for (idx, (tid, mut base)) in rendered_bodies.into_iter().enumerate() {
            if idx == last_idx {
                base.push_str("\n[meter] "); base.push_str(&meter_line);
                if let Some(n) = &repeat_note { base.push('\n'); base.push_str(n); }
                if let Some(n) = &budget_note { base.push('\n'); base.push_str(n); }
            }
            let tool_good = json!({"role": "tool", "tool_call_id": tid, "content": base});
            state.last_good.push(tool_good);
            let body = if idx == 0 { match &edit_note { Some(n) => format!("{base}\n{n}"), None => base } } else { base };
            state.history.push(json!({"role": "tool", "tool_call_id": tid, "content": body}));
        }
        state.history.extend(extra_after);
        for obs in observed { state.last_good.push(obs.clone()); state.history.push(obs); }
        paths.save_history(&state.history)?;
        state.router.persist(paths);
        for p in obs_paths { let _ = fs::remove_file(p); }
        bash::prune_old_runs_in(&paths.runs);
    }

    if cancelled.load(Ordering::Relaxed) { return Ok(finish_cancelled(paths, &conv_id, &turn_id, max_rounds, state.meter)); }
    write_turn_state(paths, &conv_id, &turn_id, "finalizing", max_rounds, &[], &[], &[]);
    on_event(&format!("wrapping up (round {max_rounds}/{max_rounds})"));

    let wrap_redactor = effective_redactor();
    let wrap_note = if options.daemon_active { WRAP_UP_NOTE_DAEMON } else { WRAP_UP_NOTE_HEADLESS };
    let msg = match call_with_recovery(model, paths, &conv_id, &sys, &mut ctx_window, options.route_policy.mode, &wrap_redactor, &mut state, Some(wrap_note), Some(Some("low")), false, cancelled, &mut on_event) {
        Ok(reply) => {
            let active_cfg = state.model(model).config().clone();
            state.meter.record_model_call_for_protocol(reply.usage.input_tokens, reply.usage.cache_creation_tokens, reply.usage.cached_tokens, reply.usage.output_tokens, reply.usage.duration_ms, Some(&active_cfg.pricing), active_cfg.protocol == Protocol::Anthropic);
            let _ = paths.save_meter(&state.meter);
            if cancelled.load(Ordering::Relaxed) { return Ok(finish_cancelled(paths, &conv_id, &turn_id, max_rounds, state.meter)); }
            let text = if reply.tool_calls.is_empty() && !reply.truncated && !reply.incomplete && !reply.text.trim().is_empty() {
                wrap_redactor.redact_str(&reply.text).into_owned()
            } else { WRAP_UP_FALLBACK.to_owned() };
            if let Some(w) = &mut state.atif { w.record_agent(&reply, extract_reasoning_text(&reply.reasoning).as_deref(), &text, None, &wrap_redactor, &state.meter); }
            text
        }
        Err(_) if cancelled.load(Ordering::Relaxed) => return Ok(finish_cancelled(paths, &conv_id, &turn_id, max_rounds, state.meter)),
        Err(err) => {
            if state.edited_pending && err.downcast_ref::<ModelApiError>().is_some_and(ModelApiError::is_transcript_rejection) {
                state.edited_pending = false;
                state.reasoning = state.last_good_reasoning.clone();
                state.history = state.last_good.clone();
            }
            WRAP_UP_FALLBACK.to_owned()
        }
    };

    state.history.push(json!({"role": "assistant", "content": msg}));
    paths.save_history(&state.history)?;
    state.router.persist(paths);
    let _ = paths.save_meter(&state.meter);
    write_turn_state(paths, &conv_id, &turn_id, "paused", max_rounds, &[], &[], &[]);
    on_event("paused (max_rounds)");
    let files = paths.drain_outbox()?.into_iter().map(|p| p.display().to_string()).collect();
    Ok(TurnOutput { session: paths.session_id.clone(), reply: msg, files, meter: state.meter, cancelled: false, stopped_reason: Some("max_rounds".into()) })
}

fn drain_steer_queue(options: &AgentOptions, paths: &SessionPaths, redactor: &Arc<secrets::Redactor>, state: &mut TurnState) -> Result<()> {
    let Some(q) = &options.steer_queue else { return Ok(()); };
    let drained: Vec<SteerMessage> = q.lock().map(|mut g| g.drain(..).collect()).unwrap_or_default();
    if drained.is_empty() { return Ok(()); }
    let (mut to_ack, mut adopted_txs) = (Vec::new(), Vec::new());
    for item in drained {
        let text = redactor.redact_str(&item.text).into_owned();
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
    base_model: &ModelClient, paths: &SessionPaths, base_conv_id: &str, sys: &str, ctx_window: &mut u64,
    route_mode: RouteMode, redactor: &Arc<secrets::Redactor>, state: &mut TurnState, transient_note: Option<&str>,
    effort_override: Option<Option<&str>>, tools_enabled: bool, cancelled: &AtomicBool, on_event: &mut impl FnMut(&str),
) -> Result<ModelReply> {
    let (mut overflow_trims, mut shed_reasoning, mut reverted, mut stripped_imgs, mut failovers) = (0u8, false, false, 0u8, 0u8);
    let mut tried: HashSet<String> = state.active_spec.iter().cloned().collect();
    type MtrSnapshot = (Vec<Value>, ReasoningMap, ReasoningMap, Meter, bool);
    let mut mtr_rollback: Option<MtrSnapshot> = None;
    let restore_mtr = |state: &mut TurnState, rb: &mut Option<MtrSnapshot>| {
        if let Some((orig_h, orig_r, orig_lgr, orig_m, orig_ed)) = rb.take() {
            state.history = orig_h; state.reasoning = orig_r; state.last_good_reasoning = orig_lgr;
            state.meter = orig_m; state.edited_pending = orig_ed;
        }
    };
    let try_strip_images = |state: &mut TurnState, stripped: &mut u8, mtr_active: bool| -> Result<bool> {
        if *stripped >= 2 { return Ok(false); }
        let removed = if *stripped == 0 { model::strip_latest_images_from_history(&mut state.history) } else { model::strip_images_from_history(&mut state.history) };
        if removed > 0 {
            *stripped += 1;
            if !mtr_active { paths.save_history(&state.history)?; }
            return Ok(true);
        }
        Ok(false)
    };
    for _attempt in 0..10 {
        if cancelled.load(Ordering::Relaxed) { restore_mtr(state, &mut mtr_rollback); bail!("turn cancelled"); }
        let (proto, model_name) = { let c = state.model(base_model).config(); (c.protocol.clone(), c.model.clone()) };
        let mut outbound = attach_in_turn_reasoning(&state.history, &state.reasoning, proto.clone(), &model_name);
        if let Some(note) = transient_note {
            let msgs = outbound.get_or_insert_with(|| state.history.clone());
            // On OpenAiCompat/OpenAiResponses, append transient retry notes onto the trailing tool/user message
            // so `last_user_index` never advances (preserving KV prefix cache & avoiding [user, user] 400s).
            if proto != Protocol::Anthropic {
                if let Some(last) = msgs.last_mut().filter(|m| matches!(m["role"].as_str(), Some("tool" | "user"))) {
                    let prev = last["content"].as_str().unwrap_or("");
                    last["content"] = json!(if prev.is_empty() { note.to_owned() } else { format!("{prev}\n{note}") });
                } else {
                    msgs.push(json!({"role": "user", "content": note}));
                }
            } else {
                msgs.push(json!({"role": "user", "content": note}));
            }
        }
        let fast_failover = route_mode == RouteMode::Auto && state.active_spec.is_some() && failovers < 6 && {
            let now = session::now_ms();
            state.failover_specs.iter().any(|(_, s)| {
                !tried.contains(s)
                    && crate::control::is_spec_admissible_now(&paths.root, s, now)
                    && model::ProviderConfig::resolve_saved_profile_strict(s, &state.providers_dir, session::env_str).is_ok()
            })
        };
        let cid = state.outbound_conv_id.clone();
        let res = {
            let client = state.failover_client.as_ref().unwrap_or(base_model);
            client.complete_with_controls(&cid, sys, outbound.as_deref().unwrap_or(&state.history), Some(&paths.workspace), Some(&mut state.image_cache), fast_failover, effort_override, tools_enabled, Some(cancelled))
        };
        match res {
            Ok(r) => {
                if route_mode == RouteMode::Auto {
                    if let Some(spec) = state.active_spec.as_deref() { crate::control::record_provider_success(&paths.root, spec, state.admission_gen); }
                }
                if mtr_rollback.take().is_some() { paths.save_history(&state.history)?; paths.save_meter(&state.meter)?; }
                state.edited_pending = false;
                state.last_good = state.history.clone();
                state.last_good_reasoning = state.reasoning.clone();
                return Ok(r);
            }
            Err(err) => {
                if let Some(api_err) = err.downcast_ref::<ModelApiError>() {
                    if route_mode == RouteMode::Auto && api_err.is_failover_eligible() {
                        if let Some(cur_spec) = state.active_spec.clone() {
                            let reason = crate::control::record_provider_failure_fenced(&paths.root, &cur_spec, api_err, state.admission_gen).map_or("error".into(), |(r, _)| r);
                            if failovers < 6 {
                                let health = crate::control::load_provider_health(&paths.root);
                                let now = session::now_ms();
                                while let Some((next_tier, next_spec)) = state.failover_specs.pop_front() {
                                    if !tried.insert(next_spec.clone()) || crate::control::spec_cooldown_until(&health, &next_spec, now).is_some() { continue; }
                                    if let Ok(cfg) = model::ProviderConfig::resolve_saved_profile_strict(&next_spec, &state.providers_dir, session::env_str) {
                                        if let Ok(next_client) = ModelClient::new(cfg.clone()) {
                                            let Some(gen) = crate::control::try_admit_provider(&paths.root, &next_spec, 30_000) else { continue; };
                                            failovers += 1;
                                            state.reasoning.clear();
                                            state.last_good_reasoning.clear();
                                            if let Some((_, ref mut r1, ref mut r2, _, _)) = mtr_rollback { r1.clear(); r2.clear(); }
                                            state.outbound_conv_id = format!("{base_conv_id}-fo-{}", next_spec.replace([':', '@'], "-"));
                                            *ctx_window = cfg.context_window.unwrap_or_else(|| memory::context_window_for_model(&cfg.model));
                                            state.router.active_tier = Some(next_tier);
                                            state.router.state.router.active = next_tier;
                                            state.router.profile_key = Some(format!("{:?}|{}|{}", cfg.protocol, cfg.url, cfg.model));
                                            state.router.persist(paths);
                                            state.admission_gen = Some(gen);
                                            state.active_spec = Some(next_spec.clone());
                                            state.failover_client = Some(next_client);
                                            on_event(&format!("failover -> {next_spec} ({reason})"));
                                            break;
                                        }
                                    }
                                }
                                if state.active_spec.as_deref() != Some(cur_spec.as_str()) { continue; }
                            }
                        }
                    }
                    if !state.reasoning.is_empty() && api_err.is_reasoning_error() {
                        if proto == Protocol::Anthropic {
                            let last_u = state.history.iter().rposition(|m| m["role"].as_str() == Some("user"));
                            let before_n = state.reasoning.len();
                            if let Some(lu) = last_u { state.reasoning.retain(|&(idx, _), _| idx > lu); }
                            if state.reasoning.len() < before_n { continue; }
                        } else {
                            state.reasoning.clear();
                            continue;
                        }
                    }
                    if api_err.is_image_error() && try_strip_images(state, &mut stripped_imgs, mtr_rollback.is_some())? { continue; }
                    if state.edited_pending && !reverted && api_err.is_transcript_rejection() {
                        restore_mtr(state, &mut mtr_rollback);
                        reverted = true; state.edited_pending = false; state.edit_reverted_this_round = true;
                        state.reasoning = state.last_good_reasoning.clone();
                        state.history = state.last_good.clone();
                        let snippet = redactor.redact_str(&api_err.body[..session::floor_char_boundary(&api_err.body, 600)]);
                        state.history.push(json!({"role": "user", "content": format!("[harness] the API rejected your edited history.json (HTTP {}); restored last accepted history. Error: {snippet}", api_err.status)}));
                        paths.save_history(&state.history)?; continue;
                    }
                    let reason_tok = estimate_reasoning_map_tokens(&state.reasoning);
                    let hist_tok = memory::estimate_history_tokens(&state.history);
                    let est_tok = hist_tok.saturating_add(reason_tok);
                    let high_ctx_400 = api_err.is_transcript_rejection() && (state.meter.last_context_tokens.max(hist_tok) >= 128_000.min((*ctx_window).saturating_mul(3) / 4));
                    // Lossless rung 0 before destructive MTR trimming: shed historical reasoning first (preserving active
                    // Anthropic extended-thinking tool exchange, and snapshotting reasoning into mtr_rollback!).
                    if !shed_reasoning && reason_tok >= 4_000 && (api_err.is_context_overflow() || high_ctx_400) {
                        let keep_after = if proto == Protocol::Anthropic {
                            state.history.iter().rposition(|m| m["role"].as_str() == Some("user"))
                        } else { None };
                        let before_n = state.reasoning.len();
                        let mut pruned = state.reasoning.clone();
                        match keep_after {
                            Some(last_u) => pruned.retain(|&(idx, _), _| idx > last_u),
                            None if proto == Protocol::Anthropic => {}
                            None => pruned.clear(),
                        }
                        if pruned.len() < before_n {
                            if mtr_rollback.is_none() {
                                mtr_rollback = Some((state.history.clone(), state.reasoning.clone(), state.last_good_reasoning.clone(), state.meter.clone(), state.edited_pending));
                            }
                            shed_reasoning = true;
                            state.reasoning = pruned;
                            continue;
                        }
                    }
                    if overflow_trims < 2 && (api_err.is_context_overflow() || high_ctx_400) {
                        if mtr_rollback.is_none() {
                            mtr_rollback = Some((state.history.clone(), state.reasoning.clone(), state.last_good_reasoning.clone(), state.meter.clone(), state.edited_pending));
                        }
                        if let Ok(Some(src_map)) = memory::archive_and_trim_history_mtr_with_map(paths, &mut state.history, &mut state.meter, redactor, overflow_trims > 0, Some(est_tok)) {
                            overflow_trims += 1;
                            remap_reasoning_by_source(&mut state.reasoning, &state.history, &src_map);
                            state.clear_seen_outputs();
                            continue;
                        }
                    }
                    if api_err.is_transcript_rejection() && try_strip_images(state, &mut stripped_imgs, mtr_rollback.is_some())? { continue; }
                }
                restore_mtr(state, &mut mtr_rollback);
                return Err(err);
            }
        }
    }
    restore_mtr(state, &mut mtr_rollback);
    bail!("model call failed after recovery attempts")
}

fn parse_opt_u64(v: &Value) -> Option<u64> {
    v.as_u64()
        .or_else(|| v.as_f64().filter(|f| f.is_finite() && *f >= 0.0).map(|f| f.round() as u64))
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
}

fn execute_call(pool: &bash::SessionPool, paths: &SessionPaths, chrome: Option<&chrome_cdp::ChromeEndpoints>, turn_id: &str, call: &ToolCall, cancelled: &Arc<AtomicBool>) -> ToolResult {
    if call.name != "bash" {
        return ToolResult { id: call.id.clone(), cmd: String::new(), res: Err(json!({"error": format!("unknown tool '{}'; only 'bash' is available", call.name)}).to_string()) };
    }
    if let Some(err) = &call.parse_error {
        return ToolResult { id: call.id.clone(), cmd: String::new(), res: Err(json!({"error": err}).to_string()) };
    }
    let session_name = call.arguments["session"].as_str().map(str::trim).filter(|s| !s.is_empty());
    let max_output_bytes = parse_opt_u64(&call.arguments["max_output_bytes"]).map(|n| n as usize);
    if let Some(sname) = session_name {
        let command = call.arguments["command"].as_str().unwrap_or("");
        let stdin_text = call.arguments["stdin"].as_str();
        let wait_ms = parse_opt_u64(&call.arguments["wait_ms"]);
        let kill = call.arguments["kill"].as_bool().unwrap_or(false);
        let until: Vec<String> = match &call.arguments["until"] {
            Value::String(s) if !s.is_empty() => vec![s.clone()],
            Value::Array(arr) => arr.iter().filter_map(Value::as_str).filter(|s| !s.is_empty()).take(16).map(str::to_owned).collect(),
            _ => Vec::new(),
        };
        let res = match bash::run_session_call(pool, paths, chrome, Some(turn_id), &call.id, sname, command, stdin_text, wait_ms, &until, kill, max_output_bytes, cancelled) {
            Ok(b) => Ok(b),
            Err(err) => Err(json!({"error": format!("{err:#}")}).to_string()),
        };
        return ToolResult { id: call.id.clone(), cmd: format!("session:{sname} {command}"), res };
    }
    let Some(command) = call.arguments["command"].as_str() else {
        let keys: Vec<&str> = call.arguments.as_object().map(|m| m.keys().map(String::as_str).collect()).unwrap_or_default();
        return ToolResult { id: call.id.clone(), cmd: String::new(), res: Err(json!({"error": format!("missing required string argument 'command' (got keys: {keys:?})")}).to_string()) };
    };
    let timeout_s = parse_opt_u64(&call.arguments["timeout_s"]).filter(|&n| n >= 1).unwrap_or(120);
    let pipefail = call.arguments["pipefail"].as_bool().unwrap_or(false);
    let res = match bash::run_call_in_turn(paths, chrome, Some(turn_id), &call.id, command, timeout_s, max_output_bytes, pipefail, cancelled) {
        Ok(b) => Ok(b),
        Err(err) => Err(json!({"error": format!("{err:#}")}).to_string()),
    };
    ToolResult { id: call.id.clone(), cmd: command.to_owned(), res }
}
