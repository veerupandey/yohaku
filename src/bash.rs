use crate::{chrome_cdp::ChromeEndpoints, diag, secrets, session::{ceil_char_boundary, env_parse, env_str, floor_char_boundary, now_ms, sanitize_session_id, write_json, SessionPaths}};
use anyhow::{Context, Result};
use serde::Serialize;
use serde_json::json;
use std::{collections::VecDeque, fs::{self, File, OpenOptions}, io::{Read, Write}, path::{Path, PathBuf}, process::{Command, Stdio}, sync::{atomic::{AtomicBool, Ordering}, Arc, Mutex}, thread, time::{Duration, Instant, UNIX_EPOCH}};

#[cfg(unix)]
use std::{os::unix::{io::{AsRawFd, FromRawFd, OwnedFd}, process::{CommandExt, ExitStatusExt}}, sync::{atomic::AtomicUsize, Condvar}};
#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(unix)]
static DETACHED_DRAINERS: AtomicUsize = AtomicUsize::new(0);
#[cfg(unix)]
const MAX_DETACHED_DRAINERS: usize = 16;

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
    #[serde(skip)] pub killed_by_signal: Option<i32>,
}

pub(crate) fn compact_receipts_enabled() -> bool {
    !matches!(env_str("YOHAKU_COMPACT_RECEIPTS").as_deref().map(str::trim).map(str::to_ascii_lowercase).as_deref(), Some("0" | "off" | "false"))
}

impl BashResult {
    fn cancelled(duration_ms: u64) -> Self { Self { exit_code: -1, timed_out: false, cancelled: true, duration_ms, output: String::new(), truncated_log: None, stdout_path: None, stderr_path: None, stdout_bytes: 0, stderr_bytes: 0, bg_process_alive: false, killed_by_signal: None } }

    /// Lossless Marginal Receipt Coding for ALL clean outputs (successes, failures, timeouts, and truncations):
    /// applies terminal quotient pi_tty ONLY to the model-facing view (leaving `self.output` & ATIF verbatim),
    /// skips JSON escaping (saving 25-55% tokens on tracebacks/diffs), and falls back to JSON on unsafe control chars or spoof markers.
    pub fn format_for_model(&self) -> String {
        let paths_safe = [self.truncated_log.as_deref(), self.stdout_path.as_deref(), self.stderr_path.as_deref()]
            .into_iter().flatten().all(|p| !p.contains(['\n', '\r']));
        if paths_safe && compact_receipts_enabled() {
            let cleaned = clean_terminal_preview(&self.output);
            if Self::is_compact_safe(&cleaned) {
                let mut compact = format!("exit={}", self.exit_code);
                if let Some(sig) = self.killed_by_signal.and_then(signal_name) { compact.push_str(" sig="); compact.push_str(sig); }
                if self.timed_out { compact.push_str(" timed_out"); }
                if self.cancelled { compact.push_str(" cancelled"); }
                compact.push_str(&format!(" {}ms stdout={} stderr={}", self.duration_ms, self.stdout_bytes, self.stderr_bytes));
                if let Some(p) = &self.truncated_log { compact.push_str(" log="); compact.push_str(p); }
                if let Some(p) = &self.stdout_path { if self.truncated_log.as_deref() != Some(p.as_str()) { compact.push_str(" stdout_path="); compact.push_str(p); } }
                if let Some(p) = &self.stderr_path { if self.truncated_log.as_deref() != Some(p.as_str()) { compact.push_str(" stderr_path="); compact.push_str(p); } }
                if !cleaned.is_empty() { compact.push('\n'); compact.push_str(&cleaned); }
                return compact;
            }
        }
        self.to_canonical_json()
    }

    pub fn to_canonical_json(&self) -> String { serde_json::to_string(self).unwrap_or_else(|_| self.output.clone()) }

    fn is_compact_safe(output: &str) -> bool {
        let bytes = output.as_bytes();
        if bytes.iter().enumerate().any(|(i, &b)| b == b'\r' && bytes.get(i + 1) != Some(&b'\n')) { return false; }
        if output.chars().any(|c| {
            let u = c as u32;
            (u < 0x20 && !matches!(c, '\n' | '\r' | '\t')) || (0x7f..=0x9f).contains(&u) || matches!(c, '\u{2028}' | '\u{2029}' | '\u{200B}' | '\u{FEFF}')
        }) { return false; }
        !output.lines().any(|l| {
            let t = l.trim_start().as_bytes();
            [b"[meter]".as_slice(), b"[harness", b"[prefetch", b"[epuc]", b"[cdtc]"]
                .iter().any(|p| t.len() >= p.len() && t[..p.len()].eq_ignore_ascii_case(p))
        })
    }
}

