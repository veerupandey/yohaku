use super::{ModelApiError, ModelReply, ProviderConfig, Usage};
use crate::session::{floor_char_boundary, read_json, write_json, SessionPaths};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{fs, io::{BufRead, BufReader, Read}, path::{Path, PathBuf}, process::{Command, Stdio}, sync::atomic::{AtomicBool, Ordering}, thread, time::{Duration, Instant}};

const EFFORT_SUFFIXES: &[&str] = &["-xhigh", "-high", "-medium", "-low", "-max", "-minimal", "-none"];
const STRIP_ENV: &[&str] = &["OPENAI_API_KEY", "ANTHROPIC_API_KEY", "GEMINI_API_KEY", "GOOGLE_API_KEY", "TELEGRAM_BOT_TOKEN", "YOHAKU_MODEL_KEY"];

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
    let mut out = if resuming { String::new() } else { format!("[Yohaku session '{}' | workspace: {} | outbox: {} | inbox: {}]\n", paths.session_id, paths.workspace.display(), paths.outbox.display(), paths.inbox.display()) };
    if !chunks.is_empty() {
        let (h, f) = if resuming { ("[Turns on another model since last agy reply:]\n", "\n[End delta]\n\n") } else { ("[Prior conversation context:]\n", "\n[End prior context]\n\n") };
        out.push_str(h); out.push_str(&chunks.join("\n")); out.push_str(f);
    }
    out.push_str(cur);
    out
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

fn invoke_agy(cfg: &ProviderConfig, paths: &SessionPaths, prompt: &str, conv_id: Option<&str>, effort: Option<&str>, cancelled: &AtomicBool, on_event: &mut impl FnMut(&str)) -> Result<(String, String, u64, u64, u64)> {
    let (model_arg, eff_arg) = agy_model_and_effort(&cfg.model, effort);
    let mut cmd = Command::new(&cfg.url);
    cmd.args(["-p", prompt, "--output-format", "stream-json", "--model", model_arg]);
    if let Some(e) = eff_arg { cmd.args(["--effort", e]); }
    if let Some(cid) = conv_id { cmd.args(["--conversation", cid]); }
    if cfg.agy_skip_permissions { cmd.arg("--dangerously-skip-permissions"); } else { cmd.args(["--mode", "auto"]); }
    cmd.current_dir(&paths.workspace).env("YOHAKU_WORKSPACE", &paths.workspace).env("YOHAKU_OUTBOX", &paths.outbox).env("YOHAKU_INBOX", &paths.inbox).env("YOHAKU_SESSION", &paths.session_id)
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    for k in STRIP_ENV { cmd.env_remove(k); }
    for (k, _) in std::env::vars() { if k.starts_with("YOHAKU_SECRET_") { cmd.env_remove(k); } }
    #[cfg(unix)]
    unsafe { use std::os::unix::process::CommandExt; cmd.pre_exec(|| { libc::setpgid(0, 0); Ok(()) }); }

    let mut child = cmd.spawn().with_context(|| format!("spawn agy binary '{}' (is `agy` installed and on PATH?)", cfg.url))?;
    let (pid, stdout, stderr, done) = (child.id(), child.stdout.take().context("capture agy stdout")?, child.stderr.take().context("capture agy stderr")?, AtomicBool::new(false));
    let (mut new_cid, mut streamed, mut res_ev) = (conv_id.unwrap_or("").to_owned(), String::new(), None::<Value>);
    let err_out = thread::scope(|scope| {
        let eh = scope.spawn(move || { let mut b = Vec::new(); let _ = stderr.take(8192).read_to_end(&mut b); String::from_utf8_lossy(&b).trim().to_owned() });
        let dref = &done;
        scope.spawn(move || { while !dref.load(Ordering::Relaxed) { if cancelled.load(Ordering::Relaxed) { kill_child_pid(pid); break; } thread::sleep(Duration::from_millis(80)); } });
        let (mut line, mut rdr) = (String::new(), BufReader::new(stdout));
        while rdr.read_line(&mut line).unwrap_or(0) > 0 {
            if let Ok(ev) = serde_json::from_str::<Value>(line.trim()) {
                match ev["event"].as_str() {
                    Some("init") => if let Some(c) = ev["conversation_id"].as_str().filter(|s| !s.is_empty()) { new_cid = c.to_owned(); },
                    Some("step_update") => {
                        let su = &ev["step_update"];
                        if let Some(d) = su["text_delta"].as_str() { streamed.push_str(d); }
                        if let (Some(st), Some("ACTIVE")) = (su["step_type"].as_str(), su["state"].as_str()) { on_event(&format!("agy: {st}")); }
                    }
                    Some("result") => res_ev = Some(ev["result"].clone()),
                    _ => {}
                }
            }
            line.clear();
        }
        done.store(true, Ordering::Relaxed);
        eh.join().unwrap_or_default()
    });
    let status = child.wait().context("wait for agy")?;
    if cancelled.load(Ordering::Relaxed) { bail!("turn cancelled"); }
    if let Some(res) = res_ev {
        if let Some(c) = res["conversation_id"].as_str().filter(|s| !s.is_empty()) { new_cid = c.to_owned(); }
        if res["status"].as_str() != Some("SUCCESS") {
            let msg = res["error"].as_str().filter(|s| !s.is_empty()).unwrap_or_else(|| if err_out.is_empty() { "unknown agy error" } else { &err_out });
            return Err(classify_agy_error(msg));
        }
        let text = res["response"].as_str().filter(|s| !s.trim().is_empty()).unwrap_or(&streamed).trim_end().to_owned();
        let u = &res["usage"];
        return Ok((new_cid, text, u["input_tokens"].as_u64().unwrap_or(0), u["cache_read_tokens"].as_u64().unwrap_or(0), u["output_tokens"].as_u64().unwrap_or(0)));
    }
    if !status.success() { return Err(classify_agy_error(if err_out.is_empty() { "agy exited without result" } else { &err_out })); }
    Ok((new_cid, streamed.trim_end().to_owned(), 0, 0, 0))
}

