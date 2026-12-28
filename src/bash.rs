use crate::{chrome_cdp::ChromeEndpoints, secrets, session::{ceil_char_boundary, env_parse, env_str, floor_char_boundary, now_ms, sanitize_session_id, write_json, SessionPaths}};
use anyhow::{Context, Result};
use serde::Serialize;
use serde_json::json;
use std::{collections::VecDeque, fs::{self, File, OpenOptions}, io::{Read, Write}, path::{Path, PathBuf}, process::{Command, Stdio}, sync::{atomic::{AtomicBool, Ordering}, Arc, Mutex}, thread, time::{Duration, Instant, UNIX_EPOCH}};

#[cfg(unix)]
use std::os::unix::process::CommandExt;
#[cfg(windows)]
use std::os::windows::process::CommandExt;

const MAX_OUTPUT_BYTES: usize = 32 * 1024;
const STREAM_PREVIEW_HALF: usize = 16 * 1024;
const DEFAULT_MAX_RUN_LOG_BYTES: usize = 10 * 1024 * 1024;
const DEFAULT_MAX_RUN_DIRS: usize = 200;
const STRIPPED_PROVIDER_KEYS: &[&str] = &["TELEGRAM_BOT_TOKEN", "OPENAI_API_KEY", "ANTHROPIC_API_KEY", "GEMINI_API_KEY", "GOOGLE_API_KEY", "YOHAKU_MODEL_KEY"];

#[derive(Debug, Clone, Serialize)]
pub struct BashResult {
    pub exit_code: i32, pub timed_out: bool, pub cancelled: bool, pub duration_ms: u64, pub output: String,
    #[serde(skip_serializing_if = "Option::is_none")] pub truncated_log: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")] pub stdout_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")] pub stderr_path: Option<String>,
    pub stdout_bytes: usize, pub stderr_bytes: usize,
    #[serde(skip)] pub bg_process_alive: bool,
}
impl BashResult {
    fn cancelled(duration_ms: u64) -> Self { Self { exit_code: -1, timed_out: false, cancelled: true, duration_ms, output: String::new(), truncated_log: None, stdout_path: None, stderr_path: None, stdout_bytes: 0, stderr_bytes: 0, bg_process_alive: false } }
}

struct StreamSink {
    file: Option<File>, file_written: usize, file_cap: usize, file_capped: bool, write_failed: bool, closed: bool,
    head: Vec<u8>, tail: VecDeque<u8>, total_bytes: usize,
    pending: Vec<u8>, needles: Arc<Vec<String>>, overlap: usize,
}

impl StreamSink {
    fn new(path: &Path, needles: Arc<Vec<String>>, file_cap: usize) -> Self {
        let (file, write_failed) = match open_private_file(path) { Ok(f) => (Some(f), false), Err(_) => (None, true) };
        let overlap = needles.iter().map(String::len).max().unwrap_or(0).saturating_sub(1);
        Self { file, file_written: 0, file_cap, file_capped: false, write_failed, closed: false, head: Vec::new(), tail: VecDeque::new(), total_bytes: 0, pending: Vec::new(), needles, overlap }
    }

    fn emit(&mut self, bytes: &[u8]) {
        if bytes.is_empty() { return; }
        self.total_bytes += bytes.len();
        if let Some(f) = &mut self.file {
            if self.file_written < self.file_cap {
                let take = (self.file_cap - self.file_written).min(bytes.len());
                if f.write_all(&bytes[..take]).is_ok() { self.file_written += take; } else { self.write_failed = true; }
                if take < bytes.len() { self.file_capped = true; }
            } else { self.file_capped = true; }
        }
        if self.head.len() < STREAM_PREVIEW_HALF { self.head.extend_from_slice(&bytes[..(STREAM_PREVIEW_HALF - self.head.len()).min(bytes.len())]); }
        if bytes.len() >= STREAM_PREVIEW_HALF {
            self.tail.clear(); self.tail.extend(&bytes[bytes.len() - STREAM_PREVIEW_HALF..]);
        } else {
            let overflow = (self.tail.len() + bytes.len()).saturating_sub(STREAM_PREVIEW_HALF);
            if overflow > 0 { self.tail.drain(..overflow); }
            self.tail.extend(bytes);
        }
    }

