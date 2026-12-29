mod atif;
mod history;
#[cfg(test)]
mod tests;

pub use history::{record_observation, repair_orphaned_tool_calls, repair_orphaned_tool_calls_with_runs};

use crate::{bash, chrome_cdp, control::{ControlEngine, ControlMode, RoutePolicy, Tier}, epuc::{Authority, EpucEngine, LatticeLabel, ProvenanceLedger}, events, memory, model::{self, ModelApiError, ModelClient, ModelReply, Protocol, ToolCall}, prompt, secrets, session::{self, Meter, SessionPaths}};
use anyhow::{bail, Result};
use atif::{extract_reasoning_text, AtifWriter};
use history::{adopt_history_edit, attach_in_turn_reasoning, drain_observations, repair_orphaned_tool_calls_for_turn, ReasoningMap};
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
pub struct AgentOptions {
    pub chrome_cdp: Option<String>, pub chrome_data_dir: Option<PathBuf>, pub max_rounds: usize, pub checkpoint_rounds: usize,
    pub steer_queue: Option<SteerQueue>, pub atif_path: Option<PathBuf>, pub ack_items: Vec<(PathBuf, String)>,
    pub control_mode: ControlMode, pub route_policy: RoutePolicy, pub active_tier: Option<Tier>, pub active_spec: Option<String>,
    pub profile_key: Option<String>, pub provider_epoch_suffix: Option<String>,
    pub failover_specs: Vec<(Tier, String)>, pub providers_dir: Option<PathBuf>, pub admission_gen: Option<u64>,
}
impl Default for AgentOptions {
    fn default() -> Self {
        Self {
            chrome_cdp: None, chrome_data_dir: None,
            max_rounds: session::env_parse("YOHAKU_MAX_ROUNDS", DEFAULT_MAX_ROUNDS).clamp(1, MAX_ALLOWED_ROUNDS),
            checkpoint_rounds: session::env_parse("YOHAKU_CHECKPOINT_ROUNDS", DEFAULT_CHECKPOINT_ROUNDS),
            steer_queue: None, atif_path: None, ack_items: Vec::new(),
            control_mode: crate::control::parse_control_mode(None), route_policy: RoutePolicy::from_env(),
            active_tier: None, active_spec: None, profile_key: None, provider_epoch_suffix: None,
            failover_specs: Vec::new(), providers_dir: None, admission_gen: None,
        }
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
    history: Vec<Value>, last_good: Vec<Value>, meter: Meter,
    reasoning: ReasoningMap, last_good_reasoning: ReasoningMap,
    last_good_provenance: Option<ProvenanceLedger>,
    image_cache: HashMap<String, String>, edited_pending: bool, edit_reverted_this_round: bool,
    atif: Option<AtifWriter>, epuc: Option<EpucEngine>, control: ControlEngine,
    prefetch: Option<crate::diag::PrefetchEngine>,
    failover_client: Option<ModelClient>, active_spec: Option<String>, admission_gen: Option<u64>,
    failover_specs: VecDeque<(Tier, String)>, providers_dir: PathBuf, outbound_conv_id: String,
}

impl TurnState {
    fn model<'a>(&'a self, base: &'a ModelClient) -> &'a ModelClient { self.failover_client.as_ref().unwrap_or(base) }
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
    let secret_map = secrets::resolve_all(&paths.root);
    let secret_needles = secrets::needles(&secret_map);
    let prior_ts = session::read_json::<Value>(&paths.turn_state_path()).filter(|v| v["state"].as_str() == Some("running") && v["conversation_id"].as_str() == Some(conv_id.as_str()));
    let prior_tid = prior_ts.as_ref().and_then(|v| v["turn_id"].as_str()).map(str::to_owned);
    let prior_tr = prior_tid.as_deref().map(|t| (t, prior_ts.as_ref().and_then(|v| v["round"].as_u64()).unwrap_or(1) as usize));
    let prior_calls: Vec<String> = prior_ts.as_ref().map(|v| {
        let ord = session::str_array(&v["calls"]);
        if !ord.is_empty() { ord } else { session::str_array(&v["completed"]).into_iter().chain(session::str_array(&v["in_flight"])).collect() }
    }).unwrap_or_default();
    let ctrl_enabled = options.control_mode != ControlMode::Off || options.route_policy.is_active();
    let (mut history, corrupt_note) = match paths.load_history() {
        Ok(h) => {
            let orig_len = h.len();
            let repaired = repair_orphaned_tool_calls_for_turn(paths, prior_tr, h);
            if ctrl_enabled && repaired.len() != orig_len { crate::control::notify_external_history_rewrite(paths); }
            (repaired, None)
        }
        Err(err) => {
            let backup = paths.session_dir.join(format!("history.corrupt.{}.json", session::now_ms()));
            let _ = fs::rename(&paths.history, &backup);
            let _ = paths.save_history(&[]);
            if ctrl_enabled { crate::control::notify_external_history_rewrite(paths); }
            (Vec::new(), Some(format!("[note] Previous history.json was corrupted ({err}); backed up to {} and reset.\n\n", backup.display())))
        }
    };
    let (recovered_obs, recovered_obs_paths) = if prior_tr.is_some() && !prior_calls.is_empty() { drain_observations(paths, prior_tr, &prior_calls) } else { (Vec::new(), Vec::new()) };
    let rec_obs_range = history.len()..(history.len() + recovered_obs.len());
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
    meter.turns = meter.turns.saturating_add(1);
    let (turn_start, start_tools) = (Instant::now(), meter.tool_calls);
    let (global_mem, session_mem) = (memory::load_bounded_memory(&paths.global_memory, memory::MEMORY_MAX_BYTES, &secret_map), memory::load_bounded_memory(&paths.memory, memory::MEMORY_MAX_BYTES, &secret_map));
    let (memory_files, memory_omitted) = memory::list_memory_files(&paths.root, 30);
    let (skills, secret_names) = (session::list_skills(&paths.root), secrets::list_names(&paths.root));
    let mut chrome = chrome_cdp::discover(Some(&paths.root), options.chrome_cdp.as_deref(), options.chrome_data_dir.as_deref());
    let sys = prompt::system_prompt(paths, chrome.as_ref(), &global_mem, &session_mem, &memory_files, memory_omitted, &skills, &secret_names);
    let mut ctx_window = model.config().context_window.unwrap_or_else(|| memory::context_window_for_model(model.model_name()));
    let atif = AtifWriter::new(options.atif_path.clone().or_else(|| session::env_str("YOHAKU_ATIF_PATH").map(PathBuf::from)), &paths.session_id, model.model_name(), &sys, history.last().and_then(|m| m["content"].as_str()).unwrap_or(""), &meter);
    let is_anthropic = model.config().protocol == Protocol::Anthropic;
    let control = ControlEngine::load_or_new(paths, options.control_mode, options.route_policy.clone(), options.active_tier, options.profile_key.clone());
    let epuc = control.enabled.then(|| {
        let mut e = EpucEngine::load_or_new(paths, &model.config().pricing, is_anthropic, &history, control.initial_ws_fingerprint(), control.state.residual_taint);
        if !rec_obs_range.is_empty() {
            let cur_taint = e.provenance.sync_history(&history);
            for obs in &history[rec_obs_range] {
                e.provenance.record_message(obs, LatticeLabel { auth: Authority::ToolReceipt, taint: cur_taint });
            }
        }
        e
    });
    let outbound_conv_id = match options.provider_epoch_suffix.as_deref().filter(|s| !s.is_empty()) {
        Some(suf) => format!("{conv_id}-{suf}"),
        None => conv_id.clone(),
    };
    let (alpha_read, omega_write, beta_out) = model.config().pricing.normalized_rates(is_anthropic);
    let prefetch_off = matches!(session::env_str("YOHAKU_PREFETCH").as_deref().map(str::trim).map(str::to_ascii_lowercase).as_deref(), Some("0" | "off" | "false"));
    let prefetch = (options.control_mode != ControlMode::Off && !prefetch_off)
        .then(|| crate::diag::PrefetchEngine::new(paths.workspace.clone(), alpha_read, omega_write, beta_out, &control.state.prefetch_masks));
    let last_good_provenance = epuc.as_ref().map(|e| e.provenance.clone());
    let mut state = TurnState {
        last_good: history.clone(), history, meter,
        reasoning: HashMap::new(), last_good_reasoning: HashMap::new(), last_good_provenance,
        image_cache: HashMap::new(), edited_pending: false, edit_reverted_this_round: false, atif, epuc, control, prefetch,
        failover_client: None, active_spec: options.active_spec.clone(), admission_gen: options.admission_gen,
        failover_specs: options.failover_specs.iter().cloned().collect(),
        providers_dir: options.providers_dir.clone().unwrap_or_else(model::providers_dir),
        outbound_conv_id,
    };
    let mut no_tool_retries = 0u8;

