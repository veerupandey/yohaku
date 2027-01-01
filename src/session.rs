use anyhow::{Context, Result};
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{fs, io::{Read, Seek, SeekFrom}, path::{Path, PathBuf}, sync::OnceLock, time::{Duration, SystemTime, UNIX_EPOCH}};

#[derive(Debug, Clone)]
pub struct SessionPaths {
    pub root: PathBuf, pub session_id: String, pub session_dir: PathBuf, pub sessions_dir: PathBuf,
    pub skills_dir: PathBuf, pub workspace: PathBuf, pub history: PathBuf, pub memory: PathBuf,
    pub global_memory: PathBuf, pub memory_dir: PathBuf, pub inbox: PathBuf, pub outbox: PathBuf,
    pub sent: PathBuf, pub meter: PathBuf, pub runs: PathBuf, pub media: PathBuf, pub events: PathBuf,
}

impl SessionPaths {
    pub fn from_root(state_dir: &Path, session_id: &str) -> Self { Self::from_root_with_workspace(state_dir, session_id, env_str("YOHAKU_WORKSPACE").map(PathBuf::from)) }

    pub fn from_root_with_workspace(state_dir: &Path, session_id: &str, workspace_override: Option<PathBuf>) -> Self {
        let (safe_id, sessions_dir) = (sanitize_session_id(session_id), state_dir.join("sessions"));
        let session_dir = sessions_dir.join(&safe_id);
        let workspace = workspace_override
            .or_else(|| read_trimmed(&session_dir.join("workspace.txt")).map(PathBuf::from))
            .unwrap_or_else(|| session_dir.join("workspace"));
        Self {
            root: state_dir.to_path_buf(), session_id: safe_id, sessions_dir, skills_dir: state_dir.join("skills"),
            workspace, history: session_dir.join("history.json"), memory: session_dir.join("memory.md"),
            global_memory: state_dir.join("memory.md"), memory_dir: state_dir.join("memory"),
            inbox: session_dir.join("inbox"), outbox: session_dir.join("outbox"), sent: session_dir.join("sent"),
            meter: session_dir.join("meter.json"), runs: session_dir.join("runs"),
            media: session_dir.join("media"), events: session_dir.join("events"), session_dir,
        }
    }

    pub fn workspace_file_path(&self) -> PathBuf { self.session_dir.join("workspace.txt") }
    pub fn bound_workspace(&self) -> Option<PathBuf> { read_trimmed(&self.workspace_file_path()).map(PathBuf::from) }
    pub fn check_workspace(&self) -> Result<()> {
        anyhow::ensure!(self.workspace.is_dir(), "workspace {} for session '{}' is missing; reopen with `yohaku chat -s {} -w <dir>`", self.workspace.display(), self.session_id, self.session_id);
        Ok(())
    }
    pub fn open(state_dir: &Path, session_id: &str, explicit: Option<PathBuf>, persist_binding: bool) -> Result<Self> {
        let bind = persist_binding.then(|| explicit.clone()).flatten();
        let p = Self::from_root_with_workspace(state_dir, session_id, explicit);
        let internal = p.workspace.starts_with(&p.session_dir);
        if !internal { p.check_workspace()?; }
        p.ensure_dirs()?;
        if internal { p.check_workspace()?; }
        if let Some(s) = bind.and_then(|w| w.to_str().map(str::to_owned)) {
            if p.bound_workspace().as_deref() != Some(Path::new(&s)) {
                write_atomic(&p.workspace_file_path(), format!("{s}\n").as_bytes(), false)?;
            }
        }
        Ok(p)
    }

    /// Atomically resolves or allocates a collision-safe project session under `.projects.lock` and persists its binding.
    pub fn open_project(state_dir: &Path, ws: PathBuf) -> Result<Self> {
        fs::create_dir_all(state_dir).with_context(|| format!("create {}", state_dir.display()))?;
        let _lock = crate::control::acquire_flock(&state_dir.join(".projects.lock"), 2_000, "project registry lock busy")?;
        let sid = project_session(state_dir, &ws);
        Self::open(state_dir, &sid, Some(ws), true)
    }

    pub fn last_turn_path(&self) -> PathBuf { self.session_dir.join("last-turn.json") }
    pub fn turn_state_path(&self) -> PathBuf { self.session_dir.join("turn-state.json") }
    pub fn conversation_id_path(&self) -> PathBuf { self.session_dir.join("conversation-id.txt") }
    pub fn control_path(&self) -> PathBuf { self.session_dir.join("control.json") }
    pub fn rewind_journal_path(&self) -> PathBuf { self.session_dir.join("rewind-journal.json") }
    pub fn lock_path(&self) -> PathBuf { self.session_dir.join(".session.lock") }

    pub fn conversation_id(&self) -> String {
        read_trimmed(&self.conversation_id_path()).unwrap_or_else(|| self.rotate_conversation_id().unwrap_or_else(|_| format!("yohaku-{}", self.session_id)))
    }

    fn rotate_conversation_id(&self) -> Result<String> {
        let id = format!("yohaku-{}-{}", self.session_id, &uuid::Uuid::new_v4().simple().to_string()[..12]);
        fs::create_dir_all(&self.session_dir).with_context(|| format!("create {}", self.session_dir.display()))?;
        write_atomic(&self.conversation_id_path(), format!("{id}\n").as_bytes(), false)?;
        Ok(id)
    }