    fn push(&mut self, chunk: &[u8]) {
        if self.closed { return; }
        if self.needles.is_empty() { self.emit(chunk); return; }
        self.pending.extend_from_slice(chunk);
        let valid_end = trailing_incomplete_utf8_start(&self.pending);
        if valid_end <= self.overlap { return; }
        let (trailing, raw) = (self.pending.split_off(valid_end), std::mem::take(&mut self.pending));
        let text = String::from_utf8_lossy(&raw);
        let redacted = secrets::redact_cow(&text, &self.needles);
        let keep_from = floor_char_boundary(&redacted, redacted.len().saturating_sub(self.overlap));
        self.emit(&redacted.as_bytes()[..keep_from]);
        self.pending = [&redacted.as_bytes()[keep_from..], &trailing].concat();
    }

    fn finish(&mut self) {
        if self.closed { return; }
        if !self.pending.is_empty() {
            let raw = std::mem::take(&mut self.pending);
            self.emit(secrets::redact_cow(&String::from_utf8_lossy(&raw), &self.needles).as_bytes());
        }
        if let Some(mut f) = self.file.take() { let _ = f.flush(); }
        self.closed = true;
    }

    fn preview(&self, path: &Path) -> String {
        if self.total_bytes == 0 { return String::new(); }
        if self.total_bytes <= STREAM_PREVIEW_HALF { return String::from_utf8_lossy(&self.head).into_owned(); }
        let tail: Vec<u8> = self.tail.iter().copied().collect();
        let cap = self.head.len() + tail.len();
        if self.total_bytes <= cap {
            return String::from_utf8_lossy(&[self.head.as_slice(), &tail[cap - self.total_bytes..]].concat()).into_owned();
        }
        let note = if self.write_failed { "log file write failed".into() }
            else if self.file_capped { format!("first {} bytes saved at {}", self.file_written, path.display()) }
            else { format!("saved at {}", path.display()) };
        format!("{}\n\n... [truncated {} bytes; {note}] ...\n\n{}", String::from_utf8_lossy(&self.head), self.total_bytes - cap, String::from_utf8_lossy(&tail))
    }
}

fn trailing_incomplete_utf8_start(buf: &[u8]) -> usize {
    let len = buf.len();
    for back in 1..=len.min(3) {
        let b = buf[len - back];
        if (b & 0xC0) != 0x80 {
            let expected = if b < 0x80 { 1 } else if (b & 0xE0) == 0xC0 { 2 } else if (b & 0xF0) == 0xE0 { 3 } else if (b & 0xF8) == 0xF0 { 4 } else { 1 };
            return if back < expected { len - back } else { len };
        }
    }
    len
}

fn open_private_file(path: &Path) -> Result<File> {
    let mut opts = OpenOptions::new();
    opts.create(true).truncate(true).write(true);
    #[cfg(unix)]
    { use std::os::unix::fs::OpenOptionsExt; opts.mode(0o600); }
    opts.open(path).with_context(|| format!("create {}", path.display()))
}

pub fn run_dir_for(paths: &SessionPaths, call_id: &str) -> PathBuf { run_dir_for_turn(paths, None, call_id) }

pub fn run_dir_for_turn(paths: &SessionPaths, turn_id: Option<&str>, call_id: &str) -> PathBuf {
    let (prefix, hash) = (sanitize_session_id(&call_id[..floor_char_boundary(call_id, 32)]), crate::memory::fnv1a_64(call_id.as_bytes()));
    paths.runs.join(match turn_id { Some(tid) => format!("{}-{prefix}-{hash:016x}", sanitize_session_id(tid)), None => format!("{prefix}-{hash:016x}") })
}

