use super::{ModelApiError, ModelReply, ProviderConfig, Usage};
use crate::session::{floor_char_boundary, read_json, write_json, SessionPaths};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeMap, fs, io::{BufRead, BufReader, Read}, path::{Path, PathBuf}, process::{Command, Stdio}, sync::atomic::{AtomicBool, Ordering}, thread, time::{Duration, Instant}};

const EFFORT_SUFFIXES: &[&str] = &["-xhigh", "-high", "-medium", "-low", "-max", "-minimal", "-none"];
const STRIP_ENV: &[&str] = &["OPENAI_API_KEY", "ANTHROPIC_API_KEY", "GEMINI_API_KEY", "GOOGLE_API_KEY", "TELEGRAM_BOT_TOKEN", "YOHAKU_MODEL_KEY", "YOHAKU_ATIF_PATH"];

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct AgyState { conversation_id: String, synced_history_len: usize, input_tokens: u64, cached_tokens: u64, output_tokens: u64 }

pub fn agy_state_path(session_dir: &Path) -> PathBuf { session_dir.join("agy-state.json") }

pub(crate) fn agy_model_and_effort<'a>(model: &'a str, effort: Option<&'a str>) -> (&'a str, Option<&'a str>) {
    let Some(e) = effort.filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("default")) else { return (model, None); };
    let base = EFFORT_SUFFIXES.iter().find_map(|s| model.strip_suffix(s)).unwrap_or(model);
    (base, Some(if e.eq_ignore_ascii_case("minimal") { "low" } else { e }))
}

pub(crate) fn build_agy_prompt(paths: &SessionPaths, history: &[Value], resuming: bool, synced_len: usize) -> String {
    let last = history.len().saturating_sub(1);
    let cur = history.last().and_then(|m| m["content"].as_str()).unwrap_or("").trim();
    let slice = if !resuming { &history[..last] } else if synced_len < last { &history[synced_len..last] } else { &[] };
    let (mut chunks, mut total) = (Vec::new(), 0usize);
    for m in slice.iter().rev() {
        let (role, txt) = (m["role"].as_str().unwrap_or(""), m["content"].as_str().unwrap_or("").trim());
        if !matches!(role, "user" | "assistant") || txt.is_empty() { continue; }
        let cap = floor_char_boundary(txt, 1500);
        let line = format!("[{role}]: {}{}", &txt[..cap], if cap < txt.len() { "…" } else { "" });
        if total + line.len() > 12_000 && !chunks.is_empty() { break; }
        total += line.len() + 1;
        chunks.push(line);
    }
    chunks.reverse();
    let mut out = if resuming { String::new() } else {
        let (_, red) = crate::secrets::resolve_with_redactor(&paths.root);
        let (gm, sm) = (
            crate::memory::load_bounded_memory_with_redactor(&paths.global_memory, crate::memory::MEMORY_MAX_BYTES, &red),
            crate::memory::load_bounded_memory_with_redactor(&paths.memory, crate::memory::MEMORY_MAX_BYTES, &red),
        );
        let skills = crate::session::list_skills(&paths.root);
        let skill_s = if skills.is_empty() { String::new() } else { format!(" | skills: {}", skills.join(", ")) };
        let mut hdr = format!(
            "[Yohaku session '{}' | workspace: {} | outbox: {} | inbox: {} | history: {}]\n\
             [State env: $YOHAKU_STATE_DIR, $YOHAKU_GLOBAL_MEMORY, $YOHAKU_MEMORY, $YOHAKU_MEMORY_DIR, $YOHAKU_SKILLS{skill_s}. Host CLI: `yohaku notify|react|emit|schedule|browser|handoff browser|handoff ask|chat -s <worker>` (`--help`).]\n",
            paths.session_id, paths.workspace.display(), paths.outbox.display(), paths.inbox.display(), paths.history.display(),
        );
        if !gm.trim().is_empty() { hdr.push_str(&format!("[Global memory]\n{}\n", gm.trim())); }
        if !sm.trim().is_empty() { hdr.push_str(&format!("[Session memory]\n{}\n", sm.trim())); }
        hdr
    };
    if !chunks.is_empty() {
        let (h, f) = if resuming { ("[Turns on another model since last agy reply:]\n", "\n[End delta]\n\n") } else { ("[Prior conversation context:]\n", "\n[End prior context]\n\n") };
        out.push_str(h); out.push_str(&chunks.join("\n")); out.push_str(f);
    }
    out.push_str(cur);
    out
}