fn signal_name(sig: i32) -> Option<&'static str> {
    match sig { 6 => Some("SIGABRT"), 9 => Some("SIGKILL"), 11 => Some("SIGSEGV"), 13 => Some("SIGPIPE"), 15 => Some("SIGTERM"), _ => None }
}

/// Canonical Terminal Quotient pi_tty: 6-state O(n) DFA stripping ANSI CSI/OSC/ESC sequences and
/// folding bare CR progress-bar overwrites on the model-facing view ONLY (ATIF & disk logs stay verbatim).
/// Unterminated OSC sequences abort on newline or after 256 chars so truncated heads never swallow tails.
pub(crate) fn clean_terminal_preview(raw: &str) -> String {
    if !raw.as_bytes().iter().any(|&b| b == 0x1b || b == b'\r') { return raw.to_owned(); }
    #[derive(Clone, Copy)]
    enum St { Text, Esc, Csi(usize), Osc(usize), OscEsc(usize) }
    let (mut st, mut out, mut line_start) = (St::Text, String::with_capacity(raw.len()), 0usize);
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        match st {
            St::Text => match c {
                '\x1b' => st = St::Esc,
                '\r' => {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                        out.push('\n');
                        line_start = out.len();
                    } else {
                        out.truncate(line_start);
                    }
                }
                '\n' => { out.push('\n'); line_start = out.len(); }
                _ => out.push(c),
            },
            St::Esc => match c {
                '[' => st = St::Csi(0),
                ']' => st = St::Osc(0),
                '(' | ')' | '*' | '+' => { let _ = chars.next(); st = St::Text; }
                _ => st = St::Text,
            },
            St::Csi(n) => if c == '\n' { out.push('\n'); line_start = out.len(); st = St::Text; } else if ('@'..='~').contains(&c) || n >= 256 { st = St::Text; } else { st = St::Csi(n + 1); },
            St::Osc(n) => match c {
                '\x07' => st = St::Text,
                '\x1b' => st = St::OscEsc(n + 1),
                '\n' => { out.push('\n'); line_start = out.len(); st = St::Text; }
                _ if n >= 256 => st = St::Text,
                _ => st = St::Osc(n + 1),
            },
            St::OscEsc(n) => st = if c == '\\' { St::Text } else if c == '\n' { out.push('\n'); line_start = out.len(); St::Text } else if n >= 256 { St::Text } else { St::Osc(n + 1) },
        }
    }
    out
}

struct StreamOut {
    file: Option<File>, file_written: usize, file_cap: usize, file_capped: bool, write_failed: bool,
    head: Vec<u8>, tail: VecDeque<u8>, total_bytes: usize,
    diag: Option<diag::DiagBasis>,
}

impl StreamOut {
    fn emit(&mut self, bytes: &[u8]) {
        if bytes.is_empty() { return; }
        self.total_bytes += bytes.len();
        if let Some(f) = self.file.as_mut() {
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
        // Lazy EC-SDM+: skip diagnostic scoring for normal small streams; engage only once stream exceeds preview threshold.
        if let Some(d) = self.diag.as_mut() {
            d.push_bytes(bytes);
        } else if self.total_bytes > STREAM_PREVIEW_HALF {
            let mut d = diag::DiagBasis::default();
            d.push_bytes(&self.head);
            let extra = self.total_bytes - self.head.len();
            d.push_bytes(&bytes[bytes.len().saturating_sub(extra)..]);
            self.diag = Some(d);
        }
    }

    fn ensure_diag_finished(&mut self) -> &diag::DiagBasis {
        let d = self.diag.get_or_insert_with(|| {
            let mut basis = diag::DiagBasis::default();
            basis.push_bytes(&self.head);
            basis
        });
        d.finish();
        d
    }
}

struct StreamSink { out: StreamOut, closed: bool, redactor: secrets::RedactorStream }

impl StreamSink {
    fn new(path: &Path, redactor: Arc<secrets::Redactor>, file_cap: usize) -> Self {
        let (file, write_failed) = match open_private_file(path) { Ok(f) => (Some(f), false), Err(_) => (None, true) };
        Self { out: StreamOut { file, file_written: 0, file_cap, file_capped: false, write_failed, head: Vec::new(), tail: VecDeque::new(), total_bytes: 0, diag: None }, closed: false, redactor: secrets::RedactorStream::new(redactor) }
    }

    fn push(&mut self, chunk: &[u8]) {
        if self.closed { return; }
        let out = &mut self.out;
        self.redactor.push(chunk, &mut |b| out.emit(b));
    }