pub fn run(paths: &SessionPaths, chrome: Option<&ChromeEndpoints>, command: &str, timeout_s: u64, cancelled: &Arc<AtomicBool>) -> Result<BashResult> {
    run_call(paths, chrome, &format!("run-{}-{}", now_ms(), &uuid::Uuid::new_v4().simple().to_string()[..8]), command, timeout_s, cancelled)
}

pub fn run_call(paths: &SessionPaths, chrome: Option<&ChromeEndpoints>, call_id: &str, command: &str, timeout_s: u64, cancelled: &Arc<AtomicBool>) -> Result<BashResult> {
    run_call_in_turn(paths, chrome, None, call_id, command, timeout_s, cancelled)
}

pub fn run_call_in_turn(paths: &SessionPaths, chrome: Option<&ChromeEndpoints>, turn_id: Option<&str>, call_id: &str, command: &str, timeout_s: u64, cancelled: &Arc<AtomicBool>) -> Result<BashResult> {
    if cancelled.load(Ordering::Relaxed) { return Ok(BashResult::cancelled(0)); }
    let (timeout, start) = (Duration::from_secs(timeout_s.clamp(1, 3600)), Instant::now());
    let run_dir = run_dir_for_turn(paths, turn_id, call_id);
    let safe_id = run_dir.file_name().and_then(|n| n.to_str()).unwrap_or("run").to_owned();
    fs::create_dir_all(&run_dir).with_context(|| format!("create {}", run_dir.display()))?;
    #[cfg(unix)]
    { use std::os::unix::fs::PermissionsExt; let _ = fs::set_permissions(&run_dir, fs::Permissions::from_mode(0o700)); }
    let (stdout_file, stderr_file) = (run_dir.join("stdout"), run_dir.join("stderr"));

    let mut cmd = build_shell_command(command);
    cmd.current_dir(&paths.workspace).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped())
        .env("YOHAKU_SESSION", &paths.session_id).env("YOHAKU_STATE_DIR", &paths.root).env("YOHAKU_WORKSPACE", &paths.workspace)
        .env("YOHAKU_HISTORY", &paths.history).env("YOHAKU_MEMORY", &paths.memory).env("YOHAKU_GLOBAL_MEMORY", &paths.global_memory)
        .env("YOHAKU_MEMORY_DIR", &paths.memory_dir).env("YOHAKU_SKILLS", &paths.skills_dir).env("YOHAKU_SESSIONS", &paths.sessions_dir)
        .env("YOHAKU_SCHEDULES", paths.root.join("schedules.json")).env("YOHAKU_INBOX", &paths.inbox).env("YOHAKU_OUTBOX", &paths.outbox)
        .env("YOHAKU_CHROME_PROFILE", paths.root.join("chrome-profile")).env("YOHAKU_CALL_ID", &safe_id).env("YOHAKU_RUN_DIR", &run_dir);
    let expose_keys = env_str("YOHAKU_EXPOSE_PROVIDER_KEYS").as_deref() == Some("1");
    for k in STRIPPED_PROVIDER_KEYS { if *k == "TELEGRAM_BOT_TOKEN" || !expose_keys { cmd.env_remove(k); } }

    let resolved_secrets = secrets::resolve_all(&paths.root);
    for (k, v) in &resolved_secrets { cmd.env(secrets::env_var_name(k), v); }
    if let Some(ep) = chrome { cmd.env("YOHAKU_CHROME_CDP_URL", &ep.ws_url).env("YOHAKU_CHROME_HTTP_URL", &ep.http_url); }
    if let Some(bin_dir) = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)) {
        let mut p: Vec<PathBuf> = std::env::var_os("PATH").map(|v| std::env::split_paths(&v).collect()).unwrap_or_default();
        if !p.iter().any(|x| x == &bin_dir) { p.insert(0, bin_dir); if let Ok(j) = std::env::join_paths(p) { cmd.env("PATH", j); } }
    }
    #[cfg(unix)]
    unsafe { cmd.pre_exec(|| { libc::setpgid(0, 0); Ok(()) }); }
    #[cfg(windows)]
    cmd.creation_flags(0x0000_0200);

    let (file_cap, needles) = (env_parse("YOHAKU_MAX_RUN_LOG_BYTES", DEFAULT_MAX_RUN_LOG_BYTES), Arc::new(secrets::needles(&resolved_secrets)));
    if cancelled.load(Ordering::Relaxed) { return Ok(BashResult::cancelled(start.elapsed().as_millis() as u64)); }
    let mut child = cmd.spawn().context("spawn shell")?;
    let pid = child.id();
    let (out_sink, err_sink) = (Arc::new(Mutex::new(StreamSink::new(&stdout_file, needles.clone(), file_cap))), Arc::new(Mutex::new(StreamSink::new(&stderr_file, needles, file_cap))));
    let (out_r, err_r) = (spawn_reader(child.stdout.take(), out_sink.clone()), spawn_reader(child.stderr.take(), err_sink.clone()));
    let (mut timed_out, mut was_cancelled) = (false, false);
    let exit_code = loop {
        if let Some(st) = child.try_wait()? { break st.code().unwrap_or(-1); }
        if cancelled.load(Ordering::Relaxed) || start.elapsed() >= timeout {
            if cancelled.load(Ordering::Relaxed) { was_cancelled = true; } else { timed_out = true; }
            kill_tree(pid); let _ = child.wait(); break -1;
        }
        thread::sleep(Duration::from_millis(if start.elapsed() < Duration::from_millis(50) { 2 } else { 15 }));
    };
    #[cfg(unix)]
    let bg_process_alive = !timed_out && !was_cancelled && unsafe { libc::kill(-(pid as i32), 0) == 0 };
    #[cfg(not(unix))]
    let bg_process_alive = false;
    for h in [out_r, err_r].into_iter().flatten() { let t0 = Instant::now(); while !h.is_finished() && t0.elapsed() < Duration::from_millis(300) { thread::sleep(Duration::from_millis(2)); } }

    let (stdout_bytes, stdout_written, stdout_preview) = finalize_sink(&out_sink, &stdout_file);
    let (stderr_bytes, stderr_written, stderr_preview) = finalize_sink(&err_sink, &stderr_file);
    let combined = match (stdout_preview.is_empty(), stderr_preview.is_empty()) {
        (false, false) => format!("{stdout_preview}\n[stderr]\n{stderr_preview}"), (false, true) => stdout_preview,
        (true, false) => format!("[stderr]\n{stderr_preview}"), (true, true) => String::new(),
    };
    let truncated = stdout_bytes > MAX_OUTPUT_BYTES || stderr_bytes > MAX_OUTPUT_BYTES || combined.len() > MAX_OUTPUT_BYTES;
    let output = if combined.len() > MAX_OUTPUT_BYTES {
        let half = MAX_OUTPUT_BYTES / 2;
        format!("{}\n\n... [truncated {} bytes; logs in {}] ...\n\n{}", &combined[..floor_char_boundary(&combined, half)], combined.len() - MAX_OUTPUT_BYTES, run_dir.display(), &combined[ceil_char_boundary(&combined, combined.len() - half)..])
    } else { combined };

    let (stdout_path, stderr_path) = ((stdout_written > 0).then(|| stdout_file.display().to_string()), (stderr_written > 0).then(|| stderr_file.display().to_string()));
    let truncated_log = truncated.then(|| stdout_path.clone().or_else(|| stderr_path.clone()).unwrap_or_else(|| run_dir.display().to_string()));
    let duration_ms = start.elapsed().as_millis() as u64;
    let _ = write_json(&run_dir.join("meta.json"), &json!({"turn_id": turn_id, "call_id": call_id, "exit_code": exit_code, "timed_out": timed_out, "cancelled": was_cancelled, "duration_ms": duration_ms, "stdout_bytes": stdout_bytes, "stdout_persisted_bytes": stdout_written, "stderr_bytes": stderr_bytes, "stderr_persisted_bytes": stderr_written, "stdout_path": stdout_path, "stderr_path": stderr_path, "completed_at_ms": now_ms()}), true);
    prune_old_runs(&paths.runs, env_parse("YOHAKU_MAX_RUN_DIRS", DEFAULT_MAX_RUN_DIRS));
    Ok(BashResult { exit_code, timed_out, cancelled: was_cancelled, duration_ms, output, truncated_log, stdout_path: truncated.then_some(stdout_path).flatten(), stderr_path: truncated.then_some(stderr_path).flatten(), stdout_bytes, stderr_bytes, bg_process_alive })
}