fn image_notes(paths: &SessionPaths, history: &[Value]) -> String {
    use base64::Engine;
    let Some(m) = history.last().filter(|m| !m["content"].as_str().unwrap_or("").contains("[Incoming attachment saved at:")) else { return String::new() };
    let mut notes = String::new();
    for (i, u) in m["images"].as_array().into_iter().flatten().filter_map(Value::as_str).enumerate() {
        if let Some((raw_ext, b64)) = u.strip_prefix("data:image/").and_then(|r| r.split_once(";base64,")) {
            let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64) else { continue };
            let ext: String = match raw_ext { "jpeg" => "jpg".into(), s => s.chars().filter(char::is_ascii_alphanumeric).take(8).collect() };
            let ext = if ext.is_empty() { "img" } else { &ext };
            let _ = fs::create_dir_all(&paths.inbox);
            let p = paths.inbox.join(format!("agy-{}-{i}.{ext}", crate::session::now_ms()));
            if fs::write(&p, bytes).is_ok() { notes.push_str(&format!("\n[Attached image: {}]", p.display())); }
        } else {
            notes.push_str(&format!("\n[Attached image: {u}]"));
        }
    }
    notes
}

fn kill_child_pid(pid: u32) {
    #[cfg(unix)]
    unsafe { let pg = -(pid as libc::pid_t); libc::kill(pg, libc::SIGTERM); thread::sleep(Duration::from_millis(250)); libc::kill(pg, libc::SIGKILL); }
    #[cfg(windows)]
    { let _ = Command::new("taskkill").args(["/PID", &pid.to_string(), "/T", "/F"]).stdout(Stdio::null()).stderr(Stdio::null()).status(); }
}

fn classify_agy_error(msg: &str) -> anyhow::Error {
    let l = msg.to_ascii_lowercase();
    let has = |ks: &[&str]| ks.iter().any(|k| l.contains(k));
    let status = if has(&["authentication required", "not logged in", "unauthorized", "unauthenticated"]) { Some(401) }
        else if has(&["quota", "credit", "billing", "plan limit"]) { Some(402) }
        else if has(&["rate limit", "rate_limit", "too many requests", "resource_exhausted", "429"]) { Some(429) }
        else if has(&["503", "502", "504", "unavailable"]) { Some(503) } else { None };
    status.map_or_else(|| anyhow::anyhow!("agy error: {msg}"), |s| ModelApiError { status: s, body: msg.to_owned(), retry_after_s: None }.into())
}

#[derive(Default)]
struct AgyStep { text: String, done: bool, context_tokens: Option<u64> }

struct AgyInvocation {
    conv_id: String,
    text: String,
    usage: Option<(u64, u64, u64, bool)>,
    context_tokens: Option<u64>,
}

fn parse_step_context(u: &Value) -> Option<u64> {
    let sum = u["input_tokens"].as_u64().unwrap_or(0).saturating_add(u["cache_read_tokens"].as_u64().unwrap_or(0));
    (sum > 0).then_some(sum)
}

fn parse_result_usage(u: &Value) -> Option<(u64, u64, u64, bool)> {
    let obj = u.as_object()?;
    let (in_opt, cache_opt, out_opt) = (
        obj.get("input_tokens").and_then(Value::as_u64),
        obj.get("cache_read_tokens").and_then(Value::as_u64),
        obj.get("output_tokens").and_then(Value::as_u64),
    );
    if in_opt.is_none() && cache_opt.is_none() && out_opt.is_none() { return None; }
    Some((in_opt.unwrap_or(0), cache_opt.unwrap_or(0), out_opt.unwrap_or(0), cache_opt.is_some()))
}

fn is_trivial_ack(s: &str) -> bool {
    let norm = s.trim().trim_end_matches(['.', '!', '…']).trim().to_ascii_lowercase();
    matches!(norm.as_str(), "done" | "saved" | "ok" | "okay" | "updated" | "all set" | "finished" | "complete" | "completed")
}