    fn finish(&mut self) {
        if self.closed { return; }
        let out = &mut self.out;
        self.redactor.finish(&mut |b| out.emit(b));
        if let Some(d) = self.out.diag.as_mut() { d.finish(); }
        if let Some(mut f) = self.out.file.take() { let _ = f.flush(); }
        self.closed = true;
    }

    fn preview_bounded(&self, path: &Path, max_bytes: usize) -> (String, bool) {
        let o = &self.out;
        if o.total_bytes == 0 || max_bytes == 0 { return (String::new(), o.total_bytes > 0); }
        let note = if o.write_failed { "log file write failed".into() }
            else if o.file_capped { format!("first {} bytes saved at {}", o.file_written, path.display()) }
            else { format!("saved at {}", path.display()) };
        if o.total_bytes <= STREAM_PREVIEW_HALF {
            let s = String::from_utf8_lossy(&o.head);
            if s.len() <= max_bytes { return (s.into_owned(), false); }
            return (format_raw_head_tail_bounded(&o.head, &o.head, o.total_bytes, max_bytes, &note), true);
        }
        let tail: Vec<u8> = o.tail.iter().copied().collect();
        let cap = o.head.len() + tail.len();
        if o.total_bytes <= cap {
            let full = [o.head.as_slice(), &tail[cap - o.total_bytes..]].concat();
            let s = String::from_utf8_lossy(&full);
            if s.len() <= max_bytes { return (s.into_owned(), false); }
            return (format_raw_head_tail_bounded(&full, &full, o.total_bytes, max_bytes, &note), true);
        }
        (format_raw_head_tail_bounded(&o.head, &tail, o.total_bytes, max_bytes, &note), true)
    }
}

fn take_lossy_prefix(raw: &[u8], max_utf8: usize) -> (String, usize) {
    let (mut out, mut src) = (String::new(), 0usize);
    for ch in raw.utf8_chunks() {
        let take = floor_char_boundary(ch.valid(), max_utf8.saturating_sub(out.len()));
        out.push_str(&ch.valid()[..take]); src += take;
        if take < ch.valid().len() { break; }
        if !ch.invalid().is_empty() { if out.len() + 3 > max_utf8 { break; } out.push('\u{FFFD}'); src += ch.invalid().len(); }
    }
    (out, src)
}

fn take_lossy_suffix(raw: &[u8], max_utf8: usize) -> (String, usize) {
    let mut toks = Vec::new();
    for ch in raw.utf8_chunks() {
        if !ch.valid().is_empty() { toks.push(Ok(ch.valid())); }
        if !ch.invalid().is_empty() { toks.push(Err(ch.invalid().len())); }
    }
    let (mut kept, mut used, mut src) = (Vec::new(), 0usize, 0usize);
    for tok in toks.into_iter().rev() {
        let rem = max_utf8.saturating_sub(used);
        match tok {
            Ok(v) if v.len() <= rem => { kept.push(v); used += v.len(); src += v.len(); }
            Ok(v) => { let s = &v[ceil_char_boundary(v, v.len().saturating_sub(rem))..]; kept.push(s); src += s.len(); break; }
            Err(n) if 3 <= rem => { kept.push("\u{FFFD}"); used += 3; src += n; }
            Err(_) => break,
        }
    }
    kept.reverse();
    (kept.concat(), src)
}

fn format_raw_head_tail_bounded(head_raw: &[u8], tail_raw: &[u8], total_bytes: usize, max_bytes: usize, note: &str) -> String {
    let probe = format!("\n\n... [truncated {total_bytes} bytes; {note}] ...\n\n");
    let avail = max_bytes.saturating_sub(probe.len());
    if avail < 32 { return take_lossy_prefix(head_raw, max_bytes).0; }
    let (h, sh) = take_lossy_prefix(head_raw, avail / 2);
    let (t, st) = take_lossy_suffix(tail_raw, avail - avail / 2);
    let omitted = total_bytes.saturating_sub(sh.saturating_add(st));
    let out = format!("{h}\n\n... [truncated {omitted} bytes; {note}] ...\n\n{t}");
    if out.len() <= max_bytes { out } else { out[..floor_char_boundary(&out, max_bytes)].to_owned() }
}

fn clamp_utf8_head_tail(s: &str, max_bytes: usize, orig_total: usize, note: &str) -> String {
    if s.len() <= max_bytes { return s.to_owned(); }
    format_raw_head_tail_bounded(s.as_bytes(), s.as_bytes(), orig_total.max(s.len()), max_bytes, note)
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
    run_call_inner(paths, chrome, None, &format!("run-{}-{}", now_ms(), &uuid::Uuid::new_v4().simple().to_string()[..8]), command, timeout_s, cancelled, true)
}

pub fn run_call(paths: &SessionPaths, chrome: Option<&ChromeEndpoints>, call_id: &str, command: &str, timeout_s: u64, cancelled: &Arc<AtomicBool>) -> Result<BashResult> {
    run_call_inner(paths, chrome, None, call_id, command, timeout_s, cancelled, true)
}

pub fn run_call_in_turn(paths: &SessionPaths, chrome: Option<&ChromeEndpoints>, turn_id: Option<&str>, call_id: &str, command: &str, timeout_s: u64, cancelled: &Arc<AtomicBool>) -> Result<BashResult> {
    run_call_inner(paths, chrome, turn_id, call_id, command, timeout_s, cancelled, false)
}

pub fn prune_old_runs_in(runs_dir: &Path) { prune_old_runs(runs_dir, env_parse("YOHAKU_MAX_RUN_DIRS", DEFAULT_MAX_RUN_DIRS)); }

#[allow(clippy::too_many_arguments)]
fn run_call_inner(paths: &SessionPaths, chrome: Option<&ChromeEndpoints>, turn_id: Option<&str>, call_id: &str, command: &str, timeout_s: u64, cancelled: &Arc<AtomicBool>, prune_now: bool) -> Result<BashResult> {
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

    let (resolved_secrets, redactor) = secrets::resolve_with_redactor(&paths.root);
    for (k, v) in &resolved_secrets { cmd.env(secrets::env_var_name(k), v); }
    if let Some(ep) = chrome { cmd.env("YOHAKU_CHROME_CDP_URL", &ep.ws_url).env("YOHAKU_CHROME_HTTP_URL", &ep.http_url); }
    if let Some(bin_dir) = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)) {
        let mut p: Vec<PathBuf> = std::env::var_os("PATH").map(|v| std::env::split_paths(&v).collect()).unwrap_or_default();
        if !p.iter().any(|x| x == &bin_dir) { p.insert(0, bin_dir); if let Ok(j) = std::env::join_paths(p) { cmd.env("PATH", j); } }
    }
    #[cfg(unix)]
    unsafe { cmd.pre_exec(|| { if libc::setpgid(0, 0) != 0 { return Err(std::io::Error::last_os_error()); } Ok(()) }); }
    #[cfg(windows)]
    cmd.creation_flags(0x0000_0200);

    let file_cap = env_parse("YOHAKU_MAX_RUN_LOG_BYTES", DEFAULT_MAX_RUN_LOG_BYTES);
    if cancelled.load(Ordering::Relaxed) { return Ok(BashResult::cancelled(start.elapsed().as_millis() as u64)); }
    #[cfg(unix)]
    let (out_wake, err_wake) = (make_cloexec_pipe().context("create stdout wake pipe")?, make_cloexec_pipe().context("create stderr wake pipe")?);
    let mut child = cmd.spawn().context("spawn shell")?;
    let pid = child.id();
    let (out_sink, err_sink) = (Arc::new(Mutex::new(StreamSink::new(&stdout_file, redactor.clone(), file_cap))), Arc::new(Mutex::new(StreamSink::new(&stderr_file, redactor, file_cap))));
    #[cfg(unix)]
    let (out_r, err_r) = (spawn_reader(child.stdout.take(), out_wake, out_sink.clone()), spawn_reader(child.stderr.take(), err_wake, err_sink.clone()));
    #[cfg(not(unix))]
    let (out_r, err_r) = (spawn_reader(child.stdout.take(), out_sink.clone()), spawn_reader(child.stderr.take(), err_sink.clone()));
    let (mut timed_out, mut was_cancelled) = (false, false);
    let (exit_code, killed_by_signal) = loop {
        if let Some(st) = child.try_wait()? {
            #[cfg(unix)]
            break match st.code() { Some(c) => (c, None), None => { let s = st.signal(); (s.map_or(-1, |n| 128 + n), s) } };
            #[cfg(not(unix))]
            break (st.code().unwrap_or(-1), None);
        }
        if cancelled.load(Ordering::Relaxed) || start.elapsed() >= timeout {
            if cancelled.load(Ordering::Relaxed) { was_cancelled = true; } else { timed_out = true; }
            kill_tree(pid); let _ = child.wait(); break (-1, None);
        }
        thread::sleep(Duration::from_millis(if start.elapsed() < Duration::from_millis(50) { 2 } else { 15 }));
    };
    #[cfg(unix)]
    let bg_process_alive = !timed_out && !was_cancelled && unsafe { libc::kill(-(pid as i32), 0) == 0 };
    #[cfg(not(unix))]
    let bg_process_alive = false;
    let mut readers = [out_r, err_r];
    for r in readers.iter_mut().flatten() { r.signal_cut(); }
    let cut_deadline = Instant::now() + Duration::from_secs(2);
    for r in readers.into_iter().flatten() { r.wait_cut(cut_deadline); }

    let (stdout_bytes, stdout_written, stderr_bytes, stderr_written, output, truncated) =
        render_final_output(&out_sink, &stdout_file, &err_sink, &stderr_file, &run_dir, exit_code, timed_out, was_cancelled);

    let (stdout_path, stderr_path) = ((stdout_written > 0).then(|| stdout_file.display().to_string()), (stderr_written > 0).then(|| stderr_file.display().to_string()));
    let truncated_log = truncated.then(|| stdout_path.clone().or_else(|| stderr_path.clone()).unwrap_or_else(|| run_dir.display().to_string()));
    let duration_ms = start.elapsed().as_millis() as u64;
    let _ = write_json(&run_dir.join("meta.json"), &json!({"turn_id": turn_id, "call_id": call_id, "exit_code": exit_code, "timed_out": timed_out, "cancelled": was_cancelled, "duration_ms": duration_ms, "stdout_bytes": stdout_bytes, "stdout_persisted_bytes": stdout_written, "stderr_bytes": stderr_bytes, "stderr_persisted_bytes": stderr_written, "stdout_path": stdout_path, "stderr_path": stderr_path, "completed_at_ms": now_ms()}), true);
    if prune_now { prune_old_runs_in(&paths.runs); }
    Ok(BashResult { exit_code, timed_out, cancelled: was_cancelled, duration_ms, output, truncated_log, stdout_path: truncated.then_some(stdout_path).flatten(), stderr_path: truncated.then_some(stderr_path).flatten(), stdout_bytes, stderr_bytes, bg_process_alive, killed_by_signal })
}