    for round in 0..max_rounds {
        let round_no = round + 1;
        if cancelled.load(Ordering::Relaxed) { return Ok(finish_cancelled(paths, &conv_id, &turn_id, round_no, state.meter)); }
        drain_steer_queue(options, paths, &secret_needles, &mut state)?;
        write_turn_state(paths, &conv_id, &turn_id, "running", round_no, &[], &[], &[]);
        on_event(&format!("thinking (round {round_no})"));

        let initial_hint = (max_rounds == 1 && round == 0).then_some("[harness] Last tool round (1/1). Complete essential actions now; a text-only reply follows if you use tools.");
        state.edit_reverted_this_round = false;
        let reply = match call_with_recovery(model, paths, &conv_id, &sys, &mut ctx_window, options.route_policy.mode, &secret_map, &secret_needles, &mut state, initial_hint, cancelled, &mut on_event) {
            Ok(r) => r,
            Err(_) if cancelled.load(Ordering::Relaxed) => return Ok(finish_cancelled(paths, &conv_id, &turn_id, round_no, state.meter)),
            Err(err) => { write_turn_state(paths, &conv_id, &turn_id, "failed", round_no, &[], &[], &[]); return Err(err); }
        };
        let active_cfg = state.model(model).config().clone();
        let active_is_ant = active_cfg.protocol == Protocol::Anthropic;
        let tokens_before_round = if reply.usage.input_tokens > 0 { reply.usage.input_tokens } else { state.meter.last_context_tokens };
        state.meter.record_model_call_for_protocol(reply.usage.input_tokens, reply.usage.cache_creation_tokens, reply.usage.cached_tokens, reply.usage.output_tokens, reply.usage.duration_ms, Some(&active_cfg.pricing), active_is_ant);
        if let Some(ep) = &mut state.epuc { ep.observe_model_call(&state.history, reply.usage.input_tokens, reply.usage.cached_tokens); }
        state.control.observe_model_usage(reply.usage.input_tokens, reply.usage.cached_tokens);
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
            if let Some(ep) = &mut state.epuc {
                ep.provenance.sync_history(&state.history);
                if let Err(e) = ep.provenance.save_out_of_band(paths) { eprintln!("provenance save failed: {e:#}"); }
            }
            paths.save_history(&state.history)?;
            if let Some(pf) = &mut state.prefetch {
                pf.observe_next_round(&[]);
                state.control.state.prefetch_masks = pf.history_masks();
            }
            state.control.observe_turn_complete();
            state.control.persist(paths);
            paths.save_meter(&state.meter)?;
            write_turn_state(paths, &conv_id, &turn_id, "completed", round_no, &[], &[], &[]);
            on_event("done");
            let files = paths.drain_outbox()?.into_iter().map(|p| p.display().to_string()).collect();
            return Ok(TurnOutput { session: paths.session_id.clone(), reply: final_text, files, meter: state.meter, cancelled: false, stopped_reason: None });
        }
        no_tool_retries = 0;

