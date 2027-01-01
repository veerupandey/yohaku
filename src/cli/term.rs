//! Unified terminal craft (余白): capabilities, width clipping, error hints, signal-safe
//! static-slot Ctrl-C interrupts (D14), wakeable progress painter (D11), and feature-gated
//! `rustyline` editor with unified `"""` multiline + `/compose`.

use crate::{daemon::{self, DaemonInfo}, session::env_str};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::{
    fs, io::{self, BufRead, IsTerminal, Write}, path::{Path, PathBuf}, process::Command,
    sync::{atomic::{AtomicBool, Ordering}, mpsc::{self, RecvTimeoutError, SyncSender}, Arc, OnceLock},
    thread::{self, JoinHandle}, time::{Duration, Instant},
};
use unicode_width::UnicodeWidthChar;

#[cfg(unix)]
use std::sync::atomic::AtomicUsize;

// ---- Capabilities, Styling & Actionable Hints ----

#[derive(Clone, Copy, Debug)]
pub struct TerminalCaps { pub interactive: bool, pub progress: bool, pub color: bool, pub columns: usize }

impl TerminalCaps {
    pub fn detect(as_json: bool, detach: bool) -> Self {
        let dumb = env_str("TERM").is_some_and(|t| t.trim().eq_ignore_ascii_case("dumb"));
        let interactive = !as_json && !detach && io::stdin().is_terminal() && io::stdout().is_terminal();
        let progress = interactive && !dumb && io::stderr().is_terminal();
        let color = progress && std::env::var_os("NO_COLOR").is_none();
        Self { interactive, progress, color, columns: detect_columns() }
    }
    fn paint(&self, code: &str, s: &str) -> String { if self.color { format!("\x1b[{code}m{s}\x1b[0m") } else { s.to_owned() } }
    pub fn dim(&self, s: &str) -> String { self.paint("2", s) }
    pub fn bold(&self, s: &str) -> String { self.paint("1", s) }
    pub fn yellow(&self, s: &str) -> String { self.paint("33", s) }
}

fn display_width(s: &str) -> usize { s.chars().map(|c| c.width().unwrap_or(0)).sum() }

fn detect_columns() -> usize {
    #[cfg(unix)]
    unsafe {
        let mut ws: libc::winsize = std::mem::zeroed();
        for fd in [libc::STDERR_FILENO, libc::STDOUT_FILENO] {
            if libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) == 0 && ws.ws_col > 0 { return (ws.ws_col as usize).clamp(20, 300); }
        }
    }
    env_str("COLUMNS").and_then(|c| c.parse::<usize>().ok()).map_or(80, |c| c.clamp(20, 300))
}

pub fn clip_width(s: &str, max_cols: usize) -> String {
    if max_cols == 0 { return String::new(); }
    if display_width(s) <= max_cols { return s.to_owned(); }
    let (mut out, mut w, lim) = (String::new(), 0usize, max_cols.saturating_sub(1));
    for ch in s.chars() {
        let cw = ch.width().unwrap_or(0);
        if w + cw > lim { break; }
        out.push(ch); w += cw;
    }
    out.push('…'); out
}

fn sanitize_meta(s: &str) -> String { s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect::<String>().trim().to_owned() }

pub fn indent_block(s: &str) -> String {
    s.lines().map(|l| if l.is_empty() { String::new() } else if l.starts_with("  ") { l.to_owned() } else { format!("  {l}") }).collect::<Vec<_>>().join("\n")
}

pub fn format_banner(caps: &TerminalCaps, model: &str, mode: &str, session: &str, workspace: Option<&Path>) -> String {
    let parts = if let Some(ws) = workspace {
        vec![sanitize_meta(&crate::setup::compact_path(ws)), sanitize_meta(session), sanitize_meta(model), mode.to_owned()]
    } else {
        vec![sanitize_meta(model), sanitize_meta(session), mode.to_owned()]
    };
    let meta = clip_width(&parts.join(" · "), caps.columns.saturating_sub(12));
    format!("  {}   {}", caps.bold("yohaku"), caps.dim(&meta))
}

/// Atomically claims `.cli-hint-v1` once per state directory; invokes `is_tg_paired` ONLY on first claim.
pub fn maybe_first_reply_hint(state_dir: &Path, caps: &TerminalCaps, used_model: bool, used_help: bool, is_tg_paired: impl FnOnce() -> bool) -> Option<String> {
    if !caps.interactive { return None; }
    let marker = state_dir.join(".cli-hint-v1");
    let mut f = fs::OpenOptions::new().write(true).create_new(true).open(&marker).ok()?;
    let _ = f.write_all(b"1\n");
    let mut parts = Vec::new();
    if !is_tg_paired() { parts.push("/telegram to chat from your phone"); }
    if !used_model { parts.push("/model to switch models"); }
    if !used_help { parts.push("/help for commands"); }
    if parts.is_empty() { return None; }
    let tip = format!("  Tip: {}", parts.join(" · "));
    Some(caps.dim(&clip_width(&tip, caps.columns.saturating_sub(1))))
}

// ---- Lightweight TTY Markdown & Word-Aware Reply Renderer (Zero Caging) ----