#[allow(clippy::too_many_arguments)]
fn render_final_output(
    out_sink: &Mutex<StreamSink>, stdout_file: &Path, err_sink: &Mutex<StreamSink>, stderr_file: &Path,
    run_dir: &Path, exit_code: i32, timed_out: bool, cancelled: bool,
) -> (usize, usize, usize, usize, String, bool) {
    let mut os = out_sink.lock().unwrap_or_else(|e| e.into_inner());
    let mut es = err_sink.lock().unwrap_or_else(|e| e.into_inner());
    os.finish();
    es.finish();
    let (ob, ow, eb, ew) = (os.out.total_bytes, os.out.file_written, es.out.total_bytes, es.out.file_written);
    let truncated = ob + eb > MAX_OUTPUT_BYTES;
    if !truncated {
        let (sp, st) = os.preview_bounded(stdout_file, MAX_OUTPUT_BYTES);
        let (ep, et) = es.preview_bounded(stderr_file, MAX_OUTPUT_BYTES);
        let combined = match (sp.is_empty(), ep.is_empty()) {
            (false, false) => format!("{sp}\n[stderr]\n{ep}"), (false, true) => sp,
            (true, false) => format!("[stderr]\n{ep}"), (true, true) => String::new(),
        };
        if !st && !et && combined.len() <= MAX_OUTPUT_BYTES { return (ob, ow, eb, ew, combined, false); }
    }
    // Single final 32 KiB combined budget: water-filling stdout/stderr split + zero-overlap middle-only EC-SDM+.
    let water_fill = |rem: usize| -> (usize, usize) {
        let (o_base, e_base) = (rem * 3 / 5, rem - rem * 3 / 5);
        match (ob > 0, eb > 0) {
            (true, true) => {
                let oc = ob.min(o_base + e_base.saturating_sub(eb));
                let ec = eb.min(rem.saturating_sub(oc));
                (oc.max(512.min(ob)), ec.max(512.min(eb)))
            }
            (true, false) => (rem.min(ob), 0),
            (false, true) => (0, rem.min(eb)),
            (false, false) => (0, 0),
        }
    };
    // Exclude the maximum possible head/tail coverage (with 0-byte diagnostics) so selected blocks never overlap rendered previews.
    let (max_oc, max_ec) = water_fill(MAX_OUTPUT_BYTES.saturating_sub(256));
    let mid_range = |tot: usize, cap: usize| -> (u64, u64) {
        if tot <= cap { (u64::MAX, 0) } else { let half = (cap / 2) as u64; (half, (tot as u64).saturating_sub(half)) }
    };
    let diag_section = diag::merge_diagnostics_for_ranges(
        os.out.ensure_diag_finished(), es.out.ensure_diag_finished(), exit_code, timed_out, cancelled, 12_288,
        mid_range(ob, max_oc), mid_range(eb, max_ec),
    );
    let (out_cap, err_cap) = water_fill(MAX_OUTPUT_BYTES.saturating_sub(diag_section.len() + 256));
    let mut parts = Vec::new();
    if !diag_section.is_empty() { parts.push(format!("[diagnostics]\n{}", diag_section.trim_end())); }
    if ob > 0 { parts.push(os.preview_bounded(stdout_file, out_cap.max(512)).0); }
    if eb > 0 { parts.push(format!("[stderr]\n{}", es.preview_bounded(stderr_file, err_cap.max(512)).0)); }
    let mut combined = parts.join("\n\n");
    if combined.len() > MAX_OUTPUT_BYTES {
        combined = clamp_utf8_head_tail(&combined, MAX_OUTPUT_BYTES, combined.len(), &format!("logs in {}", run_dir.display()));
    }
    (ob, ow, eb, ew, combined, true)
}