fn finalize_sink(sink: &Mutex<StreamSink>, path: &Path) -> (usize, usize, String) {
    let mut s = sink.lock().unwrap_or_else(|e| e.into_inner());
    s.finish();
    (s.total_bytes, s.file_written, s.preview(path))
}

fn prune_old_runs(runs_dir: &Path, max_dirs: usize) {
    let Ok(rd) = fs::read_dir(runs_dir) else { return };
    let mut dirs: Vec<_> = rd.filter_map(Result::ok).filter(|e| e.path().is_dir() && e.path().join("meta.json").is_file()).map(|e| (e.metadata().and_then(|m| m.modified()).unwrap_or(UNIX_EPOCH), e.path())).collect();
    if dirs.len() <= max_dirs { return; }
    dirs.sort_by_key(|(t, _)| *t);
    for (_, p) in &dirs[..dirs.len() - max_dirs] { let _ = fs::remove_dir_all(p); }
}

fn spawn_reader<R: Read + Send + 'static>(pipe: Option<R>, sink: Arc<Mutex<StreamSink>>) -> Option<thread::JoinHandle<()>> {
    pipe.map(|mut r| thread::spawn(move || {
        let mut chunk = [0u8; 4096];
        while let Ok(n) = r.read(&mut chunk) { if n == 0 { break; } sink.lock().unwrap_or_else(|e| e.into_inner()).push(&chunk[..n]); }
    }))
}