    pub fn ensure_dirs(&self) -> Result<()> {
        for dir in [&self.root, &self.sessions_dir, &self.skills_dir, &self.memory_dir, &self.session_dir, &self.inbox, &self.outbox, &self.sent, &self.runs, &self.media, &self.events] {
            fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        }
        if self.workspace.starts_with(&self.session_dir) {
            fs::create_dir_all(&self.workspace).with_context(|| format!("create {}", self.workspace.display()))?;
        }
        for (p, init) in [(&self.history, &b"[]\n"[..]), (&self.memory, &b""[..]), (&self.global_memory, &b""[..])] {
            use std::io::Write;
            match fs::OpenOptions::new().write(true).create_new(true).open(p) {
                Ok(mut f) => { if !init.is_empty() { f.write_all(init).with_context(|| format!("init {}", p.display()))?; } }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e).with_context(|| format!("init {}", p.display())),
            }
        }
        Ok(())
    }

    pub fn load_history(&self) -> Result<Vec<Value>> {
        let raw = match fs::read_to_string(&self.history) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e).with_context(|| format!("read {}", self.history.display())),
        };
        if raw.trim().is_empty() { return Ok(Vec::new()); }
        serde_json::from_str(&raw).with_context(|| format!("parse {} as JSON array", self.history.display()))
    }

    pub fn save_history(&self, messages: &[Value]) -> Result<()> { write_json(&self.history, messages, false) }
    pub fn load_meter(&self) -> Meter { read_json(&self.meter).unwrap_or_default() }
    pub fn save_meter(&self, meter: &Meter) -> Result<()> { write_json(&self.meter, meter, false) }

    pub fn drain_outbox(&self) -> Result<Vec<PathBuf>> {
        if !self.outbox.is_dir() { return Ok(Vec::new()); }
        let mut entries: Vec<_> = fs::read_dir(&self.outbox)?.filter_map(Result::ok).filter(|e| e.path().is_file()).collect();
        entries.sort_by_key(|e| e.file_name());
        let stamp = now_ms();
        entries.into_iter().enumerate().map(|(i, e)| {
            let dest = self.sent.join(format!("{stamp}-{i}-{}", e.file_name().to_string_lossy()));
            fs::rename(e.path(), &dest).with_context(|| format!("move to {}", dest.display()))?;
            Ok(dest)
        }).collect()
    }

    pub fn reset(&self) -> Result<()> {
        let _lock = crate::control::acquire_session_lock(self, 2_000)?;
        write_atomic(&self.history, b"[]\n", false)?;
        write_atomic(&self.memory, b"", false)?;
        for p in [self.turn_state_path(), self.last_turn_path(), self.control_path(), self.rewind_journal_path(), crate::model::agy_state_path(&self.session_dir)] {
            match fs::remove_file(&p) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e).with_context(|| format!("remove {}", p.display())),
            }
        }
        self.rotate_conversation_id()?;
        crate::memory::clear_session_cursor(&self.root, &self.session_id);
        self.save_meter(&Meter::default())
    }
}

#[derive(Debug, Clone, Default)]
pub struct Pricing {
    pub input_per_m: Option<f64>, pub cache_write_per_m: Option<f64>, pub cached_per_m: Option<f64>, pub output_per_m: Option<f64>,
    pub long_ctx_threshold: Option<u64>, pub long_ctx_mult: Option<f64>,
}
impl Pricing {
    pub fn from_env() -> Self { Self::from_lookup(env_str) }

    pub fn from_lookup(env: impl Fn(&str) -> Option<String>) -> Self {
        let parse_u64 = |k: &str| env(k).and_then(|s| s.trim().parse::<u64>().ok());
        let parse_f64 = |k: &str| env(k).and_then(|s| s.trim().parse::<f64>().ok()).filter(|v| v.is_finite() && *v >= 0.0);
        Self {
            input_per_m: parse_f64("YOHAKU_PRICE_IN"),
            cache_write_per_m: parse_f64("YOHAKU_PRICE_CACHE_WRITE"),
            cached_per_m: parse_f64("YOHAKU_PRICE_CACHED"),
            output_per_m: parse_f64("YOHAKU_PRICE_OUT"),
            long_ctx_threshold: parse_u64("YOHAKU_LONG_CTX_THRESHOLD"),
            long_ctx_mult: parse_f64("YOHAKU_LONG_CTX_MULT"),
        }
    }

    pub fn is_configured(&self) -> bool {
        self.input_per_m.is_some() || self.cache_write_per_m.is_some() || self.cached_per_m.is_some() || self.output_per_m.is_some()
    }

    /// Protocol-aware effective `(input, cache_write, cached, output)` rates per 1M tokens,
    /// shared between metering and optimization (preserving explicit zero rates).
    pub fn effective_rates(&self, is_anthropic: bool) -> (f64, f64, f64, f64) {
        let clean = |v: Option<f64>, d: f64| v.filter(|x| x.is_finite() && *x >= 0.0).unwrap_or(d);
        let in_r = clean(self.input_per_m, 0.0);
        (in_r, clean(self.cache_write_per_m, if is_anthropic { in_r * 1.25 } else { in_r }), clean(self.cached_per_m, if is_anthropic { in_r * 0.10 } else { in_r }), clean(self.output_per_m, 0.0))
    }

    /// KV-cache write-to-read asymmetry ratio alpha = c_write / c_cache, clamped to [1.0, 1000.0].
    pub fn asymmetry_alpha(&self, is_anthropic: bool) -> f64 {
        if !self.is_configured() { return if is_anthropic { 12.5 } else { 10.0 }; }
        let (_, cw_r, cached_r, _) = self.effective_rates(is_anthropic);
        if cw_r <= 0.0 { return 1.0; }
        let ratio = cw_r / cached_r.max(1e-9);
        if ratio.is_finite() { ratio.clamp(1.0, 1000.0) } else { 1000.0 }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Meter {
    pub turns: u64, pub model_calls: u64, pub tool_calls: u64, pub input_tokens: u64, pub cached_tokens: u64,
    #[serde(default)] pub cache_write_tokens: u64,
    pub output_tokens: u64, pub last_context_tokens: u64, pub elapsed_ms: u64, pub estimated_cost_usd: f64,
    #[serde(default)] pub pricing_configured: bool,
    #[serde(default)] pub last_output_tokens: u64,
    #[serde(default)] pub last_duration_ms: u64,
    #[serde(default)] pub context_edits: u64, #[serde(default)] pub compactions: u64,
}

impl Meter {
    #[allow(clippy::too_many_arguments)]
    pub fn record_model_call_for_protocol(&mut self, input: u64, cache_write: u64, cached: u64, output: u64, duration_ms: u64, pricing: Option<&Pricing>, is_anthropic: bool) {
        self.model_calls = self.model_calls.saturating_add(1);
        self.input_tokens = self.input_tokens.saturating_add(input);
        self.cache_write_tokens = self.cache_write_tokens.saturating_add(cache_write);
        self.cached_tokens = self.cached_tokens.saturating_add(cached);
        self.output_tokens = self.output_tokens.saturating_add(output);
        if input > 0 { self.last_context_tokens = input; }
        self.last_output_tokens = output;
        self.last_duration_ms = duration_ms;
        self.elapsed_ms = self.elapsed_ms.saturating_add(duration_ms);
        if let Some(p) = pricing.filter(|p| p.is_configured()) {
            self.pricing_configured = true;
            let mult = match (p.long_ctx_threshold, p.long_ctx_mult) { (Some(th), Some(m)) if input > th && m.is_finite() && m > 0.0 => m, _ => 1.0 };
            let (in_rate, cw_rate, cached_rate, out_rate) = p.effective_rates(is_anthropic);
            let uncached_plain = input.saturating_sub(cached).saturating_sub(cache_write);
            let delta = (
                uncached_plain as f64 * in_rate * mult
                + cache_write as f64 * cw_rate * mult
                + cached as f64 * cached_rate * mult
                + output as f64 * out_rate
            ) / 1_000_000.0;
            if delta.is_finite() && delta >= 0.0 && (self.estimated_cost_usd + delta).is_finite() {
                self.estimated_cost_usd += delta;
            }
        }
    }

    fn fmt_ctx_window(tok: u64, window: u64) -> String {
        format!("ctx={}k/{}k({}%)", tok / 1000, window / 1000, ((tok as f64 / window as f64) * 100.0).round() as u64)
    }

    fn append_tail(&self, s: &mut String) {
        if self.pricing_configured && self.estimated_cost_usd > 0.0 { s.push_str(&format!(" est_cost=${:.4}", self.estimated_cost_usd)); }
        if self.context_edits > 0 { s.push_str(&format!(" edits={}", self.context_edits)); }
        if self.compactions > 0 { s.push_str(&format!(" compacts={}", self.compactions)); }
    }

    /// Compact model-facing footer appended once per tool batch (full accounting lives in `meter.json` & `/meter`).
    pub fn compact_model_line_with_cache(&self, explicit_window: Option<u64>, msg_count: usize, last_cache_pct: Option<u8>, next_ctx_est: Option<u64>) -> String {
        let shown_ctx = next_ctx_est.unwrap_or(self.last_context_tokens).max(self.last_context_tokens);
        let ctx = match explicit_window.filter(|&w| w > 0) {
            Some(w) => Self::fmt_ctx_window(shown_ctx, w),
            None => format!("ctx={}k", shown_ctx / 1000),
        };
        let mut s = if msg_count > 0 { format!("{ctx} msgs={msg_count}") } else { ctx };
        if let Some(pct) = last_cache_pct { s.push_str(&format!(" cache={pct}%")); }
        if self.last_output_tokens >= 1000 { s.push_str(&format!(" last_out={}k", self.last_output_tokens / 1000)); }
        self.append_tail(&mut s);
        s
    }

    pub fn summary_line(&self) -> String { self.summary_line_with_window(0, 0) }

    pub fn summary_line_with_window(&self, window: u64, msg_count: usize) -> String {
        let ctx = if window > 0 { Self::fmt_ctx_window(self.last_context_tokens, window) } else { format!("ctx_tok={}", self.last_context_tokens) };
        let msgs = if msg_count > 0 { format!(" msgs={msg_count}") } else { String::new() };
        let cw = if self.cache_write_tokens > 0 { format!(" cw={}", self.cache_write_tokens) } else { String::new() };
        let mut s = format!("turns={} calls={} tools={} {ctx}{msgs} total_in={} cached={}{cw} out={} wall={:.1}s", self.turns, self.model_calls, self.tool_calls, self.input_tokens, self.cached_tokens, self.output_tokens, self.elapsed_ms as f64 / 1000.0);
        self.append_tail(&mut s);
        s
    }
}

pub fn list_skills(state_dir: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(state_dir.join("skills")) else { return Vec::new() };
    let mut names: Vec<String> = entries.filter_map(Result::ok).filter(|e| e.path().is_file()).map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| !n.starts_with('.')).collect();
    names.sort();
    names
}

fn read_trimmed(p: &Path) -> Option<String> { fs::read_to_string(p).ok().map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()) }