fn strip_ansi(s: &str) -> std::borrow::Cow<'_, str> {
    if !s.contains('\x1b') { return std::borrow::Cow::Borrowed(s); }
    let (mut out, bytes, mut i) = (String::with_capacity(s.len()), s.as_bytes(), 0usize);
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            i += 1;
            if i < bytes.len() && bytes[i] == b'[' {
                i += 1;
                while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) { i += 1; }
                if i < bytes.len() { i += 1; }
            } else if i < bytes.len() && bytes[i] == b']' {
                i += 1;
                while i < bytes.len() && bytes[i] != 0x07 && !(bytes[i] == 0x1b && bytes.get(i + 1) == Some(&b'\\')) { i += 1; }
                if i < bytes.len() { i += if bytes[i] == 0x1b { 2 } else { 1 }; }
            } else if i < bytes.len() {
                i += s[i..].chars().next().map_or(1, char::len_utf8);
            }
        } else {
            let ch = s[i..].chars().next().unwrap();
            out.push(ch); i += ch.len_utf8();
        }
    }
    std::borrow::Cow::Owned(out)
}

fn tokenize_inline(s: &str, color: bool) -> Vec<(String, &'static str, bool)> {
    let (mut out, b, mut i, mut plain) = (Vec::new(), s.as_bytes(), 0usize, String::new());
    while i < b.len() {
        if b[i] == b'`' {
            if let Some(rel) = s[i + 1..].find('`').filter(|&r| r > 0) {
                if !plain.is_empty() { out.push((std::mem::take(&mut plain), "", false)); }
                let inner = &s[i + 1..i + 1 + rel];
                out.push((if color { inner.to_owned() } else { format!("`{inner}`") }, if color { "\x1b[36m" } else { "" }, true));
                i += 2 + rel; continue;
            }
        } else if b[i..].starts_with(b"**") {
            let prev_ok = i == 0 || !matches!(b[i - 1], b'/' | b'*');
            let next_ok = s[i + 2..].chars().next().is_some_and(|c| !c.is_whitespace() && !matches!(c, '/' | '*'));
            if prev_ok && next_ok {
                if let Some(rel) = s[i + 2..].find("**").filter(|&r| {
                    r > 0
                        && s[i + 2..i + 2 + r].chars().next_back().is_some_and(|c| !c.is_whitespace() && !matches!(c, '/' | '*'))
                        && b.get(i + 4 + r) != Some(&b'/')
                }) {
                    if !plain.is_empty() { out.push((std::mem::take(&mut plain), "", false)); }
                    out.push((s[i + 2..i + 2 + rel].to_owned(), if color { "\x1b[1m" } else { "" }, false));
                    i += 4 + rel; continue;
                }
            }
        }
        let ch = s[i..].chars().next().unwrap();
        plain.push(ch); i += ch.len_utf8();
    }
    if !plain.is_empty() { out.push((plain, "", false)); }
    out
}

fn wrap_styled(segs: &[(String, &str, bool)], fp: &str, cp: &str, pfx_w: usize, max_cols: usize, color: bool) -> Vec<String> {
    let (avail, mut lines, mut line, mut w, mut any) = (max_cols.saturating_sub(pfx_w).max(16), Vec::new(), fp.to_owned(), 0usize, false);
    let (mut word_buf, mut word_w) = (String::new(), 0usize);
    let flush = |lines: &mut Vec<String>, line: &mut String, w: &mut usize, any: &mut bool, wb: &mut String, ww: &mut usize| {
        if *ww == 0 && wb.is_empty() { return; }
        if *w > 0 && *w + 1 + *ww > avail { lines.push(std::mem::replace(line, cp.to_owned())); *w = 0; }
        if *w > 0 { line.push(' '); *w += 1; }
        line.push_str(wb); *w += *ww; *any = true;
        wb.clear(); *ww = 0;
    };
    let push_styled = |wb: &mut String, ww: &mut usize, txt: &str, ansi: &str| {
        *ww += display_width(txt);
        if color && !ansi.is_empty() { wb.push_str(ansi); wb.push_str(txt); wb.push_str("\x1b[0m"); } else { wb.push_str(txt); }
    };
    for (txt, ansi, atomic) in segs {
        if *atomic { push_styled(&mut word_buf, &mut word_w, txt, ansi); continue; }
        let mut start = None;
        for (idx, ch) in txt.char_indices() {
            if ch.is_whitespace() {
                if let Some(s0) = start.take() { push_styled(&mut word_buf, &mut word_w, &txt[s0..idx], ansi); }
                flush(&mut lines, &mut line, &mut w, &mut any, &mut word_buf, &mut word_w);
            } else if start.is_none() { start = Some(idx); }
        }
        if let Some(s0) = start { push_styled(&mut word_buf, &mut word_w, &txt[s0..], ansi); }
    }
    flush(&mut lines, &mut line, &mut w, &mut any, &mut word_buf, &mut word_w);
    if !any { return vec![fp.trim_end().to_owned()]; }
    lines.push(line); lines
}