fn prune_old_runs(runs_dir: &Path, max_dirs: usize) {
    let Ok(rd) = fs::read_dir(runs_dir) else { return };
    let mut dirs: Vec<_> = rd.filter_map(Result::ok).filter(|e| e.path().is_dir() && e.path().join("meta.json").is_file()).map(|e| (e.metadata().and_then(|m| m.modified()).unwrap_or(UNIX_EPOCH), e.path())).collect();
    if dirs.len() <= max_dirs { return; }
    dirs.sort_by_key(|(t, _)| *t);
    for (_, p) in &dirs[..dirs.len() - max_dirs] { let _ = fs::remove_dir_all(p); }
}

#[cfg(unix)]
struct ReaderHandle { wake_w: Option<OwnedFd>, done: Arc<(Mutex<bool>, Condvar)>, handle: thread::JoinHandle<()> }

#[cfg(unix)]
impl ReaderHandle {
    fn signal_cut(&mut self) {
        if let Some(w) = self.wake_w.take() {
            let b = [1u8; 1];
            let _ = unsafe { libc::write(w.as_raw_fd(), b.as_ptr().cast(), 1) };
            drop(w);
        }
    }

    fn wait_cut(self, deadline: Instant) {
        let (mtx, cv) = &*self.done;
        let mut guard = mtx.lock().unwrap_or_else(|e| e.into_inner());
        while !*guard {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else { break };
            let (g, res) = cv.wait_timeout(guard, rem).unwrap_or_else(|e| e.into_inner());
            guard = g;
            if res.timed_out() { break; }
        }
        drop(guard);
        if self.handle.is_finished() { let _ = self.handle.join(); }
    }
}

