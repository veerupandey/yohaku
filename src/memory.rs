use crate::{agent::{self, AgentOptions}, daemon::Shared, model::{ModelClient, ProviderConfig}, secrets, session::{ceil_char_boundary, env_parse, env_str, floor_char_boundary, list_sessions, now_ms, sanitize_session_id, write_atomic, write_json, Meter, SessionPaths}};
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::{BTreeMap, HashSet}, fs, path::{Path, PathBuf}, sync::{atomic::AtomicBool, Arc, Mutex, OnceLock}, thread, time::{Duration, UNIX_EPOCH}};

pub const MEMORY_MAX_BYTES: usize = 4096;
pub const CONSOLIDATOR_SESSION: &str = "_memory_consolidator";

pub fn fnv1a_64(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3))
}

pub fn context_window_for_model(model: &str) -> u64 { context_window_for_model_with_override(model, env_str("YOHAKU_CONTEXT_WINDOW").as_deref()) }
pub fn context_window_for_model_with_override(_model: &str, env_override: Option<&str>) -> u64 { env_override.and_then(|s| s.parse::<u64>().ok()).filter(|&n| n >= 4_000).unwrap_or(200_000) }

pub fn list_memory_files(state_dir: &Path, max_entries: usize) -> (Vec<String>, usize) {
    fn walk(base: &Path, dir: &Path, depth: usize, out: &mut Vec<String>) {
        let Ok(rd) = fs::read_dir(dir) else { return };
        for e in rd.filter_map(Result::ok) {
            if e.file_name().to_string_lossy().starts_with('.') { continue; }
            let p = e.path();
            if p.is_file() {
                if let Ok(rel) = p.strip_prefix(base) { out.push(rel.to_string_lossy().replace('\\', "/")); }
            } else if p.is_dir() && depth < 2 { walk(base, &p, depth + 1, out); }
        }
    }
    let root = state_dir.join("memory");
    let mut all = Vec::new();
    if root.is_dir() { walk(&root, &root, 0, &mut all); }
    all.sort();
    let omitted = all.len().saturating_sub(max_entries);
    all.truncate(max_entries);
    (all, omitted)
}

pub fn load_bounded_memory(path: &Path, max_bytes: usize, secret_map: &BTreeMap<String, String>) -> String {
    let Ok(raw) = fs::read_to_string(path) else { return String::new() };
    let scrubbed = secrets::redact(&raw, secret_map);
    let t = scrubbed.trim();
    if t.is_empty() || t.len() <= max_bytes { return t.to_owned(); }
    let cut = floor_char_boundary(t, max_bytes);
    let cut = t[..cut].rfind('\n').filter(|&p| p >= cut / 2).unwrap_or(cut);
    format!("{}\n\n[truncated: {}B over {max_bytes}B budget; move details into $YOHAKU_MEMORY_DIR]", t[..cut].trim_end(), t.len() - cut)
}

pub fn redact_history_value(messages: &mut [Value], secret_map: &BTreeMap<String, String>) {
    if !secret_map.is_empty() { redact_history_with_needles(messages, &secrets::needles(secret_map)); }
}

pub fn redact_history_with_needles(messages: &mut [Value], needles: &[String]) {
    if needles.is_empty() { return; }
    fn walk(v: &mut Value, needles: &[String]) {
        match v {
            Value::String(t) if !t.starts_with("data:image/") => if let std::borrow::Cow::Owned(r) = secrets::redact_cow(t, needles) { *t = r; },
            Value::Array(a) => a.iter_mut().for_each(|x| walk(x, needles)),
            Value::Object(m) => for (k, x) in m.iter_mut() { if k != "images" { walk(x, needles); } },
            _ => {}
        }
    }
    messages.iter_mut().for_each(|m| walk(m, needles));
}