/// Renders assistant prose cleanly on interactive TTYs (returns input verbatim for pipes / non-TTY).
pub fn render_reply(text: &str, caps: &TerminalCaps) -> String {
    if !caps.interactive { return text.to_owned(); }
    let clean = strip_ansi(text);
    let (max_cols, mut out, mut in_fence) = (caps.columns.clamp(40, 96), Vec::new(), false);
    for line in clean.lines() {
        let t = line.trim();
        if t.starts_with("```") { in_fence = !in_fence; out.push(format!("  {}", caps.dim(line))); continue; }
        if in_fence || t.starts_with('|') { out.push(format!("  {line}")); continue; }
        if t.is_empty() { out.push(String::new()); continue; }
        if let Some(rest) = t.strip_prefix('#').map(|r| r.trim_start_matches('#')).and_then(|r| r.strip_prefix(' ')) {
            out.extend(wrap_styled(&[(rest.trim().replace("**", ""), "\x1b[1m", false)], "  ", "  ", 2, max_cols, caps.color)); continue;
        }
        if let Some(rest) = t.strip_prefix("> ") {
            let pfx = format!("  {} ", caps.dim("│"));
            out.extend(wrap_styled(&tokenize_inline(rest, caps.color), &pfx, &pfx, 4, max_cols, caps.color)); continue;
        }
        let lead = line.bytes().take_while(|&b| b == b' ').count().min(6);
        let (ind, after) = (" ".repeat(lead), &line[lead..]);
        if let Some(rest) = after.strip_prefix("- ").or_else(|| after.strip_prefix("* ")) {
            out.extend(wrap_styled(&tokenize_inline(rest, caps.color), &format!("  {ind}- "), &format!("  {ind}  "), 4 + lead, max_cols, caps.color));
        } else if let Some((n, rest)) = after.split_once(". ").filter(|(n, _)| (1..=3).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_digit())) {
            out.extend(wrap_styled(&tokenize_inline(rest, caps.color), &format!("  {ind}{n}. "), &format!("  {ind}{}", " ".repeat(n.len() + 2)), 4 + lead + n.len(), max_cols, caps.color));
        } else {
            out.extend(wrap_styled(&tokenize_inline(t, caps.color), "  ", "  ", 2, max_cols, caps.color));
        }
    }
    out.join("\n")
}

const ERROR_HINTS: &[(&[&str], &str)] = &[
    (&["401", "403", "unauthorized", "invalid api key", "authentication"], "Check your API key with `/model add` or `yohaku setup --only model`."),
    (&["429", "rate limit", "quota", "insufficient_quota", "402"], "Wait a moment, top up credits, or switch with `/model <profile>`."),
    (&["connection refused", "failed to connect", "dns", "timed out"], "Verify your endpoint URL and network, or check with `/doctor`."),
    (&["not found", "does not exist", "unknown model"], "Check available models with `/model` or switch via `/model <name>`."),
    (&["auth.json"], "Run `codex login` and retry."),
    (&["spawn agy"], "Install `agy` on PATH and run `agy login`."),
];

pub fn actionable_error_hint(err: &str) -> Option<&'static str> {
    let low = err.to_ascii_lowercase();
    ERROR_HINTS.iter().find(|(needles, _)| needles.iter().any(|n| low.contains(n))).map(|&(_, h)| h)
}

// ---- Signal-Safe Static-Slot Per-Turn Ctrl-C Interrupt Guard (D14, zero UAF, zero Arc) ----

const SLOTS: usize = 4;
static CANCEL_SLOTS: [OnceLock<Arc<AtomicBool>>; SLOTS] = [OnceLock::new(), OnceLock::new(), OnceLock::new(), OnceLock::new()];
#[cfg(unix)]
static NEXT_SLOT: AtomicUsize = AtomicUsize::new(0);
#[cfg(unix)]
static ACTIVE_SLOT: AtomicUsize = AtomicUsize::new(usize::MAX);

fn slot_arc(i: usize) -> &'static Arc<AtomicBool> { CANCEL_SLOTS[i].get_or_init(|| Arc::new(AtomicBool::new(false))) }

#[cfg(unix)]
extern "C" fn on_turn_signal(sig: libc::c_int) {
    let idx = ACTIVE_SLOT.load(Ordering::Acquire);
    if idx >= SLOTS || CANCEL_SLOTS[idx].get().is_none_or(|f| f.swap(true, Ordering::AcqRel)) {
        unsafe { libc::signal(sig, libc::SIG_DFL); libc::raise(sig); }
    }
}

#[cfg(unix)]
unsafe fn install_sigaction(sig: libc::c_int, handler: extern "C" fn(libc::c_int)) -> libc::sigaction {
    let (mut act, mut prev): (libc::sigaction, libc::sigaction) = (std::mem::zeroed(), std::mem::zeroed());
    act.sa_sigaction = handler as *const () as usize;
    act.sa_flags = 0; // No SA_RESTART so blocking syscalls wake promptly on Ctrl-C.
    libc::sigemptyset(&mut act.sa_mask);
    libc::sigaction(sig, &act, &mut prev);
    prev
}

pub struct TurnInterrupt {
    slot: usize,
    #[cfg(unix)] prev_int: libc::sigaction,
    #[cfg(unix)] prev_term: libc::sigaction,
}