fn select_final_text(steps: &BTreeMap<u64, AgyStep>, fallback_streamed: &str, response: &str) -> String {
    let segs: Vec<&str> = steps.values().map(|s| s.text.as_str()).filter(|s| !s.trim().is_empty()).collect();
    let take_last = |last: &str| crate::telegram::is_silent_reply(last) || !is_trivial_ack(last);
    if segs.len() >= 2 {
        let last = segs.last().copied().unwrap().trim();
        let blank = response.trim().is_empty();
        if take_last(last) && (blank || segs.iter().flat_map(|s| s.chars()).filter(|c| !c.is_whitespace()).eq(response.chars().filter(|c| !c.is_whitespace()))) {
            return last.to_owned();
        }
        if blank { return segs.join("\n").trim_end().to_owned(); }
    } else if response.trim().is_empty() {
        return segs.first().copied().unwrap_or(fallback_streamed).trim_end().to_owned();
    }
    response.trim_end().to_owned()
}

fn invoke_agy(cfg: &ProviderConfig, paths: &SessionPaths, prompt: &str, conv_id: Option<&str>, effort: Option<&str>, cancelled: &AtomicBool, on_event: &mut impl FnMut(&str)) -> Result<AgyInvocation> {
    let (model_arg, eff_arg) = agy_model_and_effort(&cfg.model, effort);
    let mut cmd = Command::new(&cfg.url);
    cmd.args(["-p", prompt, "--output-format", "stream-json", "--model", model_arg]);
    if let Some(e) = eff_arg { cmd.args(["--effort", e]); }
    if let Some(cid) = conv_id { cmd.args(["--conversation", cid]); }
    if cfg.agy_skip_permissions { cmd.arg("--dangerously-skip-permissions"); } else { cmd.args(["--mode", "auto"]); }
    cmd.current_dir(&paths.workspace)
        .env("YOHAKU_WORKSPACE", &paths.workspace).env("YOHAKU_OUTBOX", &paths.outbox).env("YOHAKU_INBOX", &paths.inbox).env("YOHAKU_SESSION", &paths.session_id)
        .env("YOHAKU_STATE_DIR", &paths.root).env("YOHAKU_HISTORY", &paths.history)
        .env("YOHAKU_MEMORY", &paths.memory).env("YOHAKU_GLOBAL_MEMORY", &paths.global_memory)
        .env("YOHAKU_MEMORY_DIR", &paths.memory_dir).env("YOHAKU_SKILLS", &paths.skills_dir)
        .env("YOHAKU_SESSIONS", &paths.sessions_dir).env("YOHAKU_SCHEDULES", paths.root.join("schedules.json"))
        .env("YOHAKU_CHROME_PROFILE", paths.root.join("chrome-profile"))
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    if let Some(ep) = crate::chrome_cdp::discover(Some(&paths.root), None, None) {
        cmd.env("YOHAKU_CHROME_CDP_URL", ep.ws_url).env("YOHAKU_CHROME_HTTP_URL", ep.http_url);
    }
    if let Some(bin_dir) = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)) {
        let mut p: Vec<PathBuf> = std::env::var_os("PATH").map(|v| std::env::split_paths(&v).collect()).unwrap_or_default();
        if !p.iter().any(|x| x == &bin_dir) { p.push(bin_dir); if let Ok(j) = std::env::join_paths(p) { cmd.env("PATH", j); } }
    }
    for k in STRIP_ENV { cmd.env_remove(k); }
    for (k, _) in std::env::vars_os() { if k.to_string_lossy().starts_with("YOHAKU_SECRET_") { cmd.env_remove(k); } }
    #[cfg(unix)]
    unsafe { use std::os::unix::process::CommandExt; cmd.pre_exec(|| { libc::setpgid(0, 0); Ok(()) }); }

    let mut child = cmd.spawn().with_context(|| format!("spawn agy binary '{}' (is `agy` installed and on PATH?)", cfg.url))?;
    let (pid, stdout, stderr, done) = (child.id(), child.stdout.take().context("capture agy stdout")?, child.stderr.take().context("capture agy stderr")?, AtomicBool::new(false));
    let (mut new_cid, mut steps, mut fallback_streamed, mut res_ev) = (conv_id.unwrap_or("").to_owned(), BTreeMap::<u64, AgyStep>::new(), String::new(), None::<Value>);
    let err_out = thread::scope(|scope| {
        let eh = scope.spawn(move || {
            let (mut s, mut b) = (stderr, Vec::new());
            let _ = s.by_ref().take(8192).read_to_end(&mut b);
            let _ = std::io::copy(&mut s, &mut std::io::sink());
            String::from_utf8_lossy(&b).trim().to_owned()
        });
        let dref = &done;
        let w = scope.spawn(move || { while !dref.load(Ordering::Relaxed) { if cancelled.load(Ordering::Relaxed) { kill_child_pid(pid); break; } thread::park_timeout(Duration::from_millis(80)); } });
        let (mut line, mut rdr) = (String::new(), BufReader::new(stdout));
        while rdr.read_line(&mut line).unwrap_or(0) > 0 {
            if let Ok(ev) = serde_json::from_str::<Value>(line.trim()) {
                match ev["event"].as_str() {
                    Some("init") => if let Some(c) = ev["conversation_id"].as_str().filter(|s| !s.is_empty()) { new_cid = c.to_owned(); },
                    Some("step_update") => {
                        let su = &ev["step_update"];
                        let (st, state, delta) = (su["step_type"].as_str(), su["state"].as_str(), su["text_delta"].as_str());
                        match (st, su["step_index"].as_u64()) {
                            (Some("agent_response"), Some(idx)) => {
                                let entry = steps.entry(idx).or_default();
                                if let Some(d) = delta { entry.text.push_str(d); }
                                if state == Some("DONE") { entry.done = true; entry.context_tokens = parse_step_context(&su["usage"]); }
                            }
                            (Some("agent_response") | None, _) => if let Some(d) = delta { fallback_streamed.push_str(d); },
                            _ => {}
                        }
                        if let (Some(st), Some("ACTIVE")) = (st, state) { on_event(&format!("agy: {st}")); }
                    }
                    Some("result") => res_ev = Some(ev["result"].clone()),
                    _ => {}
                }
            }
            line.clear();
        }
        done.store(true, Ordering::Relaxed);
        w.thread().unpark();
        eh.join().unwrap_or_default()
    });
    let status = child.wait().context("wait for agy")?;
    if cancelled.load(Ordering::Relaxed) { bail!("turn cancelled"); }
    let context_tokens = steps.values().next_back().filter(|s| s.done).and_then(|s| s.context_tokens);
    if let Some(res) = res_ev {
        if let Some(c) = res["conversation_id"].as_str().filter(|s| !s.is_empty()) { new_cid = c.to_owned(); }
        if res["status"].as_str() != Some("SUCCESS") {
            let msg = res["error"].as_str().filter(|s| !s.is_empty()).unwrap_or_else(|| if err_out.is_empty() { "unknown agy error" } else { &err_out });
            return Err(classify_agy_error(msg));
        }
        let text = select_final_text(&steps, &fallback_streamed, res["response"].as_str().unwrap_or(""));
        return Ok(AgyInvocation { conv_id: new_cid, text, usage: parse_result_usage(&res["usage"]), context_tokens });
    }
    if !status.success() { return Err(classify_agy_error(if err_out.is_empty() { "agy exited without result" } else { &err_out })); }
    Ok(AgyInvocation { conv_id: new_cid, text: select_final_text(&steps, &fallback_streamed, ""), usage: None, context_tokens })
}