/// Emergency overflow recovery: archives redacted raw history on disk and trims older turns
/// (or oversized single messages) without breaking tool-call pairs.
pub fn archive_and_trim_history(paths: &SessionPaths, history: &mut Vec<Value>, meter: &mut Meter, secret_map: &BTreeMap<String, String>) -> Result<bool> {
    redact_history_value(history, secret_map);
    let split = find_split(history, 80_000).or_else(|| find_split(history, 0));
    if split.is_none() && !history.iter().any(|m| m["content"].as_str().is_some_and(|s| s.len() > 32_000)) { return Ok(false); }

    let archive = paths.session_dir.join(format!("history.archive.{}.json", now_ms()));
    write_json(&archive, history, false)?;
    if let Some(idx) = split {
        let tail = history.split_off(idx);
        *history = std::iter::once(json!({"role": "user", "content": format!("[harness] context limit reached: archived {idx} earlier messages to {} (inspect via bash if needed).", archive.display())}))
            .chain(tail).collect();
    } else {
        for msg in history.iter_mut() {
            if let Some(s) = msg["content"].as_str().filter(|s| s.len() > 32_000).map(str::to_owned) {
                msg["content"] = json!(format!("{}\n...[truncated {}B; archive: {}]...\n{}", &s[..floor_char_boundary(&s, 16_000)], s.len() - 32_000, archive.display(), &s[ceil_char_boundary(&s, s.len() - 16_000)..]));
            }
        }
    }
    meter.compactions = meter.compactions.saturating_add(1);
    Ok(true)
}

fn find_split(history: &[Value], keep_chars: usize) -> Option<usize> {
    if history.len() < 4 { return None; }
    let (mut kept, mut idx) = (0usize, history.len());
    while idx > 0 {
        idx -= 1;
        let len = history[idx]["content"].as_str().map_or(0, str::len)
            + history[idx]["tool_calls"].as_array().into_iter().flatten().map(|c| c["arguments"].to_string().len() + 32).sum::<usize>()
            + history[idx]["images"].as_array().map_or(0, Vec::len) * 4_000;
        kept += len.max(32);
        if kept >= keep_chars && idx >= 2 && history[idx]["role"].as_str() != Some("tool") { return Some(idx); }
    }
    let mut fb = history.len().saturating_sub(2);
    while fb > 0 && history[fb]["role"].as_str() == Some("tool") { fb -= 1; }
    (fb >= 2).then_some(fb)
}