impl TurnInterrupt {
    pub fn attach() -> Self {
        #[cfg(unix)]
        {
            let slot = NEXT_SLOT.fetch_add(1, Ordering::Relaxed) % SLOTS;
            slot_arc(slot).store(false, Ordering::Release);
            ACTIVE_SLOT.store(slot, Ordering::Release);
            let (prev_int, prev_term) = unsafe { (install_sigaction(libc::SIGINT, on_turn_signal), install_sigaction(libc::SIGTERM, on_turn_signal)) };
            Self { slot, prev_int, prev_term }
        }
        #[cfg(not(unix))]
        { slot_arc(0).store(false, Ordering::Release); Self { slot: 0 } }
    }
    pub fn flag(&self) -> &'static Arc<AtomicBool> { slot_arc(self.slot) }
    pub fn is_cancelled(&self) -> bool { self.flag().load(Ordering::Acquire) }
}

impl Drop for TurnInterrupt {
    fn drop(&mut self) {
        #[cfg(unix)]
        unsafe {
            ACTIVE_SLOT.store(usize::MAX, Ordering::Release);
            libc::sigaction(libc::SIGINT, &self.prev_int, std::ptr::null_mut());
            libc::sigaction(libc::SIGTERM, &self.prev_term, std::ptr::null_mut());
        }
    }
}

// ---- Wakeable Single-Row Progress Painter (D11: 0 ms teardown, cached DaemonInfo) ----

#[derive(Default)]
struct PaintState { queued: Option<usize>, round: Option<u64>, done: Option<usize>, total: Option<usize>, label: Option<String>, tools: bool }

pub struct ProgressPainter { tx: Option<SyncSender<String>>, handle: Option<JoinHandle<()>> }

impl ProgressPainter {
    pub fn start(mut caps: TerminalCaps, cancel: &'static Arc<AtomicBool>, daemon_poll: Option<(PathBuf, String)>) -> Self {
        if !caps.progress { return Self { tx: None, handle: None }; }
        caps.columns = detect_columns();
        let (tx, rx) = mpsc::sync_channel::<String>(16);
        let handle = thread::spawn(move || {
            let cached_info: Option<DaemonInfo> = daemon_poll.as_ref().and_then(|(sd, _)| daemon::load_daemon_info(sd).ok());
            let (start, mut st, mut last, mut last_poll) = (Instant::now(), PaintState::default(), String::new(), Instant::now() - Duration::from_secs(1));
            loop {
                let (el, stopping) = (start.elapsed(), cancel.load(Ordering::Acquire));
                let wait = if stopping { Duration::from_millis(120) }
                    else if el < Duration::from_millis(300) { Duration::from_millis(300).saturating_sub(el).max(Duration::from_millis(25)) }
                    else if st.tools || el < Duration::from_secs(3) { Duration::from_millis(220) }
                    else if el < Duration::from_secs(15) { Duration::from_millis(450) } else { Duration::from_millis(900) };
                match rx.recv_timeout(wait) {
                    Ok(ev) => apply_local_event(&mut st, &ev),
                    Err(RecvTimeoutError::Disconnected) => break,
                    Err(RecvTimeoutError::Timeout) => {}
                }
                let stopping = cancel.load(Ordering::Acquire);
                if !stopping {
                    if let (Some(ref info), Some((_, ref rid))) = (&cached_info, &daemon_poll) {
                        let gap = if st.tools { Duration::from_millis(220) } else { Duration::from_millis(450) };
                        if start.elapsed() >= Duration::from_millis(250) && last_poll.elapsed() >= gap {
                            last_poll = Instant::now();
                            if let Ok(v) = daemon::call_addr_with_timeout(info.port, &info.token, &json!({"action": "turn_progress", "request_id": rid}), Some(Duration::from_millis(180))) {
                                apply_progress(&mut st, &v);
                            }
                        }
                    }
                }
                let now_el = start.elapsed();
                if !stopping && now_el < Duration::from_millis(300) { continue; }
                let line = format_status(&st, stopping, now_el, caps.columns.saturating_sub(1));
                if line != last {
                    if write!(io::stderr(), "\r\x1b[2K{}", caps.dim(&line)).and_then(|()| io::stderr().flush()).is_err() { break; }
                    last = line;
                }
            }
            if !last.is_empty() { let _ = write!(io::stderr(), "\r\x1b[2K").and_then(|()| io::stderr().flush()); }
        });
        Self { tx: Some(tx), handle: Some(handle) }
    }
    pub fn push(&self, ev: &str) { if let Some(ref tx) = self.tx { let _ = tx.try_send(ev.to_owned()); } }
}

impl Drop for ProgressPainter {
    fn drop(&mut self) { drop(self.tx.take()); if let Some(h) = self.handle.take() { let _ = h.join(); } }
}