        if !reply.reasoning.is_empty() {
            let entry = (active_cfg.protocol.clone(), active_cfg.model.clone(), reply.reasoning.clone());
            for call in &reply.tool_calls {
                state.reasoning.insert(call.id.clone(), entry.clone());
                state.last_good_reasoning.insert(call.id.clone(), entry.clone());
            }
        } else {
            for call in &reply.tool_calls {
                state.reasoning.remove(&call.id);
                state.last_good_reasoning.remove(&call.id);
            }
        }
        let mut in_flight = json!({"role": "assistant", "content": reply.text, "tool_calls": reply.tool_calls});
        memory::redact_history_with_needles(std::slice::from_mut(&mut in_flight), &secret_needles);
        state.history.push(in_flight.clone());
        state.last_good.push(in_flight.clone());
        if let Some(ep) = &mut state.epuc {
            ep.provenance.sync_history(&state.history);
            state.last_good_provenance = Some(ep.provenance.clone());
        }
        let (saved_bytes, before_len) = (serde_json::to_vec_pretty(&state.history)?, state.history.len());
        let saved_hash = memory::fnv1a_64(&saved_bytes);
        session::write_atomic(&paths.history, &saved_bytes, false)?;

        let call_ids: Vec<String> = reply.tool_calls.iter().map(|c| c.id.clone()).collect();
        write_turn_state(paths, &conv_id, &turn_id, "running", round_no, &call_ids, &[], &call_ids);
        on_event(&format!("running {} tool call(s) (round {round_no})", call_ids.len()));