// ---- Idle & manual autonomous consolidation ----

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ConsolidateState { #[serde(default)] cursors: BTreeMap<String, u64>, #[serde(default)] backoff: BTreeMap<String, (u32, u64)> }

fn load_state(state_dir: &Path) -> ConsolidateState {
    let Some(val) = fs::read_to_string(state_dir.join("memory-state.json")).ok().and_then(|s| serde_json::from_str::<Value>(&s).ok()) else { return ConsolidateState::default(); };
    if val.get("cursors").is_some() { serde_json::from_value(val).unwrap_or_default() }
    else { ConsolidateState { cursors: serde_json::from_value(val).unwrap_or_default(), backoff: BTreeMap::new() } }
}

fn state_lock() -> &'static Mutex<()> { static L: OnceLock<Mutex<()>> = OnceLock::new(); L.get_or_init(|| Mutex::new(())) }

fn update_state(state_dir: &Path, f: impl FnOnce(&mut ConsolidateState) -> bool) -> Result<()> {
    let _g = state_lock().lock().unwrap();
    let mut st = load_state(state_dir);
    if f(&mut st) { write_json(&state_dir.join("memory-state.json"), &st, false)?; }
    Ok(())
}

pub fn clear_session_cursor(state_dir: &Path, session_id: &str) {
    let _ = update_state(state_dir, |st| st.cursors.remove(session_id).is_some() | st.backoff.remove(session_id).is_some());
}

pub fn find_eligible_sessions(state_dir: &Path, active: &[String], idle_s: u64, min_turns: u64, current_ms: u64) -> Vec<String> {
    let busy: HashSet<&str> = active.iter().map(String::as_str).collect();
    let state = load_state(state_dir);
    list_sessions(state_dir).unwrap_or_default().into_iter().filter(|sid| {
        if busy.contains(sid.as_str()) { return false; }
        if idle_s > 0 && state.backoff.get(sid).is_some_and(|&(_, next_ms)| current_ms < next_ms) { return false; }
        let p = SessionPaths::from_root(state_dir, sid);
        if idle_s > 0 {
            let mtime = fs::metadata(&p.history).and_then(|m| m.modified()).ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(current_ms, |d| d.as_millis() as u64);
            if current_ms.saturating_sub(mtime) < idle_s * 1000 { return false; }
        }
        let turns = p.load_meter().turns;
        turns > 0 && turns >= state.cursors.get(sid).copied().unwrap_or(0).saturating_add(min_turns)
    }).collect()
}

pub fn consolidate(state_dir: &Path, base_provider: &ProviderConfig, base_options: &AgentOptions, requested: Option<&str>, active: &[String], trigger: &str, shared: Option<&Shared>) -> Result<String> {
    let cap = env_parse("YOHAKU_CONSOLIDATE_MAX_ROUNDS", 50usize).clamp(1, 1000);
    consolidate_with_max_rounds(state_dir, base_provider, base_options, requested, active, trigger, shared, cap)
}

#[allow(clippy::too_many_arguments)]
fn consolidate_with_max_rounds(state_dir: &Path, base_provider: &ProviderConfig, base_options: &AgentOptions, requested: Option<&str>, active: &[String], trigger: &str, shared: Option<&Shared>, max_rounds: usize) -> Result<String> {
    let targets = if let Some(raw) = requested.map(str::trim).filter(|s| !s.is_empty()) {
        let sid = sanitize_session_id(raw);
        ensure!(!active.iter().any(|a| a == &sid), "session '{sid}' is currently active");
        ensure!(SessionPaths::from_root(state_dir, &sid).history.is_file(), "session '{sid}' not found");
        vec![sid]
    } else if trigger == "idle" {
        find_eligible_sessions(state_dir, active, env_parse("YOHAKU_CONSOLIDATE_IDLE_S", 1200), env_parse("YOHAKU_CONSOLIDATE_MIN_TURNS", 2), now_ms())
    } else {
        find_eligible_sessions(state_dir, active, 0, 1, now_ms())
    };
    if targets.is_empty() { return Ok("Nothing new to consolidate.".into()); }

    // Capture pre-review turn counts & conversation IDs so concurrent resets/turns are never overwritten.
    let pre_turns: Vec<(String, u64, String)> = targets.iter().map(|s| {
        let p = SessionPaths::from_root(state_dir, s);
        (s.clone(), p.load_meter().turns.max(1), p.conversation_id())
    }).collect();
    let ctx_win = base_provider.context_window.unwrap_or_else(|| context_window_for_model(&base_provider.model));
    let mut provider = base_provider.clone();
    if let Some(m) = env_str("YOHAKU_MEMORY_MODEL") { provider.model = m; }
    let mut opts = base_options.clone();
    opts.max_rounds = max_rounds.clamp(1, 1000);
    opts.checkpoint_rounds = 0;

    let worker = SessionPaths::from_root(state_dir, CONSOLIDATOR_SESSION);
    worker.ensure_dirs()?;
    worker.reset()?;

    let mut staged_prunes: Vec<(String, PathBuf, u64, usize)> = Vec::new();
    let mut lines = Vec::with_capacity(targets.len());
    for sid in &targets {
        let p = SessionPaths::from_root(state_dir, sid);
        let m = p.load_meter();
        let raw = fs::read(&p.history).unwrap_or_default();
        if !raw.is_empty() && (m.last_context_tokens >= ctx_win * 60 / 100 || raw.len() > 250_000) {
            let staged = worker.workspace.join(format!("prune-{sid}.json"));
            write_atomic(&staged, &raw, false)?;
            lines.push(format!("- `{sid}`: history=`{}` memory=`{}` (ctx={}k/{}k, {}KB; optional prune copy: `{}`)", p.history.display(), p.memory.display(), m.last_context_tokens / 1000, ctx_win / 1000, raw.len() / 1024, staged.display()));
            staged_prunes.push((sid.clone(), staged, fnv1a_64(&raw), raw.len()));
        } else {
            lines.push(format!("- `{sid}`: history=`{}` memory=`{}`", p.history.display(), p.memory.display()));
        }
    }
    let prune_note = if staged_prunes.is_empty() { "" } else {
        " For high-context sessions with a `prune-<sid>.json` copy, after saving durable notes you may prune or condense stale completed tool outputs in that copy (keep recent turns and valid role/tool_calls pairing) to free context."
    };
    let prompt = format!(
        "[Background memory consolidation ({trigger})]\nReview:\n{}\n\n\
         Extract durable preferences, corrections, facts, or recurring workflows via bash. \
         Keep `$YOHAKU_GLOBAL_MEMORY` a concise index (<4 KB), put deeper notes in `$YOHAKU_MEMORY_DIR`, \
         anchor re-condensed facts to original archive/run paths (depth-1 witnesses to prevent multi-hop drift), \
         and create/patch playbooks in `$YOHAKU_SKILLS`.{prune_note} Never store secrets. Reply in 1–3 plain lines.",
        lines.join("\n")
    );

    let abort = |staged_prunes: &[(String, PathBuf, u64, usize)]| {
        for (_, staged, _, _) in staged_prunes { let _ = fs::remove_file(staged); }
        if trigger != "idle" { return; }
        let now = now_ms();
        let _ = update_state(state_dir, |st| {
            for (sid, _, _) in &pre_turns {
                let count = st.backoff.get(sid).map_or(0, |&(c, _)| c).saturating_add(1);
                st.backoff.insert(sid.clone(), (count, now.saturating_add(((120u64 << count.min(5)).min(3600)) * 1000)));
            }
            true
        });
    };

    let out = match agent::run_turn(&ModelClient::new(provider)?, &worker, &opts, &prompt, &[], &Arc::new(AtomicBool::new(false)), |_| {}) {
        Ok(o) if !o.cancelled && o.stopped_reason.is_none() => o,
        Ok(o) => { abort(&staged_prunes); anyhow::bail!("memory consolidation incomplete ({}): {}", o.stopped_reason.as_deref().unwrap_or("cancelled"), o.reply); }
        Err(err) => { abort(&staged_prunes); return Err(err); }
    };
    let secret_needles = secrets::needles(&secrets::resolve_all(state_dir));
    for (sid, staged, before_hash, before_bytes) in staged_prunes {
        let new_raw = fs::read(&staged).ok();
        let _ = fs::remove_file(&staged);
        let Some(new_raw) = new_raw.filter(|b| fnv1a_64(b) != before_hash) else { continue };
        let Ok(mut msgs) = serde_json::from_slice::<Vec<Value>>(&new_raw) else { continue };
        if msgs.is_empty() || !msgs.iter().all(|m| m.is_object() && m["role"].as_str().is_some()) { continue; }
        let valid_ids: HashSet<String> = msgs.iter().filter(|m| m["role"].as_str() == Some("assistant"))
            .flat_map(|m| m["tool_calls"].as_array().into_iter().flatten()).filter_map(|c| c["id"].as_str().map(str::to_owned)).collect();
        msgs.retain(|m| m["role"].as_str() != Some("tool") || m["tool_call_id"].as_str().is_some_and(|id| valid_ids.contains(id)));
        let mut msgs = agent::repair_orphaned_tool_calls(msgs);
        redact_history_with_needles(&mut msgs, &secret_needles);
        let Ok(pruned_bytes) = serde_json::to_vec_pretty(&msgs) else { continue };

        let lock_arc = shared.map(|s| s.session_lock(&sid));
        let _guard = lock_arc.as_ref().map(|m| m.lock().unwrap());
        let p = SessionPaths::from_root(state_dir, &sid);
        let Ok(_proc_lock) = crate::control::acquire_session_lock(&p, 0) else { continue };
        let Ok(cur_raw) = fs::read(&p.history) else { continue };
        if fnv1a_64(&cur_raw) != before_hash { continue; }
        let archive = p.session_dir.join(format!("history.archive.{}.json", now_ms()));
        let orig_msgs = serde_json::from_slice::<Vec<Value>>(&cur_raw).ok();
        if let Some(mut orig) = orig_msgs.clone() {
            redact_history_with_needles(&mut orig, &secret_needles);
            let _ = write_json(&archive, &orig, false).or_else(|_| write_atomic(&archive, &cur_raw, false));
        }
        write_atomic(&p.history, &pruned_bytes, false)?;
        if p.provenance_path().exists() {
            let mut prov = crate::epuc::ProvenanceLedger::load_or_new(&p);
            let orig_slice = orig_msgs.as_deref().unwrap_or(&[]);
            let prior_taint = prov.sync_history(orig_slice);
            let lcp = orig_slice.iter().zip(&msgs).take_while(|(a, b)| a == b).count();
            let _ = prov.project_edit(&msgs, &[], lcp, prior_taint);
            let _ = prov.save_out_of_band(&p);
        }
        crate::control::notify_external_history_rewrite(&p);
        let mut meter = p.load_meter();
        meter.context_edits = meter.context_edits.saturating_add(1);
        if meter.last_context_tokens > 0 && before_bytes > 0 {
            meter.last_context_tokens = ((meter.last_context_tokens as f64) * (pruned_bytes.len() as f64 / before_bytes as f64).min(1.0)).round() as u64;
        }
        p.save_meter(&meter)?;
    }

    update_state(state_dir, |st| {
        for (sid, turns, conv_id) in pre_turns {
            if SessionPaths::from_root(state_dir, &sid).conversation_id() != conv_id { continue; }
            st.cursors.insert(sid.clone(), turns); st.backoff.remove(&sid);
        }
        true
    })?;
    Ok(out.reply)
}

pub fn run_idle_ticker(state_dir: &Path, shared: &Shared) {
    let poll_ms = env_parse("YOHAKU_CONSOLIDATE_POLL_MS", 60_000u64).clamp(200, 300_000);
    loop {
        thread::sleep(Duration::from_millis(poll_ms));
        if matches!(env_str("YOHAKU_AUTO_CONSOLIDATE").as_deref().map(str::to_ascii_lowercase).as_deref(), Some("0" | "false" | "off" | "no")) { continue; }
        let Ok(_g) = shared.consolidate_lock.try_lock() else { continue };
        if let Err(e) = consolidate(state_dir, &shared.provider, &shared.options, None, &shared.active_sessions(), "idle", Some(shared)) {
            eprintln!("memory consolidation error: {e:#}");
        }
    }
}

pub fn format_memory_overview(state_dir: &Path, session_id: &str) -> String {
    let p = SessionPaths::from_root(state_dir, session_id);
    let secs = secrets::resolve_all(state_dir);
    let (global, sess) = (load_bounded_memory(&p.global_memory, 1500, &secs), load_bounded_memory(&p.memory, 1500, &secs));
    let (files, omitted) = list_memory_files(state_dir, 20);
    let file_block = if files.is_empty() { "_none yet_".into() } else {
        let mut s = files.iter().map(|f| format!("- `{f}`")).collect::<Vec<_>>().join("\n");
        if omitted > 0 { s.push_str(&format!("\n- _+{omitted} more_")); }
        s
    };
    format!(
        "**Global memory** (`memory.md`)\n{}\n\n**Session memory** (`{}`)\n{}\n\n**Memory files** (`memory/`)\n{file_block}",
        if global.is_empty() { "_empty_" } else { &global }, p.session_id, if sess.is_empty() { "_empty_" } else { &sess }
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::TempDir;

    #[test]
    fn infers_context_windows_and_respects_override() {
        assert_eq!(context_window_for_model_with_override("test-model", None), 200_000);
        assert_eq!(context_window_for_model_with_override("test-model", Some("64000")), 64_000);
        assert_eq!(context_window_for_model_with_override("test-model", Some("1048576")), 1_048_576);
        assert_eq!(context_window_for_model_with_override("test-model", Some("100")), 200_000);
        assert_eq!(context_window_for_model_with_override("test-model", Some("abc")), 200_000);
    }

    #[test]
    fn bounds_and_redacts_memory_and_lists_nested_files() {
        let dir = TempDir::new("yh-mem");
        let paths = SessionPaths::from_root(&dir, "s1");
        paths.ensure_dirs().unwrap();
        let secs = BTreeMap::from([("API".into(), "TopSecretToken#99".into())]);
        fs::write(&paths.global_memory, format!("Remember TopSecretToken#99\n{}", "line of notes\n".repeat(400))).unwrap();
        let loaded = load_bounded_memory(&paths.global_memory, 512, &secs);
        assert!(!loaded.contains("TopSecretToken#99") && loaded.contains("[REDACTED]") && loaded.contains("[truncated:"));

        fs::create_dir_all(paths.memory_dir.join("journal")).unwrap();
        fs::write(paths.memory_dir.join("projects.md"), "yohaku").unwrap();
        fs::write(paths.memory_dir.join("journal/2026-12.md"), "entry").unwrap();
        fs::write(paths.memory_dir.join(".hidden"), "ignore").unwrap();
        assert_eq!(list_memory_files(&dir, 10), (vec!["journal/2026-12.md".into(), "projects.md".into()], 0));
    }

    #[test]
    fn archive_and_trim_preserves_raw_history_and_tool_pairs() {
        let dir = TempDir::new("yh-trim");
        let paths = SessionPaths::from_root(&dir, "long");
        paths.ensure_dirs().unwrap();
        let mut history = vec![
            json!({"role": "user", "content": "x".repeat(45_000)}),
            json!({"role": "assistant", "content": "", "tool_calls": [{"id": "c1", "name": "bash", "arguments": {"command": "ls"}}]}),
            json!({"role": "tool", "tool_call_id": "c1", "content": "y".repeat(45_000)}),
            json!({"role": "assistant", "content": "done step 1"}),
            json!({"role": "user", "content": "now step 2"}),
            json!({"role": "assistant", "content": "working on step 2"}),
        ];
        let mut meter = Meter::default();
        assert!(archive_and_trim_history(&paths, &mut history, &mut meter, &BTreeMap::new()).unwrap());
        assert_eq!(meter.compactions, 1);
        assert!(history[0]["content"].as_str().unwrap().contains("history.archive.") && history[1]["role"].as_str() != Some("tool"));
        assert_eq!(fs::read_dir(&paths.session_dir).unwrap().filter_map(Result::ok).filter(|e| e.file_name().to_string_lossy().starts_with("history.archive.")).count(), 1);

        let mut short = vec![json!({"role": "user", "content": "z".repeat(60_000)})];
        assert!(archive_and_trim_history(&paths, &mut short, &mut meter, &BTreeMap::new()).unwrap());
        assert!(short[0]["content"].as_str().unwrap().len() < 35_000 && short[0]["content"].as_str().unwrap().contains("archive:"));
    }

    #[test]
    fn idle_eligibility_respects_active_turns_and_idle_time() {
        let dir = TempDir::new("yh-elig");
        for (name, turns) in [("idle-ready", 3), ("too-few", 1), ("active-now", 5)] {
            let p = SessionPaths::from_root(&dir, name);
            p.ensure_dirs().unwrap();
            p.save_history(&[json!({"role": "user", "content": "hi"})]).unwrap();
            p.save_meter(&Meter { turns, ..Meter::default() }).unwrap();
        }
        assert_eq!(find_eligible_sessions(&dir, &["active-now".into()], 1200, 2, now_ms() + 3_600_000), vec!["idle-ready"]);
    }

    #[test]
    fn interrupted_consolidation_preserves_cursors_discards_prunes_and_sets_backoff() {
        use crate::test_util::{mock_provider, spawn_mock_http};
        use std::sync::atomic::Ordering;

        let dir = TempDir::new("yh-cons-int");
        let target = SessionPaths::from_root(&dir, "heavy");
        target.ensure_dirs().unwrap();
        let big_hist = vec![json!({"role": "user", "content": "x".repeat(260_000)})];
        target.save_history(&big_hist).unwrap();
        let orig_raw = fs::read(&target.history).unwrap();
        target.save_meter(&Meter { turns: 4, ..Meter::default() }).unwrap();
        update_state(&dir, |st| { st.cursors.insert("heavy".into(), 2); true }).unwrap();

        let staged_path = SessionPaths::from_root(&dir, CONSOLIDATOR_SESSION).workspace.join("prune-heavy.json");
        let saw_edit = Arc::new(AtomicBool::new(false));
        let se = saw_edit.clone();
        let sp = staged_path.clone();
        let cmd = if cfg!(windows) {
            r#"Set-Content -Path prune-heavy.json -Value '[{"role":"user","content":"pruned"}]'"#
        } else {
            r#"printf '[{"role":"user","content":"pruned"}]' > prune-heavy.json"#
        }.to_owned();
        let url = spawn_mock_http(move |step, _| {
            if step == 0 {
                (200, json!({"choices": [{"message": {"role": "assistant", "content": null, "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "bash", "arguments": json!({"command": cmd}).to_string()}}]}}], "usage": {"prompt_tokens": 10, "completion_tokens": 5}}))
            } else {
                if fs::read_to_string(&sp).is_ok_and(|s| s.contains("\"pruned\"")) { se.store(true, Ordering::SeqCst); }
                (200, json!({"choices": [{"message": {"role": "assistant", "content": "Only staged partial prune; more work left."}}], "usage": {"prompt_tokens": 10, "completion_tokens": 5}}))
            }
        });
        let err = consolidate_with_max_rounds(&dir, &mock_provider(url, "mock"), &AgentOptions::default(), Some("heavy"), &[], "idle", None, 1).unwrap_err();
        assert!(saw_edit.load(Ordering::SeqCst), "test must prove staged prune file was actually edited before abort");
        assert!(format!("{err:#}").contains("max_rounds") && format!("{err:#}").contains("Only staged partial prune"));
        assert_eq!(fs::read(&target.history).unwrap(), orig_raw, "interrupted consolidation must not apply staged prune");
        assert!(!staged_path.exists(), "staged prune temp file must be cleaned up");
        let st = load_state(&dir);
        assert_eq!(st.cursors.get("heavy").copied(), Some(2), "existing cursor must stay unchanged on incomplete consolidation");
        assert!(st.backoff.contains_key("heavy"), "idle backoff must be recorded on incomplete consolidation");

        // Manual trigger incomplete consolidation must fail WITHOUT adding idle backoff.
        let dir2 = TempDir::new("yh-cons-man");
        let t2 = SessionPaths::from_root(&dir2, "man");
        t2.ensure_dirs().unwrap();
        t2.save_history(&[json!({"role": "user", "content": "hi"})]).unwrap();
        t2.save_meter(&Meter { turns: 2, ..Meter::default() }).unwrap();
        let url_trunc = spawn_mock_http(|_, _| {
            (200, json!({"choices": [{"message": {"role": "assistant", "content": "cut"}, "finish_reason": "length"}], "usage": {"prompt_tokens": 10, "completion_tokens": 5}}))
        });
        let err2 = consolidate_with_max_rounds(&dir2, &mock_provider(url_trunc, "mock"), &AgentOptions::default(), Some("man"), &[], "manual", None, 10).unwrap_err();
        assert!(format!("{err2:#}").contains("truncated"));
        let st2 = load_state(&dir2);
        assert!(!st2.cursors.contains_key("man") && !st2.backoff.contains_key("man"));
    }
}