fn apply_local_event(st: &mut PaintState, raw: &str) {
    let c = sanitize_meta(raw.trim());
    if c.is_empty() || c.eq_ignore_ascii_case("done") { return; }
    let low = c.to_ascii_lowercase();
    if low.starts_with("thinking") {
        st.tools = false; st.total = None; st.done = None; st.label = None;
    } else if let Some(rest) = low.strip_prefix("running ") {
        let n = rest.split_whitespace().next().and_then(|w| w.parse::<usize>().ok());
        st.tools = true;
        if let Some(cnt) = n.filter(|&k| k > 0) { st.total = Some(cnt); st.done = Some(0); st.label = None; }
        else { st.label = Some(c); }
    } else {
        st.tools = c.starts_with("agy:");
        st.label = Some(c);
    }
}

fn apply_progress(st: &mut PaintState, v: &Value) {
    match v["phase"].as_str() {
        Some("queued") => { st.queued = Some(v["ahead"].as_u64().unwrap_or(1) as usize); }
        Some("running") => {
            st.queued = None; st.round = v["round"].as_u64();
            st.total = v["total"].as_u64().map(|n| n as usize); st.done = v["completed"].as_u64().map(|n| n as usize);
            let ev = v["last_event"].as_str().map(sanitize_meta);
            st.label = ev.filter(|s| {
                let low = s.to_ascii_lowercase();
                !low.starts_with("thinking") && !low.contains("tool call") && !low.eq_ignore_ascii_case("done")
            });
            st.tools = st.total.is_some_and(|t| t > 0) || st.label.as_deref().is_some_and(|s| s.starts_with("agy:"));
        }
        _ => {}
    }
}

fn format_status(st: &PaintState, stopping: bool, elapsed: Duration, cols: usize) -> String {
    let s = elapsed.as_secs();
    let el = if s >= 60 { format!("{}:{:02}", s / 60, s % 60) } else { format!("{s}s") };
    let rnd = st.round.filter(|&r| r > 1 && cols >= 44).map_or_else(String::new, |r| format!(" · r{r}"));
    let hint = if s >= 3 && cols >= 52 { " · Ctrl-C to stop" } else { "" };
    let raw = if stopping { format!("  Stopping… · {el}") }
        else if let Some(n) = st.queued { format!("  Waiting ({n} ahead) · {el}{hint}") }
        else if let Some(t) = st.total.filter(|&t| t > 0) {
            let d = st.done.unwrap_or(0);
            if cols < 28 { format!("  Tools {d}/{t} · {el}") }
            else if t == 1 { format!("  Running tool{rnd} · {el}{hint}") }
            else if d == 0 { format!("  Running {t} tools{rnd} · {el}{hint}") }
            else { format!("  Running {t} tools ({d} done){rnd} · {el}{hint}") }
        } else if let Some(ref lbl) = st.label { if s >= 1 { format!("  {lbl}{rnd} · {el}{hint}") } else { format!("  {lbl}") } }
        else if s < 1 { "  Thinking…".into() }
        else { format!("  Thinking{rnd} · {el}{hint}") };
    clip_width(&raw, cols)
}

// ---- Unified Reader (feature-gated rustyline + shared `"""` multiline + `/compose`) ----

#[derive(Debug, Clone, Eq, PartialEq)]
pub enum InputEvent { Submitted { text: String, literal: bool }, Interrupted, Eof }

#[cfg(any(feature = "line-editor", test))]
fn history_safe(line: &str) -> bool { crate::session::is_secret_safe(line) }

#[cfg(test)]
pub fn clean_history_seed(paths: &crate::session::SessionPaths) -> Vec<String> {
    let mut out = crate::session::peek_history(&paths.history).prompts;
    out.reverse(); out
}

#[cfg(any(feature = "line-editor", test))]
fn is_incomplete_triple_quote(s: &str) -> bool {
    let mut lines = s.split('\n');
    lines.next().is_some_and(|first| first.trim() == "\"\"\"") && lines.next_back().is_none_or(|l| l.trim() != "\"\"\"")
}

fn unwrap_triple_quote(s: &str) -> Option<String> {
    let norm = s.replace("\r\n", "\n");
    let lines: Vec<&str> = norm.split('\n').collect();
    (lines.len() >= 2 && lines[0].trim() == "\"\"\"" && lines[lines.len() - 1].trim() == "\"\"\"")
        .then(|| lines[1..lines.len() - 1].join("\n"))
}

#[cfg(feature = "line-editor")]
mod rl {
    use super::*;
    use crate::{commands::{self, Surface}, model, session};
    use rustyline::{completion::{Completer, Pair}, error::ReadlineError, highlight::Highlighter, hint::Hinter, history::{History, MemHistory}, validate::{ValidationContext, ValidationResult, Validator}, Config, Context as RlCtx, Editor, Helper};
    use std::cell::RefCell;
    const EFFORTS: &[&str] = &["none", "minimal", "low", "medium", "high", "xhigh", "max", "default"];