pub fn list_sessions(state_dir: &Path) -> Result<Vec<String>> { list_sessions_filtered(state_dir, None) }

/// Lists session names sorted newest-first, applying any substring filter BEFORE stat'ing `history.json`.
pub fn list_sessions_filtered(state_dir: &Path, filter: Option<&str>) -> Result<Vec<String>> {
    Ok(list_sessions_meta(state_dir, filter)?.into_iter().map(|(_, _, n)| n).collect())
}

fn list_sessions_meta(state_dir: &Path, name_filter: Option<&str>) -> Result<Vec<(SystemTime, u64, String)>> {
    let dir = state_dir.join("sessions");
    if !dir.is_dir() { return Ok(Vec::new()); }
    let flt = name_filter.map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty());
    let mut items: Vec<_> = fs::read_dir(&dir)?.filter_map(Result::ok)
        .filter_map(|e| {
            if !e.file_type().is_ok_and(|t| t.is_dir() || (t.is_symlink() && e.path().is_dir())) { return None; }
            let id = e.file_name().to_string_lossy().into_owned();
            if id.starts_with('_') || flt.as_deref().is_some_and(|f| !id.to_ascii_lowercase().contains(f)) { return None; }
            let meta = e.path().join("history.json").metadata().ok();
            let mtime = meta.as_ref().and_then(|m| m.modified().ok()).unwrap_or(UNIX_EPOCH);
            let len = meta.as_ref().map_or(0, |m| m.len());
            Some((mtime, len, id))
        }).collect();
    items.sort_by_key(|a| std::cmp::Reverse(a.0));
    Ok(items)
}

/// Token-start secret filter (rejects `sk-`, `ghp_`, `AKIA`, `AIza`, `xox` without hitting `task-runner`/`disk-usage`).
pub fn is_secret_safe(text: &str) -> bool {
    let t = text.trim();
    if t.is_empty() || t.len() > 4096 { return false; }
    let low = t.to_ascii_lowercase();
    !["api_key", "bot_token", "[redacted"].iter().any(|k| low.contains(k))
        && !low.split(|c: char| c.is_whitespace() || matches!(c, '=' | ':' | '"' | '\'' | '(' | ')' | '[' | ']' | ',' | ';'))
            .any(|tok| ["sk-", "ghp_", "akia", "aiza", "xox"].iter().any(|p| tok.starts_with(p)))
}

pub fn clean_preview(raw: &str, max_chars: usize) -> String {
    if max_chars == 0 { return String::new(); }
    let (mut out, mut count, mut pending_ws, mut truncated) = (String::with_capacity(raw.len().min(max_chars * 2)), 0usize, false, false);
    for ch in raw.chars() {
        if ch.is_control() || ch.is_whitespace() {
            if count > 0 { pending_ws = true; }
            continue;
        }
        let need = usize::from(pending_ws) + 1;
        if count + need > max_chars { truncated = true; break; }
        if pending_ws { out.push(' '); count += 1; pending_ws = false; }
        out.push(ch); count += 1;
    }
    if !truncated { return out; }
    while out.chars().count() >= max_chars { out.pop(); }
    out.push('…');
    out
}

#[derive(Debug, Default, Clone)]
pub struct HistoryPeek { pub prompts: Vec<String>, pub reply: Option<String>, pub auto: bool, pub head_fallback: bool }
impl HistoryPeek {
    pub fn title(&self) -> Option<&str> { self.prompts.iter().find(|p| p.split_whitespace().nth(2).is_some()).or_else(|| self.prompts.first()).map(String::as_str) }
}

fn read_window_raw(f: &mut fs::File, len: u64, from_end: bool, cap: u64) -> String {
    if f.seek(SeekFrom::Start(if from_end { len.saturating_sub(cap) } else { 0 })).is_err() { return String::new(); }
    let mut buf = Vec::with_capacity(len.min(cap) as usize);
    let _ = f.take(cap).read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).into_owned()
}