pub fn run_agy_turn(cfg: &ProviderConfig, paths: &SessionPaths, history: &[Value], effort: Option<&str>, cancelled: &AtomicBool, on_event: &mut impl FnMut(&str)) -> Result<ModelReply> {
    let (start, state_path) = (Instant::now(), agy_state_path(&paths.session_dir));
    let mut st: AgyState = read_json(&state_path).unwrap_or_default();
    let resuming = !st.conversation_id.is_empty();
    let img_notes = image_notes(paths, history);
    let mut prompt = build_agy_prompt(paths, history, resuming, st.synced_history_len);
    prompt.push_str(&img_notes);
    let inv = match invoke_agy(cfg, paths, &prompt, resuming.then_some(st.conversation_id.as_str()), effort, cancelled, on_event) {
        Ok(r) => r,
        Err(e) if resuming && !cancelled.load(Ordering::Relaxed) && { let m = format!("{e:#}").to_ascii_lowercase(); m.contains("conversation") && (m.contains("not found") || m.contains("no such") || m.contains("does not exist")) } => {
            let _ = fs::remove_file(&state_path); st = AgyState::default();
            let mut fresh = build_agy_prompt(paths, history, false, 0);
            fresh.push_str(&img_notes);
            invoke_agy(cfg, paths, &fresh, None, effort, cancelled, on_event)?
        }
        Err(e) => return Err(e),
    };
    let same = !st.conversation_id.is_empty() && st.conversation_id == inv.conv_id;
    let prev = if same { (st.input_tokens, st.cached_tokens, st.output_tokens) } else { (0, 0, 0) };
    let ((cum_in, cum_cached, cum_out), (d_in, d_cached, d_out), cache_reported) = match inv.usage {
        Some((ci, cc, co, cr)) => {
            let base = if same && ci >= prev.0 && cc >= prev.1 && co >= prev.2 { prev } else { (0, 0, 0) };
            ((ci, cc, co), (ci.saturating_sub(base.0), cc.saturating_sub(base.1), co.saturating_sub(base.2)), cr)
        }
        None => (prev, (0, 0, 0), false),
    };
    let _ = write_json(&state_path, &AgyState { conversation_id: inv.conv_id, synced_history_len: history.len() + 1, input_tokens: cum_in, cached_tokens: cum_cached, output_tokens: cum_out }, false);
    Ok(ModelReply {
        text: inv.text, tool_calls: Vec::new(), reasoning: Vec::new(), truncated: false, incomplete: false,
        usage: Usage {
            input_tokens: d_in.saturating_add(d_cached), cache_creation_tokens: 0, cached_tokens: d_cached, cache_reported,
            output_tokens: d_out, duration_ms: start.elapsed().as_millis() as u64, context_tokens: inv.context_tokens,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{model::Protocol, session::Meter, test_util::TempDir};
    use serde_json::json;

    #[test]
    fn select_final_text_extracts_verified_final_step_and_preserves_substantive_or_unstreamed() {
        let mk = |items: &[(u64, &str)]| -> BTreeMap<u64, AgyStep> {
            items.iter().map(|&(i, t)| (i, AgyStep { text: t.into(), done: true, context_tokens: None })).collect()
        };
        // Narration -> tool -> final answer strips pre-tool narration.
        assert_eq!(select_final_text(&mk(&[(1, "Spinning up link...\n"), (3, "Fresh link is live.\n")]), "", "Spinning up link...\nFresh link is live.\n"), "Fresh link is live.");
        // Narration -> tool -> NO_REPLY preserves exact NO_REPLY sentinel.
        assert_eq!(select_final_text(&mk(&[(1, "Checking Gmail...\n"), (3, "NO_REPLY\n")]), "", "Checking Gmail...\nNO_REPLY\n"), "NO_REPLY");
        // Substantive answer -> cleanup tool -> empty step 3 keeps answer.
        assert_eq!(select_final_text(&mk(&[(1, "Here is the report.\n"), (3, "  \n")]), "", "Here is the report.\n"), "Here is the report.");
        // Substantive answer -> cleanup tool -> bare "Done." keeps full response.
        assert_eq!(select_final_text(&mk(&[(1, "Here is the full audit.\n"), (3, "Done.\n")]), "", "Here is the full audit.\nDone.\n"), "Here is the full audit.\nDone.");
        // Partial / unstreamed extra content in result.response falls back conservatively to full response.
        assert_eq!(select_final_text(&mk(&[(1, "Step 1\n"), (3, "Step 3\n")]), "", "Step 1\nExtra https://example.com\nStep 3\n"), "Step 1\nExtra https://example.com\nStep 3");
        // Marker embedded in real prose stays intact (never suppressed).
        assert_eq!(select_final_text(&mk(&[(1, "Investigating...\n"), (3, "NO_REPLY: actually found 1 item\n")]), "", "Investigating...\nNO_REPLY: actually found 1 item\n"), "NO_REPLY: actually found 1 item");
        // Blank result.response falls back to assembled steps / streamed deltas.
        assert_eq!(select_final_text(&mk(&[(1, "Working...\n"), (3, "Finished result\n")]), "", ""), "Finished result");
        assert_eq!(select_final_text(&BTreeMap::new(), "legacy delta\n", ""), "legacy delta");
    }

    #[cfg(unix)]
    #[test]
    fn agy_accounting_normalizes_inclusive_input_extracts_final_context_and_preserves_missing_usage_baseline() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new("yh-agy-acct");
        let paths = SessionPaths::from_root(&dir, "agy-acct");
        paths.ensure_dirs().unwrap();
        let bin = dir.join("fake-agy.sh");
        fs::write(&bin, r#"#!/bin/sh
case "$*" in
  *STEP_CAPTURE*)
    printf '%s\n' '{"event":"init","conversation_id":"c-cap"}'
    printf '%s\n' '{"event":"step_update","step_update":{"step_index":1,"state":"ACTIVE","step_type":"agent_response","text_delta":"STEP_ONE_"}}'
    printf '%s\n' '{"event":"step_update","step_update":{"step_index":1,"state":"DONE","step_type":"agent_response","text_delta":"NARRATION\n","usage":{"input_tokens":17827,"output_tokens":90,"cache_read_tokens":0}}}'
    printf '%s\n' '{"event":"step_update","step_update":{"step_index":2,"state":"DONE","step_type":"tool","text_delta":"TOOL_NOISE"}}'
    printf '%s\n' '{"event":"step_update","step_update":{"step_index":3,"state":"ACTIVE","step_type":"agent_response","text_delta":"DONE_TEST"}}'
    printf '%s\n' '{"event":"step_update","step_update":{"step_index":3,"state":"DONE","step_type":"agent_response","text_delta":"\n","usage":{"input_tokens":2341,"output_tokens":21,"cache_read_tokens":15613}}}'
    printf '%s\n' '{"event":"result","result":{"conversation_id":"c-cap","status":"SUCCESS","response":"STEP_ONE_NARRATION\nDONE_TEST\n","usage":{"input_tokens":20168,"output_tokens":111,"cache_read_tokens":15613}}}'
    ;;
  *MISSING_RESULT*)
    printf '%s\n' '{"event":"init","conversation_id":"c-cap"}'
    printf '%s\n' '{"event":"step_update","step_update":{"step_index":1,"state":"DONE","step_type":"agent_response","text_delta":"NO_RES_OK\n"}}'
    ;;
  *FOLLOWUP_AFTER_MISSING*)
    printf '%s\n' '{"event":"result","result":{"conversation_id":"c-cap","status":"SUCCESS","response":"AFTER_OK\n","usage":{"input_tokens":25168,"output_tokens":161,"cache_read_tokens":35613}}}'
    ;;
  *NO_REPLY_RUN*)
    printf '%s\n' '{"event":"step_update","step_update":{"step_index":1,"state":"DONE","step_type":"agent_response","text_delta":"Checking inbox...\n"}}'
    printf '%s\n' '{"event":"step_update","step_update":{"step_index":2,"state":"DONE","step_type":"tool"}}'
    printf '%s\n' '{"event":"step_update","step_update":{"step_index":3,"state":"DONE","step_type":"agent_response","text_delta":"NO_REPLY\n"}}'
    printf '%s\n' '{"event":"result","result":{"conversation_id":"c-cap","status":"SUCCESS","response":"Checking inbox...\nNO_REPLY\n","usage":{"input_tokens":26168,"output_tokens":171,"cache_read_tokens":45613}}}'
    ;;
esac"#).unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();

        let cfg = ProviderConfig { protocol: Protocol::Agy, url: bin.display().to_string(), api_key: String::new(), model: "m".into(), effort: None, context_window: None, pricing: Default::default(), agy_skip_permissions: true };
        let cancel = AtomicBool::new(false);

        // 1. Live two-step capture: inclusive input = 20168 + 15613 = 35781, context = 2341 + 15613 = 17954, text = DONE_TEST.
        let r1 = run_agy_turn(&cfg, &paths, &[json!({"role":"user","content":"STEP_CAPTURE"})], None, &cancel, &mut |_| {}).unwrap();
        assert_eq!(r1.text, "DONE_TEST");
        assert_eq!((r1.usage.input_tokens, r1.usage.cached_tokens, r1.usage.output_tokens, r1.usage.context_tokens), (35_781, 15_613, 111, Some(17_954)));
        // Pricing math sees exact uncached input = 20168 (not underflowed 0).
        let pricing = crate::session::Pricing { input_per_m: Some(1.0), cached_per_m: Some(0.1), output_per_m: Some(2.0), ..Default::default() };
        let mut meter = Meter::default();
        meter.record_model_call_for_protocol(r1.usage.input_tokens, 0, r1.usage.cached_tokens, r1.usage.output_tokens, 0, Some(&pricing), false);
        let expected_cost = (20_168.0 * 1.0 + 15_613.0 * 0.1 + 111.0 * 2.0) / 1_000_000.0;
        assert!((meter.estimated_cost_usd - expected_cost).abs() < 1e-9);

        // 2. Successful exit without result preserves cumulative baseline instead of zeroing it.
        let r2 = run_agy_turn(&cfg, &paths, &[json!({"role":"user","content":"MISSING_RESULT"})], None, &cancel, &mut |_| {}).unwrap();
        assert_eq!((r2.text.as_str(), r2.usage.input_tokens, r2.usage.cached_tokens, r2.usage.cache_reported), ("NO_RES_OK", 0, 0, false));
        let st: AgyState = read_json(&agy_state_path(&paths.session_dir)).unwrap();
        assert_eq!((st.input_tokens, st.cached_tokens, st.output_tokens), (20_168, 15_613, 111));

        // 3. Subsequent cumulative result computes exact delta against preserved baseline (+5000 uncached + 20000 cached = 25000).
        let r3 = run_agy_turn(&cfg, &paths, &[json!({"role":"user","content":"FOLLOWUP_AFTER_MISSING"})], None, &cancel, &mut |_| {}).unwrap();
        assert_eq!((r3.text.as_str(), r3.usage.input_tokens, r3.usage.cached_tokens, r3.usage.output_tokens, r3.usage.context_tokens), ("AFTER_OK", 25_000, 20_000, 50, None));

        // 4. Narrated tool turn ending in NO_REPLY yields exact NO_REPLY so proactive delivery stays silent.
        let r4 = run_agy_turn(&cfg, &paths, &[json!({"role":"user","content":"NO_REPLY_RUN"})], None, &cancel, &mut |_| {}).unwrap();
        assert_eq!(r4.text, "NO_REPLY");
        assert!(crate::telegram::is_silent_reply(&r4.text));
    }

    #[cfg(unix)]
    #[test]
    fn agy_receives_full_env_memory_skills_images_and_drains_large_stderr() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new("yh-agy-free");
        let paths = SessionPaths::from_root(&dir, "agy-free");
        paths.ensure_dirs().unwrap();
        fs::write(&paths.global_memory, "prefer concise answers").unwrap();
        fs::write(&paths.memory, "session note alpha").unwrap();
        fs::write(paths.skills_dir.join("deploy.md"), "# deploy").unwrap();
        let (dump, bin) = (dir.join("dump.txt"), dir.join("fake-agy-free.sh"));
        fs::write(&bin, format!(r#"#!/bin/sh
printf 'ENV:%s|%s|%s|%s|%s\nARGS:%s\n' "$YOHAKU_STATE_DIR" "$YOHAKU_MEMORY_DIR" "$YOHAKU_SKILLS" "$YOHAKU_SCHEDULES" "${{YOHAKU_ATIF_PATH:-STRIPPED}}" "$*" > "{}"
head -c 20000 /dev/zero | tr '\0' 'E' >&2
printf '%s\n' '{{"event":"result","result":{{"conversation_id":"c-free","status":"SUCCESS","response":"FREE_OK\n","usage":{{"input_tokens":10,"cache_read_tokens":5,"output_tokens":3}}}}}}'
"#, dump.display())).unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();

        let cfg = ProviderConfig { protocol: Protocol::Agy, url: bin.display().to_string(), api_key: String::new(), model: "m".into(), effort: None, context_window: None, pricing: Default::default(), agy_skip_permissions: true };
        let hist = vec![json!({"role": "user", "content": "inspect image", "images": ["data:image/png;base64,iVBORw0KGgo="]})];
        let r = run_agy_turn(&cfg, &paths, &hist, None, &AtomicBool::new(false), &mut |_| {}).unwrap();
        assert_eq!(r.text, "FREE_OK");
        let seen = fs::read_to_string(&dump).unwrap();
        assert!(seen.contains(&paths.root.display().to_string()) && seen.contains(&paths.memory_dir.display().to_string()) && seen.contains(&paths.skills_dir.display().to_string()));
        assert!(seen.contains("prefer concise answers") && seen.contains("session note alpha") && seen.contains("deploy.md"));
        assert!(seen.contains("[Attached image:") && seen.contains(".png]"), "missing materialized image path: {seen}");
        assert!(fs::read_dir(&paths.inbox).unwrap().any(|e| e.unwrap().path().extension().is_some_and(|x| x == "png")));

        // Telegram messages that already include [Incoming attachment saved at: ...] must not duplicate inbox files.
        let before = fs::read_dir(&paths.inbox).unwrap().count();
        assert!(image_notes(&paths, &[json!({"role":"user","content":"hi\n\n[Incoming attachment saved at: /x.jpg]","images":["data:image/jpeg;base64,/9j/"]})]).is_empty());
        assert_eq!(fs::read_dir(&paths.inbox).unwrap().count(), before);
    }
}