    /// Lazy completion cache: zero filesystem scans at REPL startup until Tab is pressed.
    pub struct RlHelper { state_dir: PathBuf, providers_dir: PathBuf, color: bool, profiles: RefCell<Option<Vec<String>>>, sessions: RefCell<Option<Vec<String>>> }
    impl RlHelper {
        pub fn new(sd: &Path, pd: &Path, color: bool) -> Self { Self { state_dir: sd.to_path_buf(), providers_dir: pd.to_path_buf(), color, profiles: RefCell::new(None), sessions: RefCell::new(None) } }
        fn with_profiles<R>(&self, f: impl FnOnce(&[String]) -> R) -> R {
            let mut slot = self.profiles.borrow_mut();
            let v = slot.get_or_insert_with(|| model::summarize_provider_profiles(&self.providers_dir).into_iter().map(|(n, _)| n).collect());
            f(v)
        }
        fn with_sessions<R>(&self, f: impl FnOnce(&[String]) -> R) -> R {
            let mut slot = self.sessions.borrow_mut();
            let v = slot.get_or_insert_with(|| session::list_sessions(&self.state_dir).unwrap_or_default());
            f(v)
        }
    }
    impl Helper for RlHelper {}
    impl Highlighter for RlHelper {
        fn highlight_prompt<'b, 's: 'b, 'p: 'b>(&'s self, prompt: &'p str, _: bool) -> std::borrow::Cow<'b, str> {
            if self.color && prompt == "› " { std::borrow::Cow::Owned("\x1b[36m› \x1b[0m".into()) } else { std::borrow::Cow::Borrowed(prompt) }
        }
    }
    impl Validator for RlHelper {
        fn validate(&self, ctx: &mut ValidationContext) -> rustyline::Result<ValidationResult> {
            Ok(if is_incomplete_triple_quote(ctx.input()) { ValidationResult::Incomplete } else { ValidationResult::Valid(None) })
        }
    }
    impl Hinter for RlHelper {
        type Hint = String;
        fn hint(&self, line: &str, pos: usize, _: &RlCtx<'_>) -> Option<String> {
            if pos != line.len() || !line.starts_with('/') || line.contains(char::is_whitespace) || line.len() < 2 { return None; }
            commands::complete(&line[1..], Surface::Cli).first()?.strip_prefix(&line[1..].to_ascii_lowercase()).map(str::to_owned)
        }
    }
    impl Completer for RlHelper {
        type Candidate = Pair;
        fn complete(&self, line: &str, pos: usize, _: &RlCtx<'_>) -> rustyline::Result<(usize, Vec<Pair>)> {
            let up = &line[..pos];
            if !up.starts_with('/') { return Ok((pos, Vec::new())); }
            let pair = |s: String| Pair { display: s.clone(), replacement: s };
            if !up.contains(char::is_whitespace) { return Ok((0, commands::complete(up, Surface::Cli).into_iter().map(|n| pair(format!("/{n}"))).collect())); }
            if let Some(rest) = up.strip_prefix("/model ") {
                let start = up.rfind(char::is_whitespace).map_or(up.len(), |i| i + up[i..].chars().next().map_or(1, char::len_utf8));
                let tok = &up[start..];
                if let Some(ep) = tok.strip_prefix('@') { return Ok((start, EFFORTS.iter().filter(|e| e.starts_with(&ep.to_ascii_lowercase())).map(|e| pair(format!("@{e}"))).collect())); }
                if !rest.contains(char::is_whitespace) {
                    let low = tok.to_ascii_lowercase();
                    let mut out: Vec<_> = self.with_profiles(|ps| ps.iter().filter(|p| p.to_ascii_lowercase().starts_with(&low)).cloned().map(pair).collect());
                    for sub in ["list", "add", "rm", "default"] { if sub.starts_with(&low) { out.push(pair(sub.into())); } }
                    return Ok((start, out));
                }
            }
            if let Some((pfx_len, rest)) = up.strip_prefix("/use ").map(|r| (5, r)).or_else(|| up.strip_prefix("/resume ").map(|r| (8, r))) {
                if !rest.contains(char::is_whitespace) {
                    let low = rest.to_ascii_lowercase();
                    return Ok((pfx_len, self.with_sessions(|ss| ss.iter().filter(|s| s.to_ascii_lowercase().starts_with(&low)).cloned().map(pair).collect())));
                }
            }
            Ok((pos, Vec::new()))
        }
    }

    pub type RlEditor = Editor<RlHelper, MemHistory>;
    pub fn build_editor(sd: &Path, pd: &Path, color: bool) -> Result<RlEditor> {
        let cfg = Config::builder().max_history_size(200)?.auto_add_history(false).bracketed_paste(true).build();
        let hist = MemHistory::with_config(&cfg);
        let mut ed = Editor::with_history(cfg, hist)?;
        ed.set_helper(Some(RlHelper::new(sd, pd, color)));
        Ok(ed)
    }
    pub fn raw_line(ed: &mut RlEditor, prompt: &str, record_hist: bool) -> Result<InputEvent> {
        match ed.readline(prompt) {
            Ok(line) => { let lit = line.contains('\n'); if record_hist && !lit && history_safe(&line) { let _ = ed.add_history_entry(line.trim()); } Ok(InputEvent::Submitted { text: line, literal: lit }) }
            Err(ReadlineError::Interrupted) => Ok(InputEvent::Interrupted),
            Err(ReadlineError::Eof) => Ok(InputEvent::Eof),
            Err(e) => Err(e.into()),
        }
    }
    pub fn seed_rev(ed: &mut RlEditor, prompts_newest_first: &[String]) {
        let _ = ed.history_mut().clear();
        for e in prompts_newest_first.iter().rev() { if history_safe(e) { let _ = ed.history_mut().add(e); } }
    }
}