/// Zero-copy borrowed JSON object slice iterator over pretty-printed history windows (newest-first when `rev = true`).
fn for_each_pretty_obj<'a>(raw: &'a str, rev: bool, user_only: bool, mut f: impl FnMut(&'a str) -> bool) -> bool {
    let mut found_any = false;
    let visit = |pos: usize, found: &mut bool, f: &mut dyn FnMut(&'a str) -> bool| -> bool {
        let start = pos + 3; // points directly at '{' in "\n  {\n"
        let Some(end_rel) = raw[start..].find("\n  }") else { return true; };
        let slice = &raw[start..start + end_rel + 4]; // includes closing '}'
        *found = true;
        if !slice.contains("\"role\": \"user\"") && (user_only || !slice.contains("\"role\": \"assistant\"")) { return true; }
        f(slice)
    };
    if rev {
        for (pos, _) in raw.rmatch_indices("\n  {\n") { if !visit(pos, &mut found_any, &mut f) { break; } }
    } else {
        for (pos, _) in raw.match_indices("\n  {\n") { if !visit(pos, &mut found_any, &mut f) { break; } }
    }
    found_any
}

fn read_window_msgs(f: &mut fs::File, len: u64, from_end: bool, cap: u64, full: bool) -> Vec<Value> {
    let raw = read_window_raw(f, len, from_end, cap);
    let mut msgs = Vec::new();
    let had_pretty = for_each_pretty_obj(&raw, false, false, |slice| {
        if let Ok(v) = serde_json::from_str::<Value>(slice) { msgs.push(v); }
        true
    });
    if had_pretty || !full { msgs } else { serde_json::from_str(&raw).unwrap_or_default() }
}

fn collect_peek(msgs: &[Value]) -> (Vec<String>, Option<String>, bool) {
    let (mut prompts, mut newest) = (Vec::new(), None);
    for (idx, m) in msgs.iter().enumerate().rev() {
        if !crate::memory::is_trusted_owner_prompt(m) { continue; }
        let Some(raw) = m["content"].as_str().map(str::trim).filter(|s| !s.is_empty()) else { continue; };
        let clean = clean_preview(raw, 160);
        if clean.is_empty() || !is_secret_safe(&clean) { continue; }
        newest.get_or_insert(idx);
        prompts.push(clean);
        if prompts.len() >= 50 { break; }
    }
    let reply = newest.and_then(|pi| {
        msgs[pi + 1..].iter().rev().filter(|m| m["role"].as_str() == Some("assistant"))
            .filter_map(|m| m["content"].as_str().map(str::trim).filter(|s| !s.is_empty()))
            .next().map(|s| clean_preview(s, 160)).filter(|s| !s.is_empty() && is_secret_safe(s))
    });
    let auto = prompts.is_empty() && msgs.iter().find(|m| m["role"].as_str() == Some("user")).is_some_and(|m| !crate::memory::is_trusted_owner_prompt(m));
    (prompts, reply, auto)
}

/// Fast single-pass user-only peek for session listings and keyword search (zero assistant parsing, early exit on hit).
fn peek_title_and_match(history_path: &Path, query_low: Option<&str>) -> (Option<String>, bool, bool) {
    const TAIL_CAP: u64 = 64 * 1024;
    let Ok(mut f) = fs::File::open(history_path) else { return (None, false, false); };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    if len <= 3 { return (None, false, false); }
    let full = len <= TAIL_CAP;
    let scan_window = |raw: &str, allow_full_fallback: bool| -> (Option<String>, bool, bool) {
        let (mut best_long, mut first_short, mut matched, mut saw_untrusted, mut seen_prompts) = (None::<String>, None::<String>, false, false, 0usize);
        let mut handle_msg = |m: &Value| -> bool {
            if m["role"].as_str() != Some("user") { return true; }
            if !crate::memory::is_trusted_owner_prompt(m) { saw_untrusted = true; return true; }
            let Some(s) = m["content"].as_str().map(str::trim).filter(|s| !s.is_empty()) else { return true; };
            let clean = clean_preview(s, 160);
            if clean.is_empty() || !is_secret_safe(&clean) { return true; }
            seen_prompts += 1;
            if query_low.is_some_and(|q| !matched && clean.to_ascii_lowercase().contains(q)) { matched = true; }
            if best_long.is_none() && clean.split_whitespace().nth(2).is_some() { best_long = Some(clean); }
            else if first_short.is_none() { first_short = Some(clean); }
            let have_title = best_long.is_some();
            !(have_title && (query_low.is_none() || matched)) && seen_prompts < 50
        };
        let had_pretty = for_each_pretty_obj(raw, true, true, |slice| {
            serde_json::from_str::<Value>(slice).ok().is_none_or(|m| handle_msg(&m))
        });
        if !had_pretty && allow_full_fallback {
            if let Ok(msgs) = serde_json::from_str::<Vec<Value>>(raw) {
                for m in msgs.iter().rev() { if !handle_msg(m) { break; } }
            }
        }
        let title = best_long.or(first_short);
        let auto = title.is_none() && saw_untrusted;
        (title, matched, auto)
    };
    let tail = read_window_raw(&mut f, len, true, TAIL_CAP);
    let (title, matched, auto) = scan_window(&tail, full);
    if title.is_some() || full { return (title, matched, auto); }
    let head = read_window_raw(&mut f, len, false, 16 * 1024);
    scan_window(&head, false)
}

/// Bounded O(1) history peek (last 64 KB, fallback first 16 KB) for instant session recap and line-editor history seeding.
pub fn peek_history(history_path: &Path) -> HistoryPeek {
    const TAIL_CAP: u64 = 64 * 1024;
    let Ok(mut f) = fs::File::open(history_path) else { return HistoryPeek::default(); };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    if len <= 3 { return HistoryPeek::default(); }
    let full = len <= TAIL_CAP;
    let (prompts, reply, auto) = collect_peek(&read_window_msgs(&mut f, len, true, TAIL_CAP, full));
    if !prompts.is_empty() || full { return HistoryPeek { prompts, reply, auto, head_fallback: false }; }
    let (hp, _, ha) = collect_peek(&read_window_msgs(&mut f, len, false, 16 * 1024, false));
    HistoryPeek { prompts: hp, reply: None, auto: ha, head_fallback: true }
}

#[derive(Debug, Clone)]
pub struct SessionSummary { pub id: String, pub modified: SystemTime, pub turns: u64, pub workspace: Option<PathBuf>, pub preview: Option<String> }

fn build_summary(state_dir: &Path, id: String, modified: SystemTime, preview: Option<String>) -> SessionSummary {
    let sdir = state_dir.join("sessions").join(&id);
    SessionSummary {
        turns: read_json::<Meter>(&sdir.join("meter.json")).map_or(0, |m| m.turns),
        workspace: read_trimmed(&sdir.join("workspace.txt")).map(PathBuf::from),
        id, modified, preview,
    }
}