#[cfg(unix)]
fn make_cloexec_pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0i32; 2];
    #[cfg(target_os = "linux")]
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 { return Err(std::io::Error::last_os_error()); }
    #[cfg(not(target_os = "linux"))]
    {
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 { return Err(std::io::Error::last_os_error()); }
        for fd in fds {
            if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } != 0 {
                let err = std::io::Error::last_os_error();
                unsafe { libc::close(fds[0]); libc::close(fds[1]); }
                return Err(err);
            }
        }
    }
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

#[cfg(unix)]
fn drain_nonblocking_bounded<R: Read + AsRawFd>(r: &mut R, sink: &Mutex<StreamSink>, chunk: &mut [u8]) {
    let pfd = r.as_raw_fd();
    let old = unsafe { libc::fcntl(pfd, libc::F_GETFL) };
    if old < 0 || unsafe { libc::fcntl(pfd, libc::F_SETFL, old | libc::O_NONBLOCK) } != 0 { return; }
    let mut drained = 0usize;
    while drained < 256 * 1024 {
        match r.read(chunk) {
            Ok(0) => break,
            Ok(n) => { sink.lock().unwrap_or_else(|e| e.into_inner()).push(&chunk[..n]); drained += n; }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    let _ = unsafe { libc::fcntl(pfd, libc::F_SETFL, old) };
}

#[cfg(unix)]
fn spawn_reader<R: Read + AsRawFd + Send + 'static>(pipe: Option<R>, wake: (OwnedFd, OwnedFd), sink: Arc<Mutex<StreamSink>>) -> Option<ReaderHandle> {
    let (mut r, (wake_r, wake_w)) = (pipe?, wake);
    let done = Arc::new((Mutex::new(false), Condvar::new()));
    let done_bg = done.clone();
    let handle = thread::spawn(move || {
        let signal_done = || { *done_bg.0.lock().unwrap_or_else(|e| e.into_inner()) = true; done_bg.1.notify_all(); };
        let ((pfd, wfd), mut chunk, mut cut) = ((r.as_raw_fd(), wake_r.as_raw_fd()), [0u8; 4096], false);
        loop {
            let mut pfds = [libc::pollfd { fd: pfd, events: libc::POLLIN, revents: 0 }, libc::pollfd { fd: wfd, events: libc::POLLIN, revents: 0 }];
            if unsafe { libc::poll(pfds.as_mut_ptr(), 2, -1) } < 0 {
                if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted { continue; }
                break;
            }
            if (pfds[1].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 {
                let mut avail: libc::c_int = 0;
                let ioctl_ok = loop {
                    if unsafe { libc::ioctl(pfd, libc::FIONREAD, &mut avail) } == 0 { break true; }
                    if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted { break false; }
                };
                if ioctl_ok {
                    let mut rem = avail.max(0) as usize;
                    while rem > 0 {
                        let want = rem.min(chunk.len());
                        match r.read(&mut chunk[..want]) {
                            Ok(0) => break,
                            Ok(n) => { sink.lock().unwrap_or_else(|e| e.into_inner()).push(&chunk[..n]); rem = rem.saturating_sub(n); }
                            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                            Err(_) => break,
                        }
                    }
                } else { drain_nonblocking_bounded(&mut r, &sink, &mut chunk); }
                cut = true; signal_done(); break;
            }
            if (pfds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 {
                match r.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => sink.lock().unwrap_or_else(|e| e.into_inner()).push(&chunk[..n]),
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        }
        if !cut { signal_done(); return; }
        if DETACHED_DRAINERS.fetch_add(1, Ordering::Relaxed) < MAX_DETACHED_DRAINERS {
            struct DrainGuard;
            impl Drop for DrainGuard { fn drop(&mut self) { DETACHED_DRAINERS.fetch_sub(1, Ordering::Relaxed); } }
            let _g = DrainGuard;
            loop {
                match r.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(_) => continue,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        } else { DETACHED_DRAINERS.fetch_sub(1, Ordering::Relaxed); }
    });
    Some(ReaderHandle { wake_w: Some(wake_w), done, handle })
}

#[cfg(not(unix))]
struct ReaderHandle(thread::JoinHandle<()>);
#[cfg(not(unix))]
impl ReaderHandle {
    fn signal_cut(&mut self) {}
    fn wait_cut(self, _deadline: Instant) {
        let t0 = Instant::now();
        while !self.0.is_finished() && t0.elapsed() < Duration::from_millis(300) { thread::sleep(Duration::from_millis(2)); }
    }
}
#[cfg(not(unix))]
fn spawn_reader<R: Read + Send + 'static>(pipe: Option<R>, sink: Arc<Mutex<StreamSink>>) -> Option<ReaderHandle> {
    pipe.map(|mut r| ReaderHandle(thread::spawn(move || {
        let mut chunk = [0u8; 4096];
        loop {
            match r.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => sink.lock().unwrap_or_else(|e| e.into_inner()).push(&chunk[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    })))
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
        let (canon, compact) = (res.to_canonical_json(), res.format_for_model());
        assert!(compact.starts_with("exit=0 ") && compact.contains("hello") && crate::memory::estimate_str_tokens(&compact) < crate::memory::estimate_str_tokens(&canon));
        let mut fail_res = res.clone(); fail_res.exit_code = 137; fail_res.killed_by_signal = Some(9);
        assert!(fail_res.format_for_model().starts_with("exit=137 sig=SIGKILL "), "signal-killed failures emit clean integer exit + sig tag");
        let mut exit137_only = res.clone(); exit137_only.exit_code = 137;
        assert!(exit137_only.format_for_model().starts_with("exit=137 ") && !exit137_only.format_for_model().contains("SIGKILL"), "ordinary exit 137 must not be mislabeled SIGKILL");
        assert_eq!(clean_terminal_preview("\x1b[31mFAIL\x1b[0m\r\nload 10%\rload 100%\n"), "FAIL\nload 100%\n");
        // Unterminated OSC before newline must never swallow subsequent lines/tail:
        assert_eq!(clean_terminal_preview("\x1b]0;unterminated\ntail_ok\n"), "\ntail_ok\n");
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

        // Direct chunk-boundary redaction test: secret split across 3-byte reads
        let sink_path = dir.join("chunk.log");
        let red = Arc::new(secrets::Redactor::from_needles(&["SECRET_SPLIT_99".to_owned()]));
        let mut sink = StreamSink::new(&sink_path, red, 1024 * 1024);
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
        assert!(r1.output.len() <= MAX_OUTPUT_BYTES && r2.output.len() <= MAX_OUTPUT_BYTES, "hard 32KiB output cap must hold");

        // Regression P1 #2 & P2: invalid UTF-8 expansion never exceeds MAX_OUTPUT_BYTES and sets truncated=true
        let bad_path = dir.join("bad_utf8.log");
        let mut bad_sink = StreamSink::new(&bad_path, Arc::new(secrets::Redactor::from_needles(&[])), 1024 * 1024);
        bad_sink.push(&vec![0xFFu8; 20_000]);
        bad_sink.finish();
        let (bp, bt) = bad_sink.preview_bounded(&bad_path, MAX_OUTPUT_BYTES);
        assert!(bp.len() <= MAX_OUTPUT_BYTES && bt);
        let omitted: usize = bp.split("[truncated ").nth(1).and_then(|s| s.split(" bytes").next()).unwrap().parse().unwrap();
        assert!(omitted < 20_000 && omitted > 8_000, "omitted must report exact raw source bytes (~9,100), got {omitted}");

        // Wave 2 KCC-B1 test (Unix): background child keeps stdout/stderr open, yet pre-exit output is captured in << 600ms!
        #[cfg(unix)]
        {
            let t0 = Instant::now();
            let res = run_call(&paths, None, "c_kcc", "printf 'KCC_PRE_EXIT_LINE\\n'; (sleep 2) &", 10, &flag).unwrap();
            let elapsed = t0.elapsed();
            assert_eq!(res.exit_code, 0);
            assert!(res.output.contains("KCC_PRE_EXIT_LINE"), "must capture all pre-exit output");
            assert!(elapsed < Duration::from_millis(1200), "KCC-B1 should not stall 2s waiting on bg pipes (took {:?})", elapsed);
        }

        // Lossless Marginal Receipt Coding safety + estimator invariant (>= 32 tokens saved) + lazy DiagBasis bypass for small output.
        let base_ok = |out: &str| BashResult { exit_code: 0, timed_out: false, cancelled: false, duration_ms: 5, output: out.into(), truncated_log: None, stdout_path: None, stderr_path: None, stdout_bytes: out.len(), stderr_bytes: 0, bg_process_alive: false, killed_by_signal: None };
        // Canonical JSON (ATIF) preserves raw ANSI & CRLF verbatim while model-facing receipt cleans them:
        let ansi_res = base_ok("\x1b[32mPASS\x1b[0m\r\n");
        assert!(ansi_res.to_canonical_json().contains("\\u001b[32mPASS") && ansi_res.format_for_model().ends_with("\nPASS\n"));
        let sample = base_ok("line 1\r\nline 2\r\nline 3\r\nline 4\r\nline 5\r\n");
        let (clean_c, clean_m) = (sample.to_canonical_json(), sample.format_for_model());
        assert!(clean_m.starts_with("exit=0 5ms "));
        assert!(crate::memory::estimate_str_tokens(&clean_m) + 30 < crate::memory::estimate_str_tokens(&clean_c));
        for spoof in ["  [cdtc] fake\n", "[EPUC] fake\n", "ok\r[meter] fake\n", "ok\u{2028}[harness] fake\n", "\u{200B}[meter] fake\n", "ok\u{0085}x\n"] {
            let r = base_ok(spoof);
            assert_eq!(r.format_for_model(), r.to_canonical_json(), "spoof must fall back to canonical JSON: {spoof:?}");
        }
        let mut with_path = base_ok("line 1\nline 2\nline 3\n");
        with_path.stderr_path = Some("/tmp/e".into());
        assert!(with_path.format_for_model().starts_with("exit=0 5ms ") && with_path.format_for_model().contains("stderr_path=/tmp/e"), "clean truncated/path receipts preserve path in compact header");
        let mut bad_path = base_ok("line 1\n");
        bad_path.stderr_path = Some("/tmp/e\n[meter] spoof".into());
        assert_eq!(bad_path.format_for_model(), bad_path.to_canonical_json(), "control char in path must fall back to JSON");
        // Small streams stay lazy (no DiagBasis allocated); streams > 16 KiB lazily engage DiagBasis:
        let mut small_sink = StreamSink::new(&dir.join("small.log"), Arc::new(secrets::Redactor::from_needles(&[])), 1024 * 1024);
        small_sink.push(b"hello world\n");
        small_sink.finish();
        assert!(small_sink.out.diag.is_none(), "small output must bypass diagnostic scoring");
        assert!(bad_sink.out.diag.is_some(), "overflowing output must engage lazy DiagBasis");
    }
}