pub struct Reader {
    interactive: bool,
    color: bool,
    #[cfg(feature = "line-editor")] editor: Option<rl::RlEditor>,
}

impl Reader {
    pub fn new(interactive: bool, color: bool, state_dir: &Path, providers_dir: &Path) -> Self {
        #[cfg(feature = "line-editor")]
        let editor = interactive.then(|| rl::build_editor(state_dir, providers_dir, color).ok()).flatten();
        #[cfg(not(feature = "line-editor"))]
        let _ = (state_dir, providers_dir);
        Self { interactive, color, #[cfg(feature = "line-editor")] editor }
    }
    pub fn has_editor(&self) -> bool {
        #[cfg(feature = "line-editor")] { self.editor.is_some() }
        #[cfg(not(feature = "line-editor"))] { false }
    }
    pub fn refresh(&mut self, state_dir: &Path, providers_dir: &Path) {
        #[cfg(feature = "line-editor")]
        if let Some(ed) = self.editor.as_mut() { ed.set_helper(Some(rl::RlHelper::new(state_dir, providers_dir, self.color))); }
        #[cfg(not(feature = "line-editor"))]
        let _ = (state_dir, providers_dir, self.color);
    }
    pub fn seed_from_peek(&mut self, peek: &crate::session::HistoryPeek) {
        #[cfg(feature = "line-editor")]
        if let Some(ed) = self.editor.as_mut() { rl::seed_rev(ed, &peek.prompts); }
        #[cfg(not(feature = "line-editor"))]
        let _ = peek;
    }
    fn raw_line(&mut self, prompt: &str, record_hist: bool) -> Result<InputEvent> {
        #[cfg(feature = "line-editor")]
        if let Some(ed) = self.editor.as_mut() { return rl::raw_line(ed, prompt, record_hist); }
        let _ = record_hist;
        let (stdin, mut stdout, mut line) = (io::stdin(), io::stdout(), String::new());
        if self.interactive { print!("{prompt}"); stdout.flush()?; }
        if stdin.lock().read_line(&mut line)? == 0 { return Ok(InputEvent::Eof); }
        Ok(InputEvent::Submitted { text: line.trim_end_matches(['\r', '\n']).to_owned(), literal: false })
    }
    /// Unified read with `"""` multi-line block support across BOTH `rustyline` (single-session `Validator`, zero `TCSAFLUSH` loss) and plain fallback (C5).
    pub fn read(&mut self, prompt: &str) -> Result<InputEvent> {
        let first = self.raw_line(prompt, true)?;
        let InputEvent::Submitted { text, literal } = first else { return Ok(first); };
        if let Some(inner) = unwrap_triple_quote(&text) { return Ok(InputEvent::Submitted { text: inner, literal: true }); }
        if self.interactive && !literal && text.trim() == "\"\"\"" {
            let (mut buf, mut has_lines) = (String::new(), false);
            loop {
                match self.raw_line("  ", false)? {
                    InputEvent::Eof => { eprintln!("  Incomplete multi-line block discarded (EOF)."); return Ok(InputEvent::Eof); }
                    InputEvent::Interrupted => { eprintln!("  Multi-line block cancelled."); return Ok(InputEvent::Interrupted); }
                    InputEvent::Submitted { text: next, .. } => {
                        if next.trim() == "\"\"\"" { break; }
                        if has_lines { buf.push('\n'); }
                        buf.push_str(&next); has_lines = true;
                    }
                }
            }
            return Ok(InputEvent::Submitted { text: buf, literal: true });
        }
        Ok(InputEvent::Submitted { text, literal })
    }
}

pub fn compose_in_editor() -> Result<Option<String>> {
    let raw = env_str("VISUAL").or_else(|| env_str("EDITOR")).unwrap_or_else(|| if cfg!(windows) { "notepad".into() } else { "vi".into() });
    let mut parts = split_args(&raw);
    if parts.is_empty() { bail!("$VISUAL / $EDITOR is empty"); }
    let bin = parts.remove(0);
    let tmp = std::env::temp_dir().join(format!("yohaku-compose-{}.md", uuid::Uuid::new_v4().simple()));
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)] { use std::os::unix::fs::OpenOptionsExt; opts.mode(0o600); }
    opts.open(&tmp).with_context(|| format!("create {}", tmp.display()))?;
    struct DropFile(PathBuf);
    impl Drop for DropFile { fn drop(&mut self) { let _ = fs::remove_file(&self.0); } }
    let _g = DropFile(tmp.clone());
    let status = Command::new(&bin).args(&parts).arg(&tmp).status().with_context(|| format!("launch editor '{bin}'"))?;
    if !status.success() { bail!("editor '{bin}' exited with {status}; draft discarded"); }
    let txt = fs::read_to_string(&tmp)?;
    Ok((!txt.trim().is_empty()).then(|| txt.trim().to_owned()))
}