/// Finds recent human sessions (hiding empty & automated sessions by default) or searches exact ID → ID substring → preview.
/// Returns `(items, has_more)` stopping early after `cap + 1` matches to keep 250+ session dirs fast and honest.
pub fn find_sessions(state_dir: &Path, query: Option<&str>, cap: usize) -> Result<(Vec<SessionSummary>, bool)> {
    let all = list_sessions_meta(state_dir, None)?;
    let mut out = Vec::with_capacity(cap.min(all.len()));
    let push_or_more = |out: &mut Vec<SessionSummary>, id: String, mtime: SystemTime, prev: Option<String>| -> bool {
        if out.len() == cap { return true; }
        out.push(build_summary(state_dir, id, mtime, prev));
        false
    };
    let Some(ql) = query.map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty()) else {
        for (mtime, len, id) in all {
            if len <= 3 { continue; }
            let (title, _, auto) = peek_title_and_match(&state_dir.join("sessions").join(&id).join("history.json"), None);
            if auto && title.is_none() { continue; }
            if push_or_more(&mut out, id, mtime, title) { return Ok((out, true)); }
        }
        return Ok((out, false));
    };
    let (mut exact, mut id_sub, mut rest) = (Vec::new(), Vec::new(), Vec::new());
    for item in all {
        let idl = item.2.to_ascii_lowercase();
        if idl == ql { exact.push(item); } else if idl.contains(&ql) { id_sub.push(item); } else if item.1 > 3 { rest.push(item); }
    }
    for (mtime, len, id) in exact.into_iter().chain(id_sub) {
        if out.len() == cap { return Ok((out, true)); }
        let prev = if len > 3 { peek_title_and_match(&state_dir.join("sessions").join(&id).join("history.json"), None).0 } else { None };
        out.push(build_summary(state_dir, id, mtime, prev));
    }
    for (mtime, _, id) in rest {
        let (title, matched, auto) = peek_title_and_match(&state_dir.join("sessions").join(&id).join("history.json"), Some(&ql));
        if !auto && matched && push_or_more(&mut out, id, mtime, title) { return Ok((out, true)); }
    }
    Ok((out, false))
}

fn bounded_suffix(base: &str, suffix: &str) -> String {
    let keep = 64usize.saturating_sub(suffix.len());
    let head = base.get(..keep).unwrap_or(base).trim_end_matches('_');
    let head = if head.is_empty() { "p" } else { head };
    sanitize_session_id(&format!("{head}{suffix}"))
}

pub fn next_session_name(state_dir: &Path, ws: Option<&Path>) -> String {
    let (base, sessions) = (ws.map(|w| project_session(state_dir, w)).unwrap_or_else(|| "chat".into()), state_dir.join("sessions"));
    if !sessions.join(&base).exists() { return base; }
    (2..10_000).map(|n| bounded_suffix(&base, &format!("-{n}"))).find(|c| !sessions.join(c).exists()).unwrap_or_else(|| bounded_suffix(&base, &format!("-{}", now_ms())))
}

pub fn sanitize_session_id(raw: &str) -> String {
    let clean: String = raw.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') { c } else { '_' }).take(64).collect();
    if clean.is_empty() { "default".into() } else { clean }
}

pub fn env_str(key: &str) -> Option<String> { std::env::var(key).ok().filter(|v| !v.trim().is_empty()) }
pub fn env_parse<T: std::str::FromStr>(key: &str, default: T) -> T { env_str(key).and_then(|s| s.trim().parse().ok()).unwrap_or(default) }
pub fn str_array(v: &Value) -> Vec<String> { v.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect() }
pub fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> { fs::read_to_string(path).ok().and_then(|s| serde_json::from_str(&s).ok()) }
pub fn parse_env_file(raw: &str) -> impl Iterator<Item = (&str, &str)> {
    raw.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.trim(), v.trim().trim_matches(['"', '\'']))).filter(|(k, v)| !k.is_empty() && !v.is_empty())
}

fn default_dir(override_env: &str, win_env: &str, xdg_env: &str, unix_rel: &str) -> PathBuf {
    if let Some(v) = env_str(override_env) { return PathBuf::from(v); }
    #[cfg(target_os = "windows")]
    if let Some(v) = env_str(win_env) { return PathBuf::from(v).join("yohaku"); }
    #[cfg(not(target_os = "windows"))]
    let _ = win_env;
    if let Some(v) = env_str(xdg_env) { return PathBuf::from(v).join("yohaku"); }
    PathBuf::from(env_str("HOME").or_else(|| env_str("USERPROFILE")).unwrap_or_else(|| "/tmp".into())).join(unix_rel)
}

pub fn default_state_dir() -> PathBuf { default_dir("YOHAKU_STATE_DIR", "LOCALAPPDATA", "XDG_DATA_HOME", ".local/share/yohaku") }
pub fn default_config_dir() -> PathBuf { default_dir("YOHAKU_CONFIG_DIR", "APPDATA", "XDG_CONFIG_HOME", ".config/yohaku") }

pub fn load_config_env() {
    crate::config::reload_config_env();
}

pub fn now_ms() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64) }
pub fn random_token() -> String { format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple()) }

pub fn write_json<T: Serialize + ?Sized>(path: &Path, val: &T, private: bool) -> Result<()> { write_atomic(path, &serde_json::to_vec_pretty(val)?, private) }
pub fn write_json_durable<T: Serialize + ?Sized>(path: &Path, val: &T, private: bool) -> Result<()> { write_atomic_inner(path, &serde_json::to_vec_pretty(val)?, private, true) }

pub fn write_atomic(path: &Path, bytes: &[u8], private: bool) -> Result<()> { write_atomic_inner(path, bytes, private, false) }
pub fn write_atomic_durable(path: &Path, bytes: &[u8], private: bool) -> Result<()> { write_atomic_inner(path, bytes, private, true) }

fn write_atomic_inner(path: &Path, bytes: &[u8], private: bool, sync: bool) -> Result<()> {
    use std::io::Write;
    let tmp = path.with_extension(format!("tmp.{}", uuid::Uuid::new_v4().simple()));
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    if private { use std::os::unix::fs::OpenOptionsExt; opts.mode(0o600); }
    #[cfg(not(unix))]
    let _ = private;
    let res = opts.open(&tmp)
        .and_then(|mut f| f.write_all(bytes).and_then(|()| f.flush()).and_then(|()| if sync { f.sync_all() } else { Ok(()) }))
        .and_then(|()| fs::rename(&tmp, path));
    if let Err(err) = res { let _ = fs::remove_file(&tmp); return Err(err).with_context(|| format!("atomic write {}", path.display())); }
    if sync { sync_parent_dir(path)?; }
    Ok(())
}