fn build_shell_command(command: &str) -> Command {
    if let Some(custom) = env_str("YOHAKU_SHELL") {
        let mut c = Command::new(&custom);
        let l = custom.to_ascii_lowercase();
        if ["pwsh", "pwsh.exe", "powershell", "powershell.exe"].iter().any(|s| l.ends_with(s)) { c.args(["-NoProfile", "-NonInteractive", "-Command", command]); } else { c.args(["-c", command]); }
        return c;
    }
    #[cfg(unix)]
    { let mut c = Command::new(if std::path::Path::new("/bin/bash").is_file() { "/bin/bash" } else { "/bin/sh" }); c.args(["-c", command]); c }
    #[cfg(windows)]
    { let mut c = Command::new(if Command::new("pwsh").arg("-Version").stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok() { "pwsh" } else { "powershell.exe" }); c.args(["-NoProfile", "-NonInteractive", "-Command", command]); c }
}

fn kill_tree(pid: u32) {
    #[cfg(unix)]
    { let pgid = pid as libc::pid_t; unsafe { libc::kill(-pgid, libc::SIGTERM) }; thread::sleep(Duration::from_millis(120)); unsafe { libc::kill(-pgid, libc::SIGKILL) }; }
    #[cfg(windows)]
    { let _ = Command::new("taskkill").args(["/PID", &pid.to_string(), "/T", "/F"]).stdout(Stdio::null()).stderr(Stdio::null()).status(); }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::TempDir;

    #[test]
    fn runs_bash_in_workspace_with_env() {
        let dir = TempDir::new("yh-bash");
        let paths = SessionPaths::from_root(&dir, "test");
        paths.ensure_dirs().unwrap();
        let cmd = if cfg!(windows) { "Write-Output hello; Get-Location" } else { "echo hello && pwd" };
        let res = run(&paths, None, cmd, 10, &Arc::new(AtomicBool::new(false))).unwrap();
        assert_eq!(res.exit_code, 0);
        assert!(!res.timed_out && res.output.contains("hello"));
    }

    #[test]
    fn enforces_timeout() {
        let dir = TempDir::new("yh-bash-to");
        let paths = SessionPaths::from_root(&dir, "test");
        paths.ensure_dirs().unwrap();
        let cmd = if cfg!(windows) { "Start-Sleep -Seconds 10" } else { "sleep 10" };
        assert!(run(&paths, None, cmd, 1, &Arc::new(AtomicBool::new(false))).unwrap().timed_out);
    }

    #[test]
    fn injects_and_redacts_blind_secrets_across_chunk_boundaries_and_strips_provider_keys() {
        std::env::set_var("YOHAKU_SECRET_BACKEND", "file");
        std::env::set_var("OPENAI_API_KEY", "sk-leak-test-key-999");
        let dir = TempDir::new("yh-bash-sec");
        let paths = SessionPaths::from_root(&dir, "test");
        paths.ensure_dirs().unwrap();
        secrets::set(&dir, "store_api_key", "MyTopSecret#42").unwrap();
        let cmd = if cfg!(windows) {
            r#"if ($env:OPENAI_API_KEY) { exit 2 }; if ($env:YOHAKU_SECRET_STORE_API_KEY -ne 'MyTopSecret#42') { exit 1 }; Write-Output ("ok leaked=" + $env:YOHAKU_SECRET_STORE_API_KEY)"#
        } else {
            r#"test -z "${OPENAI_API_KEY:-}" && test "$YOHAKU_SECRET_STORE_API_KEY" = "MyTopSecret#42" && echo "ok leaked=$YOHAKU_SECRET_STORE_API_KEY""#
        };
        let res = run_call(&paths, None, "call_sec_1", cmd, 10, &Arc::new(AtomicBool::new(false))).unwrap();
        std::env::remove_var("OPENAI_API_KEY");
        assert_eq!(res.exit_code, 0);
        assert!(res.output.contains("ok leaked=[REDACTED]") && !res.output.contains("MyTopSecret#42"));
        let disk_out = fs::read_to_string(run_dir_for(&paths, "call_sec_1").join("stdout")).unwrap();
        assert!(disk_out.contains("[REDACTED]") && !disk_out.contains("MyTopSecret#42"));

        // Direct chunk-boundary redaction test: secret split across 2-byte reads
        let sink_path = dir.join("chunk.log");
        let needles = Arc::new(vec!["SECRET_SPLIT_99".to_owned()]);
        let mut sink = StreamSink::new(&sink_path, needles, 1024 * 1024);
        for b in b"prefix SECRET_SPLIT_99 suffix".chunks(3) { sink.push(b); }
        sink.finish();
        let saved = fs::read_to_string(&sink_path).unwrap();
        assert_eq!(saved, "prefix [REDACTED] suffix");
    }

    #[test]
    fn parallel_calls_keep_independent_run_artifacts() {
        let dir = TempDir::new("yh-bash-par");
        let paths = SessionPaths::from_root(&dir, "par");
        paths.ensure_dirs().unwrap();
        let flag = Arc::new(AtomicBool::new(false));
        let cmd1 = if cfg!(windows) { "Write-Output ('A' * 40000)" } else { "python3 -c 'print(\"A\"*40000)'" };
        let cmd2 = if cfg!(windows) { "Write-Output ('B' * 40000)" } else { "python3 -c 'print(\"B\"*40000)'" };
        let (r1, r2) = thread::scope(|s| {
            let h1 = s.spawn(|| run_call(&paths, None, "c_alpha", cmd1, 10, &flag).unwrap());
            let h2 = s.spawn(|| run_call(&paths, None, "c_beta", cmd2, 10, &flag).unwrap());
            (h1.join().unwrap(), h2.join().unwrap())
        });
        assert_ne!(r1.truncated_log, r2.truncated_log);
        assert!(fs::read_to_string(r1.stdout_path.unwrap()).unwrap().contains(&"A".repeat(100)));
        assert!(fs::read_to_string(r2.stdout_path.unwrap()).unwrap().contains(&"B".repeat(100)));
        assert!(run_dir_for(&paths, "c_alpha").join("meta.json").is_file());
        assert!(run_dir_for(&paths, "c_beta").join("meta.json").is_file());
    }
}