fn split_args(raw: &str) -> Vec<String> {
    let (mut out, mut cur, mut q) = (Vec::new(), String::new(), None::<char>);
    for ch in raw.chars() {
        match q {
            Some(c) if ch == c => q = None,
            Some(_) => cur.push(ch),
            None if matches!(ch, '\'' | '"') => q = Some(ch),
            None if ch.is_whitespace() => if !cur.is_empty() { out.push(std::mem::take(&mut cur)); },
            None => cur.push(ch),
        }
    }
    if !cur.is_empty() { out.push(cur); }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{session::SessionPaths, test_util::TempDir};

    #[test]
    fn width_hints_interrupt_painter_and_clean_history_invariants() {
        assert_eq!(clip_width("余白-test", 5), "余白…");
        assert!(actionable_error_hint("Model API error (401): invalid api key").unwrap().contains("/model add"));
        assert_eq!(split_args("\"code\" --wait"), vec!["code", "--wait"]);

        let t1 = TurnInterrupt::attach();
        let f1 = t1.flag(); f1.store(true, Ordering::Release); drop(t1);
        let t2 = TurnInterrupt::attach();
        assert!(!t2.is_cancelled() && !Arc::ptr_eq(f1, t2.flag()));

        let st = PaintState { queued: None, round: Some(3), done: Some(2), total: Some(5), label: None, tools: true };
        assert!(format_status(&st, false, Duration::from_secs(14), 79).contains("Ctrl-C to stop"));
        assert!(format_status(&st, false, Duration::from_secs(4), 79).contains("Running 5 tools (2 done)"));
        assert!(format_status(&st, false, Duration::from_secs(14), 16).chars().map(|c| c.width().unwrap_or(0)).sum::<usize>() <= 16);
        assert!(format_status(&st, true, Duration::from_secs(2), 79).contains("Stopping"));
        let mut st_loc = PaintState::default();
        apply_local_event(&mut st_loc, "running 1 tool call(s) (round 1)");
        assert_eq!(format_status(&st_loc, false, Duration::from_secs(4), 79), "  Running tool · 4s · Ctrl-C to stop");

        // TTY Markdown wrap renderer preserves fences, strips ** with ANSI bold, protects glob **, strips untrusted ANSI, and keeps code spacing.
        let tty = TerminalCaps { interactive: true, progress: true, color: true, columns: 48 };
        let rendered = render_reply("- **Outcome-first:** Describe the desired result cleanly.\n```\nraw **keep**\n```", &tty);
        assert!(!rendered.contains("**Outcome") && rendered.contains("\x1b[1mOutcome-first:\x1b[0m"));
        assert!(rendered.contains("raw **keep**") && rendered.contains("\n    "));
        let glob_line = render_reply("Check src/**/*.rs tests/**/*.rs and `a  b` \x1b[31mred\x1b[0m \x1b余白", &tty);
        assert!(glob_line.contains("src/**/*.rs") && glob_line.contains("tests/**/*.rs"), "glob mangled: {glob_line}");
        assert!(glob_line.contains("a  b"), "inline code spaces collapsed: {glob_line}");
        assert!(!glob_line.contains("\x1b[31m") && glob_line.contains("白"), "ANSI strip failed: {glob_line}");
        let non_tty = TerminalCaps { interactive: false, progress: false, color: false, columns: 48 };
        assert_eq!(render_reply("- **keep**", &non_tty), "- **keep**");

        let dir = TempDir::new("yh-seed2");
        let p = SessionPaths::from_root(&dir, "s1"); p.ensure_dirs().unwrap();
        p.save_history(&[json!({"role": "user", "content": "ok 1"}), json!({"role": "user", "content": "[URGENT] check prod"}), json!({"role": "user", "content": "[harness:checkpoint]"}), json!({"role": "user", "content": "tok [REDACTED:X]"})]).unwrap();
        assert_eq!(clean_history_seed(&p), vec!["ok 1", "[URGENT] check prod"]);
        assert!(history_safe("hello world") && !history_safe("OPENAI_API_KEY=sk-123"));

        // Single-session `"""` multi-line validator & fence unwrapper (C5).
        assert!(is_incomplete_triple_quote("\"\"\"") && is_incomplete_triple_quote("\"\"\"\nline one"));
        assert!(!is_incomplete_triple_quote("\"\"\"inline\"\"\"") && !is_incomplete_triple_quote("\"\"\"\nline one\n\"\"\""));
        assert_eq!(unwrap_triple_quote("\"\"\"\nline one\nline two\n\"\"\"").as_deref(), Some("line one\nline two"));
        assert_eq!(unwrap_triple_quote("\"\"\"inline\"\"\""), None);

        // Atomic lazy first-reply hint invokes callback at most once across repeated calls.
        let caps = TerminalCaps { interactive: true, progress: false, color: false, columns: 80 };
        let mut calls = 0usize;
        let first_tip = maybe_first_reply_hint(&dir, &caps, true, false, || { calls += 1; false }).unwrap();
        assert!(first_tip.contains("/telegram") && !first_tip.contains("/model") && first_tip.contains("/help"));
        assert!(maybe_first_reply_hint(&dir, &caps, false, false, || { calls += 1; false }).is_none());
        assert_eq!(calls, 1);
    }
}