        if chrome.is_none() { chrome = chrome_cdp::discover(Some(&paths.root), options.chrome_cdp.as_deref(), options.chrome_data_dir.as_deref()); }
        type ExecItem = (String, String, String, String, bool, i32);
        let exec_results: Vec<ExecItem> = std::thread::scope(|scope| {
            let (tx, rx) = mpsc::channel::<(usize, ExecItem)>();
            for (idx, call) in reply.tool_calls.iter().enumerate() {
                let (c, tx, exec_scope) = (chrome.clone(), tx.clone(), format!("{turn_id}-r{round_no}-i{idx}"));
                scope.spawn(move || {
                    let (canon, model_out, raw_out, bg, ec) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| execute_call(paths, c.as_ref(), &exec_scope, call, cancelled)))
                        .unwrap_or_else(|_| { let e = json!({"error": "tool thread panicked"}).to_string(); (e.clone(), e, String::new(), false, -1) });
                    let _ = tx.send((idx, (call.id.clone(), canon, model_out, raw_out, bg, ec)));
                });
            }
            drop(tx);
            let mut ordered: Vec<Option<ExecItem>> = vec![None; reply.tool_calls.len()];
            let (mut done_ids, mut pending_ids) = (Vec::new(), call_ids.clone());
            for (idx, item) in rx {
                done_ids.push(item.0.clone()); pending_ids.retain(|x| x != &item.0);
                write_turn_state(paths, &conv_id, &turn_id, "running", round_no, &call_ids, &done_ids, &pending_ids);
                ordered[idx] = Some(item);
            }
            ordered.into_iter().zip(&reply.tool_calls).map(|(opt, call)| opt.unwrap_or_else(|| {
                let e = json!({"error": "tool thread panicked"}).to_string(); (call.id.clone(), e.clone(), e, String::new(), false, -1)
            })).collect()
        });
        let any_bg_alive = exec_results.iter().any(|(_, _, _, _, bg, _)| *bg);
        let canonical_results: Vec<(String, String)> = exec_results.iter().map(|(id, canon, _, _, _, _)| (id.clone(), canon.clone())).collect();
        let mut model_results: Vec<(String, String)> = exec_results.iter().map(|(id, _, model_out, _, _, _)| (id.clone(), model_out.clone())).collect();
        let raw_outputs: Vec<&str> = exec_results.iter().map(|(_, _, _, raw_out, _, _)| raw_out.as_str()).collect();
        let exit_codes: Vec<i32> = exec_results.iter().map(|(_, _, _, _, _, ec)| *ec).collect();

        state.meter.tool_calls = state.meter.tool_calls.saturating_add(reply.tool_calls.len() as u64);
        if let Some(w) = &mut state.atif { w.record_agent(&reply, reason_txt.as_deref(), &secrets::redact_with_needles(&reply.text, &secret_needles), Some(&canonical_results), &secret_map, &state.meter); }

        let (edit_note, extra_after) = adopt_history_edit(
            paths, &mut state.history, saved_hash, saved_bytes.len(), before_len, in_flight, &canonical_results,
            &secret_needles, &mut state.edited_pending, &mut state.meter, &mut state.reasoning,
            state.epuc.as_mut().map(|e| &mut e.provenance),
        );
        if state.edited_pending {
            if let Some(ep) = &mut state.epuc { ep.mark_history_mutated(); }
            state.control.mark_history_mutated(paths);
        }
        let msg_start = state.history.len().saturating_sub(1);
        let (observed, obs_paths) = drain_observations(paths, Some((&turn_id, round_no)), &call_ids);
        paths.save_meter(&state.meter)?;
        let (remaining, turn_tools, turn_elapsed) = (max_rounds.saturating_sub(round_no), state.meter.tool_calls.saturating_sub(start_tools), format_elapsed(turn_start.elapsed()));
        let (budget_note, is_checkpoint) = budget_harness_note(round_no, max_rounds, options.checkpoint_rounds, &turn_elapsed);
        if is_checkpoint { on_event(&format!("checkpoint (round {round_no}/{max_rounds}, elapsed {turn_elapsed}, tools {turn_tools})")); }

        let (epuc_tag, epuc_adv, cdtc_tag, cdtc_adv) = if let Some(ep) = state.epuc.as_mut() {
            let round_calls: Vec<(&str, &str)> = reply.tool_calls.iter().zip(&canonical_results)
                .map(|(c, (_, out))| (c.arguments["command"].as_str().unwrap_or(""), out.as_str()))
                .collect();
            let ws_hash = state.control.step_snapshot(&paths.workspace);
            let rep = ep.observe_tool_round_batch(&state.history, ws_hash, round_no, &round_calls);
            let round_taint = ep.provenance.sync_history(&state.history);
            let (ctag, cadv) = state.control.after_tool_round(
                paths, &mut ep.provenance, &turn_id, msg_start, &state.history, &round_calls, any_bg_alive,
                tokens_before_round, state.meter.last_context_tokens, round_taint, rep.sr_bits, rep.ctw_stall,
                active_cfg.pricing.asymmetry_alpha(active_is_ant), remaining.max(1), state.edit_reverted_this_round,
            );
            (Some(rep.meter_tag), rep.advisory, ctag, cadv)
        } else { (None, None, None, None) };

        if let Some(pf) = &mut state.prefetch {
            let cmds: Vec<&str> = reply.tool_calls.iter().map(|c| c.arguments["command"].as_str().unwrap_or("")).collect();
            pf.observe_next_round(&cmds);
            if remaining > 0 {
                let failed_outs: Vec<(usize, &str)> = raw_outputs.iter().zip(&exit_codes).enumerate()
                    .filter_map(|(i, (&raw, &ec))| (ec != 0 && !raw.is_empty()).then_some((i, raw))).collect();
                if !failed_outs.is_empty() {
                    let h_est = state.control.state.horizon.expected_remaining(remaining);
                    let (fresh_map, fresh_redactor) = secrets::resolve_with_redactor(&paths.root);
                    let eff_redactor = if fresh_map == secret_map { fresh_redactor } else {
                        let mut merged = secret_map.clone();
                        for (k, v) in fresh_map { merged.insert(format!("__fresh_{k}"), v); }
                        secrets::redactor_for_map(&merged)
                    };
                    for (call_idx, block) in pf.prefetch_for_round(&turn_id, round_no, &failed_outs, tokens_before_round, h_est, &eff_redactor) {
                        if let Some((_, content)) = model_results.get_mut(call_idx) {
                            content.push('\n'); content.push_str(&block);
                        }
                    }
                }
            }
            state.control.state.prefetch_masks = pf.history_masks();
        }

        let mut meter_line = format!(
            "round={round_no}/{max_rounds} remaining={remaining} turn_tools={turn_tools} turn_elapsed={turn_elapsed} {}",
            state.meter.summary_line_with_window(ctx_window, state.history.len() + model_results.len() + extra_after.len() + observed.len()),
        );
        if let Some(t) = &epuc_tag { meter_line.push(' '); meter_line.push_str(t); }
        if let Some(t) = &cdtc_tag { meter_line.push(' '); meter_line.push_str(t); }
        let last_idx = model_results.len().saturating_sub(1);
        for (idx, (call_id, mut base)) in model_results.into_iter().enumerate() {
            if idx == last_idx {
                base.push_str("\n[meter] "); base.push_str(&meter_line);
                if let Some(n) = &budget_note { base.push('\n'); base.push_str(n); }
                if let Some(adv) = &epuc_adv { base.push('\n'); base.push_str(adv); }
                if let Some(cadv) = &cdtc_adv { base.push('\n'); base.push_str(cadv); }
            }
            let tool_good = json!({"role": "tool", "tool_call_id": call_id, "content": base});
            state.last_good.push(tool_good.clone());
            let body = if idx == 0 { match &edit_note { Some(n) => format!("{base}\n{n}"), None => base } } else { base };
            let tool_msg = json!({"role": "tool", "tool_call_id": call_id, "content": body});
            state.history.push(tool_msg);
        }
        state.history.extend(extra_after);
        if let Some(ep) = &mut state.epuc {
            let cur_taint = ep.provenance.sync_history(&state.history);
            let lg_taint = state.last_good_provenance.as_mut().map_or(cur_taint, |p| p.sync_history(&state.last_good));
            for obs in observed {
                ep.provenance.record_message(&obs, LatticeLabel { auth: Authority::ToolReceipt, taint: cur_taint });
                if let Some(lgp) = &mut state.last_good_provenance {
                    lgp.record_message(&obs, LatticeLabel { auth: Authority::ToolReceipt, taint: lg_taint });
                }
                state.last_good.push(obs.clone());
                state.history.push(obs);
            }
        } else {
            for obs in observed {
                state.last_good.push(obs.clone());
                state.history.push(obs);
            }
        }
        paths.save_history(&state.history)?;
        if state.control.enabled {
            if let Some(last_ev) = state.control.state.rounds.back_mut() { last_ev.msg_end = state.history.len(); }
            state.control.persist(paths);
        }
        for p in obs_paths { let _ = fs::remove_file(p); }
        bash::prune_old_runs_in(&paths.runs);
    }

    if cancelled.load(Ordering::Relaxed) { return Ok(finish_cancelled(paths, &conv_id, &turn_id, max_rounds, state.meter)); }
    write_turn_state(paths, &conv_id, &turn_id, "finalizing", max_rounds, &[], &[], &[]);
    on_event(&format!("wrapping up (round {max_rounds}/{max_rounds})"));

    let msg = match call_with_recovery(model, paths, &conv_id, &sys, &mut ctx_window, options.route_policy.mode, &secret_map, &secret_needles, &mut state, Some(WRAP_UP_NOTE), cancelled, &mut on_event) {
        Ok(reply) => {
            let active_cfg = state.model(model).config().clone();
            state.meter.record_model_call_for_protocol(reply.usage.input_tokens, reply.usage.cache_creation_tokens, reply.usage.cached_tokens, reply.usage.output_tokens, reply.usage.duration_ms, Some(&active_cfg.pricing), active_cfg.protocol == Protocol::Anthropic);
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
                state.reasoning = state.last_good_reasoning.clone();
                if let (Some(ep), Some(lgp)) = (&mut state.epuc, &state.last_good_provenance) {
                    ep.provenance = lgp.clone();
                    ep.mark_history_mutated();
                    let _ = ep.provenance.save_out_of_band(paths);
                }
                state.history = state.last_good.clone();
                state.control.mark_history_mutated(paths);
            }
            WRAP_UP_FALLBACK.to_owned()
        }
    };

    state.history.push(json!({"role": "assistant", "content": msg}));
    if let Some(ep) = &mut state.epuc {
        ep.provenance.sync_history(&state.history);
        if let Err(e) = ep.provenance.save_out_of_band(paths) { eprintln!("provenance save failed: {e:#}"); }
    }
    paths.save_history(&state.history)?;
    state.control.persist(paths);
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
    base_model: &ModelClient, paths: &SessionPaths, base_conv_id: &str, sys: &str, ctx_window: &mut u64,
    route_mode: crate::control::RouteMode, secret_map: &BTreeMap<String, String>, secret_needles: &[String],
    state: &mut TurnState, transient_note: Option<&str>, cancelled: &AtomicBool, on_event: &mut impl FnMut(&str),
) -> Result<ModelReply> {
    let (mut overflow_trims, mut reverted, mut stripped_imgs, mut failovers) = (0u8, false, 0u8, 0u8);
    let mut tried: std::collections::HashSet<String> = state.active_spec.iter().cloned().collect();
    type MtrSnapshot = (Vec<Value>, ReasoningMap, ReasoningMap, Meter, Option<ProvenanceLedger>, bool);
    let mut mtr_rollback: Option<MtrSnapshot> = None;
    let restore_mtr = |state: &mut TurnState, rb: &mut Option<MtrSnapshot>| {
        if let Some((orig_h, orig_r, orig_lgr, orig_m, orig_p, orig_ed)) = rb.take() {
            state.history = orig_h;
            state.reasoning = orig_r;
            state.last_good_reasoning = orig_lgr;
            state.meter = orig_m;
            state.edited_pending = orig_ed;
            if let (Some(ep), Some(p)) = (&mut state.epuc, orig_p) { ep.provenance = p; }
        }
    };
    for _attempt in 0..10 {
        if cancelled.load(Ordering::Relaxed) { restore_mtr(state, &mut mtr_rollback); bail!("turn cancelled"); }
        let (proto, model_name) = { let c = state.model(base_model).config(); (c.protocol.clone(), c.model.clone()) };
        let mut outbound = attach_in_turn_reasoning(&state.history, &state.reasoning, proto, &model_name);
        let active_ng = state.control.enabled.then(|| state.control.state.active_nogood_transient_note()).flatten();
        match (active_ng.as_deref(), transient_note) {
            (Some(ng), Some(note)) => {
                outbound.get_or_insert_with(|| state.history.clone()).push(json!({"role": "user", "content": format!("{ng}\n\n{note}")}));
            }
            (Some(ng), None) => {
                outbound.get_or_insert_with(|| state.history.clone()).push(json!({"role": "user", "content": ng}));
            }
            (None, Some(note)) => {
                outbound.get_or_insert_with(|| state.history.clone()).push(json!({"role": "user", "content": note}));
            }
            (None, None) => {}
        }
        let cid = state.outbound_conv_id.clone();
        let res = {
            let client = state.failover_client.as_ref().unwrap_or(base_model);
            client.complete_with_cache(&cid, sys, outbound.as_deref().unwrap_or(&state.history), Some(&paths.workspace), Some(&mut state.image_cache))
        };
        match res {
            Ok(r) => {
                if route_mode == crate::control::RouteMode::Auto {
                    if let Some(spec) = state.active_spec.as_deref() { crate::control::record_provider_success(&paths.root, spec, state.admission_gen); }
                }
                if mtr_rollback.take().is_some() {
                    if let Some(ep) = &mut state.epuc {
                        ep.mark_history_mutated();
                        ep.provenance.sync_history(&state.history);
                        let _ = ep.provenance.save_out_of_band(paths);
                    }
                    state.control.mark_history_mutated(paths);
                    paths.save_history(&state.history)?;
                    paths.save_meter(&state.meter)?;
                }
                state.edited_pending = false;
                state.last_good = state.history.clone();
                state.last_good_reasoning = state.reasoning.clone();
                state.last_good_provenance = state.epuc.as_ref().map(|e| e.provenance.clone());
                return Ok(r);
            }
            Err(err) => {
                if let Some(api_err) = err.downcast_ref::<ModelApiError>() {
                    if route_mode == crate::control::RouteMode::Auto && api_err.is_failover_eligible() {
                        if let Some(cur_spec) = state.active_spec.clone() {
                            let reason = crate::control::record_provider_failure_fenced(&paths.root, &cur_spec, api_err, state.admission_gen).map_or("error".into(), |(r, _)| r);
                            if failovers < 6 {
                                let health = crate::control::load_provider_health(&paths.root);
                                let now = session::now_ms();
                                while let Some((next_tier, next_spec)) = state.failover_specs.pop_front() {
                                    if !tried.insert(next_spec.clone()) { continue; }
                                    if crate::control::spec_cooldown_until(&health, &next_spec, now).is_some() { continue; }
                                    if let Ok(cfg) = model::ProviderConfig::resolve_saved_profile_strict(&next_spec, &state.providers_dir, session::env_str) {
                                        if let Ok(next_client) = ModelClient::new(cfg.clone()) {
                                            let Some(gen) = crate::control::try_admit_provider(&paths.root, &next_spec, 30_000) else { continue; };
                                            failovers += 1;
                                            state.reasoning.clear();
                                            state.outbound_conv_id = format!("{base_conv_id}-fo-{}", next_spec.replace([':', '@'], "-"));
                                            *ctx_window = cfg.context_window.unwrap_or_else(|| memory::context_window_for_model(&cfg.model));
                                            if let Some(ep) = &mut state.epuc { ep.switch_pricing(&cfg.pricing, cfg.protocol == Protocol::Anthropic); }
                                            if let Some(pf) = &mut state.prefetch {
                                                let (ar, ow, bo) = cfg.pricing.normalized_rates(cfg.protocol == Protocol::Anthropic);
                                                pf.set_rates(ar, ow, bo);
                                            }
                                            state.control.active_tier = Some(next_tier);
                                            state.control.state.router.active = next_tier;
                                            state.control.profile_key = Some(format!("{:?}|{}|{}", cfg.protocol, cfg.url, cfg.model));
                                            state.control.persist(paths);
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
                    if !state.reasoning.is_empty() && api_err.is_reasoning_error() { state.reasoning.clear(); continue; }
                    if stripped_imgs < 2 && api_err.is_image_error() {
                        let removed = if stripped_imgs == 0 { model::strip_latest_images_from_history(&mut state.history) } else { model::strip_images_from_history(&mut state.history) };
                        if removed > 0 {
                            stripped_imgs += 1;
                            if mtr_rollback.is_none() {
                                if let Some(ep) = &mut state.epuc { ep.mark_history_mutated(); }
                                state.control.mark_history_mutated(paths);
                                paths.save_history(&state.history)?;
                            }
                            continue;
                        }
                    }
                    if state.edited_pending && !reverted && api_err.is_transcript_rejection() {
                        restore_mtr(state, &mut mtr_rollback);
                        reverted = true; state.edited_pending = false; state.edit_reverted_this_round = true;
                        state.reasoning = state.last_good_reasoning.clone();
                        if let (Some(ep), Some(lgp)) = (&mut state.epuc, &state.last_good_provenance) {
                            ep.provenance = lgp.clone();
                            ep.mark_history_mutated();
                            let _ = ep.provenance.save_out_of_band(paths);
                        }
                        state.history = state.last_good.clone();
                        state.control.mark_history_mutated(paths);
                        let snippet = secrets::redact_with_needles(&api_err.body[..session::floor_char_boundary(&api_err.body, 600)], secret_needles);
                        state.history.push(json!({"role": "user", "content": format!("[harness] the API rejected your edited history.json (HTTP {}); restored last accepted history. Error: {snippet}", api_err.status)}));
                        paths.save_history(&state.history)?; continue;
                    }
                    let est_tok = memory::estimate_history_tokens(&state.history);
                    let high_ctx_400 = api_err.is_transcript_rejection() && (state.meter.last_context_tokens.max(est_tok) >= 128_000.min(*ctx_window / 2));
                    if overflow_trims < 2 && (api_err.is_context_overflow() || high_ctx_400) {
                        if mtr_rollback.is_none() {
                            mtr_rollback = Some((state.history.clone(), state.reasoning.clone(), state.last_good_reasoning.clone(), state.meter.clone(), state.epuc.as_ref().map(|e| e.provenance.clone()), state.edited_pending));
                        }
                        if memory::archive_and_trim_history_mtr(paths, &mut state.history, &mut state.meter, secret_map, overflow_trims > 0, Some(est_tok)).unwrap_or(false) {
                            overflow_trims += 1; state.reasoning.clear();
                            // Stage MTR candidate in RAM only; keep edited_pending intact & commit only when the provider accepts it.
                            continue;
                        }
                    }
                    if stripped_imgs < 2 && api_err.is_transcript_rejection() {
                        let removed = if stripped_imgs == 0 { model::strip_latest_images_from_history(&mut state.history) } else { model::strip_images_from_history(&mut state.history) };
                        if removed > 0 {
                            stripped_imgs += 1;
                            if mtr_rollback.is_none() {
                                if let Some(ep) = &mut state.epuc { ep.mark_history_mutated(); }
                                state.control.mark_history_mutated(paths);
                                paths.save_history(&state.history)?;
                            }
                            continue;
                        }
                    }
                }
                restore_mtr(state, &mut mtr_rollback);
                return Err(err);
            }
        }
    }
    restore_mtr(state, &mut mtr_rollback);
    bail!("model call failed after recovery attempts")
}

fn execute_call(paths: &SessionPaths, chrome: Option<&chrome_cdp::ChromeEndpoints>, turn_id: &str, call: &ToolCall, cancelled: &Arc<AtomicBool>) -> (String, String, String, bool, i32) {
    if call.name != "bash" {
        let e = json!({"error": format!("unknown tool '{}'; only 'bash' is available", call.name)}).to_string();
        return (e.clone(), e, String::new(), false, -1);
    }
    let Some(command) = call.arguments["command"].as_str() else {
        let e = json!({"error": "missing required string argument 'command'"}).to_string();
        return (e.clone(), e, String::new(), false, -1);
    };
    match bash::run_call_in_turn(paths, chrome, Some(turn_id), &call.id, command, call.arguments["timeout_s"].as_u64().unwrap_or(120), cancelled) {
        Ok(res) => {
            let (bg, ec) = (res.bg_process_alive, res.exit_code);
            let (canon, model_text) = res.format_for_model();
            (canon, model_text, res.output, bg, ec)
        }
        Err(err) => { let e = json!({"error": format!("{err:#}")}).to_string(); (e.clone(), e, String::new(), false, -1) }
    }
}