pub fn run_agy_turn(cfg: &ProviderConfig, paths: &SessionPaths, history: &[Value], effort: Option<&str>, cancelled: &AtomicBool, on_event: &mut impl FnMut(&str)) -> Result<ModelReply> {
    let (start, state_path) = (Instant::now(), agy_state_path(&paths.session_dir));
    let mut st: AgyState = read_json(&state_path).unwrap_or_default();
    let resuming = !st.conversation_id.is_empty();
    let prompt = build_agy_prompt(paths, history, resuming, st.synced_history_len);
    let (new_cid, text, cum_in, cum_cached, cum_out) = match invoke_agy(cfg, paths, &prompt, resuming.then_some(st.conversation_id.as_str()), effort, cancelled, on_event) {
        Ok(r) => r,
        Err(e) if resuming && !cancelled.load(Ordering::Relaxed) && { let m = format!("{e:#}").to_ascii_lowercase(); m.contains("conversation") && (m.contains("not found") || m.contains("no such") || m.contains("does not exist")) } => {
            let _ = fs::remove_file(&state_path); st = AgyState::default();
            invoke_agy(cfg, paths, &build_agy_prompt(paths, history, false, 0), None, effort, cancelled, on_event)?
        }
        Err(e) => return Err(e),
    };
    let same = !st.conversation_id.is_empty() && st.conversation_id == new_cid && cum_in >= st.input_tokens;
    let (d_in, d_cached, d_out) = if same { (cum_in - st.input_tokens, cum_cached.saturating_sub(st.cached_tokens), cum_out.saturating_sub(st.output_tokens)) } else { (cum_in, cum_cached, cum_out) };
    let _ = write_json(&state_path, &AgyState { conversation_id: new_cid, synced_history_len: history.len() + 1, input_tokens: cum_in, cached_tokens: cum_cached, output_tokens: cum_out }, false);
    Ok(ModelReply {
        text, tool_calls: Vec::new(), reasoning: Vec::new(), truncated: false, incomplete: false,
        usage: Usage { input_tokens: d_in, cache_creation_tokens: 0, cached_tokens: d_cached, cache_reported: true, output_tokens: d_out, duration_ms: start.elapsed().as_millis() as u64 },
    })
}