pub(crate) fn sync_parent_dir(path: &Path) -> Result<()> {
    #[cfg(unix)]
    if let Some(dir) = path.parent() {
        let f = fs::File::open(dir).with_context(|| format!("open dir {}", dir.display()))?;
        f.sync_all().with_context(|| format!("sync dir {}", dir.display()))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn strip_win_verbatim(p: PathBuf) -> PathBuf {
    let Some(s) = p.to_str() else { return p; };
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") { PathBuf::from(format!(r"\\{rest}")) }
    else if let Some(rest) = s.strip_prefix(r"\\?\") { PathBuf::from(rest) }
    else { p }
}

fn canon_or_self(p: &Path) -> PathBuf {
    if let Ok(c) = fs::canonicalize(p) { return strip_win_verbatim(c); }
    let (mut tail, mut cur) = (Vec::new(), p);
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() { tail.push(name.to_os_string()); }
        if let Ok(mut base) = fs::canonicalize(parent) {
            for seg in tail.into_iter().rev() { base.push(seg); }
            return strip_win_verbatim(base);
        }
        cur = parent;
    }
    p.to_path_buf()
}

/// Expands leading `~`, canonicalizes, requires an existing UTF-8 directory, and strips Windows `\\?\` (preserving UNC).
pub fn resolve_workspace(p: PathBuf) -> Result<PathBuf> {
    let expanded = if let Some(s) = p.to_str() {
        let home = env_str("HOME").or_else(|| env_str("USERPROFILE")).map(PathBuf::from);
        if s == "~" { home.context("HOME not set")? }
        else if let Some(rest) = s.strip_prefix("~/").or_else(|| s.strip_prefix(r"~\")) { home.context("HOME not set")?.join(rest) }
        else { p }
    } else { p };
    let abs = if expanded.is_absolute() { expanded } else { std::env::current_dir()?.join(expanded) };
    anyhow::ensure!(abs.exists(), "workspace does not exist: {}", abs.display());
    anyhow::ensure!(abs.is_dir(), "workspace is not a directory: {}", abs.display());
    let canon = fs::canonicalize(&abs).with_context(|| format!("resolve {}", abs.display()))?;
    anyhow::ensure!(canon.to_str().is_some(), "workspace path is not valid UTF-8");
    Ok(strip_win_verbatim(canon))
}

/// Infers a project workspace from `cwd` (walking up to `.git` root without crossing `$HOME` or `/`).
/// Returns `None` for `/`, `$HOME`, parents of `$HOME`, or anything inside `state_dir`.
pub fn infer_project(cwd: &Path, home: Option<&Path>, state_dir: &Path) -> Option<PathBuf> {
    let (cwd, home, state) = (canon_or_self(cwd), home.map(canon_or_self), canon_or_self(state_dir));
    let broad = |p: &Path| p.parent().is_none() || home.as_deref().is_some_and(|h| h.starts_with(p));
    if broad(&cwd) || cwd.starts_with(&state) { return None; }
    Some(cwd.ancestors().take_while(|p| !broad(p)).find(|p| p.join(".git").exists()).unwrap_or(&cwd).to_path_buf())
}

/// Derives a collision-safe, stable `<= 64`-char session ID for a canonical project directory `ws`.
pub fn project_session(state_dir: &Path, ws: &Path) -> String {
    let ws_c = canon_or_self(ws);
    let raw = ws_c.file_name().and_then(|n| n.to_str()).unwrap_or("project");
    let mut base = sanitize_session_id(raw).trim_matches('_').to_owned();
    if base.is_empty() { base = "project".into(); }
    if matches!(base.as_str(), "default" | "telegram") || base.starts_with("tg-") { base = format!("proj-{base}"); }
    if base.len() > 48 { base.truncate(48); base = base.trim_end_matches('_').to_owned(); }
    let hash_sfx = format!("-{:06x}", crate::memory::fnv1a_64(ws_c.to_string_lossy().as_bytes()) & 0xff_ffff);
    let hashed = bounded_suffix(&base, &hash_sfx);
    let sessions = state_dir.join("sessions");
    let bound_matches = |id: &str| read_trimmed(&sessions.join(id).join("workspace.txt")).is_some_and(|b| canon_or_self(Path::new(&b)) == ws_c);
    if sessions.join(&base).exists() && bound_matches(&base) { return base; }
    if sessions.join(&hashed).exists() && bound_matches(&hashed) { return hashed; }
    // Gap-free check across all existing suffixed collisions (`{hashed}-*`) so deleted intermediates never orphan a binding.
    let prefix = format!("{hashed}-");
    if let Ok(rd) = fs::read_dir(&sessions) {
        let mut hits: Vec<String> = rd.filter_map(Result::ok).map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.starts_with(&prefix) && bound_matches(n)).collect();
        hits.sort();
        if let Some(id) = hits.into_iter().next() { return id; }
    }
    if !sessions.join(&base).exists() { return base; }
    if !sessions.join(&hashed).exists() { return hashed; }
    (2..10_000u32).map(|n| bounded_suffix(&base, &format!("{hash_sfx}-{n}"))).find(|c| !sessions.join(c).exists()).unwrap_or_else(|| bounded_suffix(&base, &format!("-{}", now_ms())))
}

pub fn floor_char_boundary(s: &str, mut i: usize) -> usize { i = i.min(s.len()); while i > 0 && !s.is_char_boundary(i) { i -= 1; } i }
pub fn ceil_char_boundary(s: &str, mut i: usize) -> usize { i = i.min(s.len()); while i < s.len() && !s.is_char_boundary(i) { i += 1; } i }

fn build_http(timeout_s: u64, with_ua: bool, stream: bool) -> Client {
    let mut b = Client::builder().timeout(Duration::from_secs(timeout_s));
    if with_ua { b = b.user_agent(format!("yohaku/{}", env!("CARGO_PKG_VERSION"))); }
    if stream { b = b.connect_timeout(Duration::from_secs(30)).tcp_keepalive(Duration::from_secs(30)); }
    b.build().expect("http")
}
pub fn http_client() -> &'static Client { static C: OnceLock<Client> = OnceLock::new(); C.get_or_init(|| build_http(45, true, false)) }
pub fn http_fast() -> &'static Client { static C: OnceLock<Client> = OnceLock::new(); C.get_or_init(|| build_http(4, false, false)) }
pub fn http_model() -> &'static Client { static C: OnceLock<Client> = OnceLock::new(); C.get_or_init(|| build_http(300, true, false)) }
pub fn http_model_stream() -> &'static Client { static C: OnceLock<Client> = OnceLock::new(); C.get_or_init(|| build_http(300, true, true)) }

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::TempDir;

    #[test]
    fn session_roundtrip_and_outbox_drain() {
        let dir = TempDir::new("yh-test");
        let paths = SessionPaths::from_root(&dir, "my chat/1");
        assert_eq!(paths.session_id, "my_chat_1");
        paths.ensure_dirs().unwrap();
        paths.save_history(&[serde_json::json!({"role": "user", "content": "hi"})]).unwrap();
        assert_eq!(paths.load_history().unwrap().len(), 1);
        fs::write(paths.outbox.join("slide.png"), b"png").unwrap();
        let delivered = paths.drain_outbox().unwrap();
        assert_eq!(delivered.len(), 1);
        assert!(delivered[0].exists() && paths.drain_outbox().unwrap().is_empty());
    }

    #[test]
    fn meter_applies_optional_profile_pricing_and_omits_when_unset() {
        let mut plain = Meter::default();
        plain.record_model_call_for_protocol(100_000, 0, 0, 0, 100, None, false);
        plain.record_model_call_for_protocol(0, 0, 0, 50, 100, None, false);
        assert_eq!(plain.last_context_tokens, 100_000);
        assert!(!plain.pricing_configured && plain.estimated_cost_usd == 0.0);
        let s0 = plain.summary_line_with_window(200_000, 12);
        assert!(s0.contains("ctx=100k/200k(50%)") && s0.contains("msgs=12") && !s0.contains("est_cost="));
        assert!(plain.compact_model_line_with_cache(None, 5, Some(0), None).contains("cache=0%"));
        assert!(!plain.compact_model_line_with_cache(None, 5, None, None).contains("cache="));

        let pricing = Pricing { input_per_m: Some(2.5), cache_write_per_m: None, cached_per_m: Some(0.25), output_per_m: Some(10.0), long_ctx_threshold: Some(272_000), long_ctx_mult: Some(2.0) };
        let mut m = Meter::default();
        m.record_model_call_for_protocol(100_000, 0, 0, 0, 100, Some(&pricing), false);
        assert!(m.pricing_configured && (m.estimated_cost_usd - 0.25).abs() < 1e-6);
        m.record_model_call_for_protocol(300_000, 0, 0, 0, 100, Some(&pricing), false);
        assert!((m.estimated_cost_usd - 1.75).abs() < 1e-6);
        assert!(m.summary_line_with_window(272_000, 452).contains("est_cost=$1.7500"));
    }

    #[test]
    fn workspace_override_replaces_default_session_workspace() {
        let dir = TempDir::new("yh-ws");
        let custom = dir.join("app");
        let paths = SessionPaths::from_root_with_workspace(&dir, "bench", Some(custom.clone()));
        assert_eq!(paths.workspace, custom);
        assert_eq!(paths.history, dir.join("sessions/bench/history.json"));
    }

    #[test]
    fn project_workspace_inference_naming_binding_and_validation() {
        let dir = TempDir::new("yh-proj-ws");
        let home = dir.join("home");
        let state = home.join(".local/share/yohaku");
        let repo = home.join("Projects/kageha_rust");
        let sub = repo.join("src/core");
        let plain = home.join("Projects/scratch");
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir_all(&plain).unwrap();
        fs::create_dir_all(&state).unwrap();
        // Dotfiles .git at $HOME must NOT capture child folders.
        fs::create_dir_all(home.join(".git")).unwrap();

        let (c_repo, c_plain) = (canon_or_self(&repo), canon_or_self(&plain));
        assert_eq!(infer_project(&sub, Some(&home), &state), Some(c_repo.clone()));
        assert_eq!(infer_project(&plain, Some(&home), &state), Some(c_plain.clone()));
        assert_eq!(infer_project(&home, Some(&home), &state), None);
        assert_eq!(infer_project(&dir, Some(&home), &state), None);
        assert_eq!(infer_project(Path::new("/"), Some(&home), &state), None);
        assert_eq!(infer_project(&state.join("sessions"), Some(&home), &state), None);

        // Collision-safe stable naming & reserved prefixes.
        let s1 = project_session(&state, &repo);
        assert_eq!(s1, "kageha_rust");
        let p1 = SessionPaths::open(&state, &s1, Some(c_repo.clone()), true).unwrap();
        assert_eq!(p1.bound_workspace(), Some(c_repo.clone()));
        assert_eq!(project_session(&state, &repo), "kageha_rust");
        let repo2 = home.join("other/kageha_rust");
        fs::create_dir_all(&repo2).unwrap();
        let s2 = project_session(&state, &repo2);
        assert!(s2.starts_with("kageha_rust-") && s2 != s1, "got {s2}");
        let _p2 = SessionPaths::open(&state, &s2, Some(canon_or_self(&repo2)), true).unwrap();
        assert_eq!(project_session(&state, &repo2), s2);
        // Reserved names get `proj-` prefix.
        let def_dir = home.join("default");
        fs::create_dir_all(&def_dir).unwrap();
        assert_eq!(project_session(&state, &def_dir), "proj-default");

        // Binding survives reset; deleted dir fails check_workspace without recreating and can be rebound explicitly.
        p1.reset().unwrap();
        assert_eq!(SessionPaths::from_root_with_workspace(&state, &s1, None).workspace, c_repo);
        fs::remove_dir_all(&repo).unwrap();
        let dead = SessionPaths::from_root_with_workspace(&state, &s1, None);
        assert!(dead.check_workspace().is_err());
        dead.ensure_dirs().unwrap();
        assert!(!repo.exists(), "ensure_dirs must never recreate deleted external workspace");
        let rebound = SessionPaths::open(&state, &s1, Some(c_plain.clone()), true).unwrap();
        assert_eq!(rebound.bound_workspace(), Some(c_plain.clone()));

        // resolve_workspace rejects missing paths & files, and canonicalizes symlinks.
        assert!(resolve_workspace(dir.join("missing")).is_err());
        let file = dir.join("not-a-dir.txt");
        fs::write(&file, b"x").unwrap();
        assert!(resolve_workspace(file).is_err());
        #[cfg(unix)]
        {
            let link = dir.join("plain-link");
            std::os::unix::fs::symlink(&plain, &link).unwrap();
            assert_eq!(resolve_workspace(link).unwrap(), c_plain);
        }
    }

    #[test]
    fn bounded_peek_history_secret_filter_find_sessions_and_naming() {
        let dir = TempDir::new("yh-peek");
        // Token-start secret filter: rejects real prefixes without false positives on task-runner / disk-usage.
        assert!(is_secret_safe("run task-runner and check disk-usage"));
        assert!(!is_secret_safe("use sk-live123456"));
        assert!(!is_secret_safe("KEY=ghp_abc123"));
        assert!(!is_secret_safe("token AKIAIOSFODNN7EXAMPLE"));
        assert!(!is_secret_safe("OPENAI_API_KEY=foo"));

        // > 64 KB history finds newest prompt & reply in tail.
        let p_big = SessionPaths::from_root(&dir, "big-sess");
        p_big.ensure_dirs().unwrap();
        let pad = "x".repeat(4000);
        let mut msgs: Vec<Value> = (0..22).map(|i| serde_json::json!({"role": "tool", "content": format!("out-{i}-{pad}")})).collect();
        msgs.push(serde_json::json!({"role": "user", "content": "[harness:checkpoint] skip"}));
        msgs.push(serde_json::json!({"role": "user", "observation": true, "content": "img obs skip"}));
        msgs.push(serde_json::json!({"role": "user", "event_ids": ["e1"], "content": "event skip"}));
        msgs.push(serde_json::json!({"role": "user", "content": "use sk-secret999"}));
        msgs.push(serde_json::json!({"role": "user", "content": "audit task-runner disk-usage latency"}));
        msgs.push(serde_json::json!({"role": "assistant", "content": "Found two hot loops in task-runner."}));
        msgs.push(serde_json::json!({"role": "user", "content": "yes"}));
        msgs.push(serde_json::json!({"role": "assistant", "content": "Applied both patches cleanly."}));
        p_big.save_history(&msgs).unwrap();
        assert!(fs::metadata(&p_big.history).unwrap().len() > 64 * 1024);
        let pk = peek_history(&p_big.history);
        assert_eq!(pk.prompts.first().map(String::as_str), Some("yes"));
        assert_eq!(pk.title(), Some("audit task-runner disk-usage latency"));
        assert_eq!(pk.reply.as_deref(), Some("Applied both patches cleanly."));
        assert!(!pk.prompts.iter().any(|p| p.contains("sk-secret") || p.contains("skip")));

        // Huge trailing tool output (> 64 KB) falls back to 16 KB head and still finds owner prompt.
        let p_head = SessionPaths::from_root(&dir, "head-fallback");
        p_head.ensure_dirs().unwrap();
        p_head.save_history(&[
            serde_json::json!({"role": "user", "content": "inspect the giant build log"}),
            serde_json::json!({"role": "tool", "content": "Z".repeat(80 * 1024)}),
        ]).unwrap();
        assert_eq!(peek_history(&p_head.history).title(), Some("inspect the giant build log"));

        // Compact single-line JSON never panics.
        let p_cmp = SessionPaths::from_root(&dir, "compact-json");
        p_cmp.ensure_dirs().unwrap();
        fs::write(&p_cmp.history, r#"[{"role":"user","content":"compact history ok"}]"#).unwrap();
        assert_eq!(peek_history(&p_cmp.history).title(), Some("compact history ok"));

        // find_sessions hides empty & automated worker sessions by default, but finds them by ID.
        let p_empty = SessionPaths::from_root(&dir, "empty-one"); p_empty.ensure_dirs().unwrap();
        let p_auto = SessionPaths::from_root(&dir, "worker-monitor"); p_auto.ensure_dirs().unwrap();
        p_auto.save_history(&[serde_json::json!({"role": "user", "content": "[Subagent worker: check logs]"})]).unwrap();
        let (vis, _) = find_sessions(&dir, None, 15).unwrap();
        assert!(vis.iter().any(|s| s.id == "big-sess"));
        assert!(!vis.iter().any(|s| s.id == "empty-one" || s.id == "worker-monitor"));
        let (by_id, _) = find_sessions(&dir, Some("monitor"), 15).unwrap();
        assert_eq!(by_id.first().map(|s| s.id.as_str()), Some("worker-monitor"));
        let (by_prev, _) = find_sessions(&dir, Some("disk-usage"), 15).unwrap();
        assert_eq!(by_prev.first().map(|s| s.id.as_str()), Some("big-sess"));

        // next_session_name: base, base-2, base-3.
        assert_eq!(next_session_name(&dir, None), "chat");
        fs::create_dir_all(dir.join("sessions/chat")).unwrap();
        assert_eq!(next_session_name(&dir, None), "chat-2");
        fs::create_dir_all(dir.join("sessions/chat-2")).unwrap();
        assert_eq!(next_session_name(&dir, None), "chat-3");

        // P0-11: head_fallback flag, bracket-prefixed owner prompts, UNC strip, explicit rebind, and concurrent open_project.
        assert!(peek_history(&p_head.history).head_fallback);
        assert!(!peek_history(&p_big.history).head_fallback);
        let p_brk = SessionPaths::from_root(&dir, "brk-owner"); p_brk.ensure_dirs().unwrap();
        p_brk.save_history(&[serde_json::json!({"role": "user", "content": "[URGENT] fix prod deploy"})]).unwrap();
        assert_eq!(peek_history(&p_brk.history).title(), Some("[URGENT] fix prod deploy"));
        assert_eq!(strip_win_verbatim(PathBuf::from(r"\\?\UNC\srv\share\proj")), PathBuf::from(r"\\srv\share\proj"));
        assert_eq!(strip_win_verbatim(PathBuf::from(r"\\?\C:\work")), PathBuf::from(r"C:\work"));

        let (wa, wb) = (dir.join("a/app"), dir.join("b/app"));
        fs::create_dir_all(&wa).unwrap(); fs::create_dir_all(&wb).unwrap();
        let (st_a, st_b, wa_c, wb_c) = (dir.to_path_buf(), dir.to_path_buf(), canon_or_self(&wa), canon_or_self(&wb));
        let bar = std::sync::Arc::new(std::sync::Barrier::new(2));
        let (b1, b2) = (bar.clone(), bar.clone());
        let t1 = std::thread::spawn(move || { b1.wait(); SessionPaths::open_project(&st_a, wa_c).unwrap() });
        let t2 = std::thread::spawn(move || { b2.wait(); SessionPaths::open_project(&st_b, wb_c).unwrap() });
        let (pa, pb) = (t1.join().unwrap(), t2.join().unwrap());
        assert_ne!(pa.session_id, pb.session_id, "concurrent same-basename dirs must not collide");
        assert_ne!(pa.bound_workspace(), pb.bound_workspace());
        // Explicit -w on an existing bound session updates workspace.txt cleanly.
        let rebound_a = SessionPaths::open(&dir, &pa.session_id, Some(canon_or_self(&wb)), true).unwrap();
        assert_eq!(rebound_a.bound_workspace(), Some(canon_or_self(&wb)));

        // P0-4.1: >55-char project basenames with `tg-` prefix + hash + suffix stay <= 64 chars and never collide after sanitization.
        let long_name = format!("tg-{}", "a".repeat(55));
        let (wl1, wl2) = (dir.join("x").join(&long_name), dir.join("y").join(&long_name));
        fs::create_dir_all(&wl1).unwrap(); fs::create_dir_all(&wl2).unwrap();
        let pl1 = SessionPaths::open_project(&dir, canon_or_self(&wl1)).unwrap();
        let pl2 = SessionPaths::open_project(&dir, canon_or_self(&wl2)).unwrap();
        assert!(pl1.session_id.len() <= 64 && pl2.session_id.len() <= 64 && pl1.session_id != pl2.session_id);
        let next_long = next_session_name(&dir, Some(&wl2));
        assert!(next_long.len() <= 64 && next_long != pl2.session_id && sanitize_session_id(&next_long) == next_long);
    }
}
