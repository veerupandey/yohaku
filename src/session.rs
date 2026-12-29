use anyhow::{Context, Result};
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{fs, path::{Path, PathBuf}, sync::OnceLock, time::{Duration, SystemTime, UNIX_EPOCH}};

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
        Self {
            root: state_dir.to_path_buf(), session_id: safe_id, sessions_dir, skills_dir: state_dir.join("skills"),
            workspace: workspace_override.unwrap_or_else(|| session_dir.join("workspace")),
            history: session_dir.join("history.json"), memory: session_dir.join("memory.md"),
            global_memory: state_dir.join("memory.md"), memory_dir: state_dir.join("memory"),
            inbox: session_dir.join("inbox"), outbox: session_dir.join("outbox"), sent: session_dir.join("sent"),
            meter: session_dir.join("meter.json"), runs: session_dir.join("runs"),
            media: session_dir.join("media"), events: session_dir.join("events"), session_dir,
        }
    }

    pub fn last_turn_path(&self) -> PathBuf { self.session_dir.join("last-turn.json") }
    pub fn turn_state_path(&self) -> PathBuf { self.session_dir.join("turn-state.json") }
    pub fn conversation_id_path(&self) -> PathBuf { self.session_dir.join("conversation-id.txt") }
    pub fn control_path(&self) -> PathBuf { self.session_dir.join("control.json") }
    pub fn rewind_journal_path(&self) -> PathBuf { self.session_dir.join("rewind-journal.json") }
    pub fn lock_path(&self) -> PathBuf { self.session_dir.join(".session.lock") }

    pub fn conversation_id(&self) -> String {
        fs::read_to_string(self.conversation_id_path()).ok().map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()).unwrap_or_else(|| self.rotate_conversation_id())
    }

    fn rotate_conversation_id(&self) -> String {
        let id = format!("yohaku-{}-{}", self.session_id, &uuid::Uuid::new_v4().simple().to_string()[..12]);
        let _ = fs::create_dir_all(&self.session_dir);
        let _ = write_atomic(&self.conversation_id_path(), format!("{id}\n").as_bytes(), false);
        id
    }

    pub fn ensure_dirs(&self) -> Result<()> {
        for dir in [&self.root, &self.sessions_dir, &self.skills_dir, &self.memory_dir, &self.session_dir, &self.workspace, &self.inbox, &self.outbox, &self.sent, &self.runs, &self.media, &self.events] {
            fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        }
        for (p, init) in [(&self.history, &b"[]\n"[..]), (&self.memory, &b""[..]), (&self.global_memory, &b""[..])] {
            if !p.exists() { write_atomic(p, init, false)?; }
        }
        Ok(())
    }

    pub fn load_history(&self) -> Result<Vec<Value>> {
        if !self.history.exists() { return Ok(Vec::new()); }
        let raw = fs::read_to_string(&self.history).with_context(|| format!("read {}", self.history.display()))?;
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
        entries.into_iter().map(|e| {
            let dest = self.sent.join(format!("{stamp}-{}", e.file_name().to_string_lossy()));
            fs::rename(e.path(), &dest).with_context(|| format!("move to {}", dest.display()))?;
            Ok(dest)
        }).collect()
    }

    pub fn reset(&self) -> Result<()> {
        let _lock = crate::control::acquire_session_lock(self, 2_000)?;
        write_atomic(&self.history, b"[]\n", false)?;
        write_atomic(&self.memory, b"", false)?;
        let _ = fs::remove_file(self.turn_state_path());
        let _ = fs::remove_file(self.last_turn_path());
        let _ = fs::remove_file(self.control_path());
        let _ = fs::remove_file(self.rewind_journal_path());
        self.rotate_conversation_id();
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
        let in_r = self.input_per_m.filter(|v| v.is_finite() && *v >= 0.0).unwrap_or(0.0);
        let cw_r = self.cache_write_per_m.filter(|v| v.is_finite() && *v >= 0.0).unwrap_or(if is_anthropic { in_r * 1.25 } else { in_r });
        let cached_r = self.cached_per_m.filter(|v| v.is_finite() && *v >= 0.0).unwrap_or(if is_anthropic { in_r * 0.10 } else { in_r });
        let out_r = self.output_per_m.filter(|v| v.is_finite() && *v >= 0.0).unwrap_or(0.0);
        (in_r, cw_r, cached_r, out_r)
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
    pub fn record_model_call(&mut self, input: u64, cached: u64, output: u64, duration_ms: u64) { self.record_model_call_for_protocol(input, 0, cached, output, duration_ms, None, false); }

    pub fn record_model_call_full(&mut self, input: u64, cache_write: u64, cached: u64, output: u64, duration_ms: u64, pricing: Option<&Pricing>) {
        self.record_model_call_for_protocol(input, cache_write, cached, output, duration_ms, pricing, cache_write > 0);
    }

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

    /// Compact model-facing footer appended once per tool batch (full accounting lives in `meter.json` & `/meter`).
    pub fn compact_model_line_with_cache(&self, explicit_window: Option<u64>, msg_count: usize, last_cache_pct: Option<u8>, next_ctx_est: Option<u64>) -> String {
        let shown_ctx = next_ctx_est.unwrap_or(self.last_context_tokens).max(self.last_context_tokens);
        let ctx = match explicit_window.filter(|&w| w > 0) {
            Some(w) => format!("ctx={}k/{}k({}%)", shown_ctx / 1000, w / 1000, ((shown_ctx as f64 / w as f64) * 100.0).round() as u64),
            None => format!("ctx={}k", shown_ctx / 1000),
        };
        let mut s = if msg_count > 0 { format!("{ctx} msgs={msg_count}") } else { ctx };
        if let Some(pct) = last_cache_pct { s.push_str(&format!(" cache={pct}%")); }
        if self.last_output_tokens >= 1000 { s.push_str(&format!(" last_out={}k", self.last_output_tokens / 1000)); }
        if self.pricing_configured && self.estimated_cost_usd > 0.0 { s.push_str(&format!(" est_cost=${:.4}", self.estimated_cost_usd)); }
        if self.context_edits > 0 { s.push_str(&format!(" edits={}", self.context_edits)); }
        if self.compactions > 0 { s.push_str(&format!(" compacts={}", self.compactions)); }
        s
    }

    pub fn summary_line(&self) -> String { self.summary_line_with_window(0, 0) }

    pub fn summary_line_with_window(&self, window: u64, msg_count: usize) -> String {
        let ctx = if window > 0 { format!("ctx={}k/{}k({}%)", self.last_context_tokens / 1000, window / 1000, ((self.last_context_tokens as f64 / window as f64) * 100.0).round() as u64) } else { format!("ctx_tok={}", self.last_context_tokens) };
        let msgs = if msg_count > 0 { format!(" msgs={msg_count}") } else { String::new() };
        let cw = if self.cache_write_tokens > 0 { format!(" cw={}", self.cache_write_tokens) } else { String::new() };
        let cost = if self.pricing_configured && self.estimated_cost_usd > 0.0 { format!(" est_cost=${:.4}", self.estimated_cost_usd) } else { String::new() };
        let mut s = format!("turns={} calls={} tools={} {ctx}{msgs} total_in={} cached={}{cw} out={} wall={:.1}s{cost}", self.turns, self.model_calls, self.tool_calls, self.input_tokens, self.cached_tokens, self.output_tokens, self.elapsed_ms as f64 / 1000.0);
        if self.context_edits > 0 { s.push_str(&format!(" edits={}", self.context_edits)); }
        if self.compactions > 0 { s.push_str(&format!(" compacts={}", self.compactions)); }
        s
    }
}

pub fn list_skills(state_dir: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(state_dir.join("skills")) else { return Vec::new() };
    let mut names: Vec<String> = entries.filter_map(Result::ok).filter(|e| e.path().is_file()).map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| !n.starts_with('.')).collect();
    names.sort();
    names
}

pub fn list_sessions(state_dir: &Path) -> Result<Vec<String>> {
    let dir = state_dir.join("sessions");
    if !dir.is_dir() { return Ok(Vec::new()); }
    let mut items: Vec<(SystemTime, String)> = fs::read_dir(&dir)?.filter_map(Result::ok)
        .filter(|e| e.path().is_dir() && !e.file_name().to_string_lossy().starts_with('_'))
        .map(|e| (e.path().join("history.json").metadata().and_then(|m| m.modified()).unwrap_or(UNIX_EPOCH), e.file_name().to_string_lossy().into_owned())).collect();
    items.sort_by_key(|a| std::cmp::Reverse(a.0));
    Ok(items.into_iter().map(|(_, n)| n).collect())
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
    let explicit = ["YOHAKU_MODEL_PROTOCOL", "YOHAKU_MODEL_URL", "OPENAI_API_KEY", "OPENAI_BASE_URL", "ANTHROPIC_API_KEY", "GEMINI_API_KEY"].iter().any(|k| env_str(k).is_some());
    let Ok(raw) = fs::read_to_string(default_config_dir().join("config.env")) else { return };
    for (key, val) in parse_env_file(&raw) {
        let is_model = ["YOHAKU_MODEL_", "OPENAI_", "ANTHROPIC_", "GEMINI_"].iter().any(|p| key.starts_with(p));
        if (!explicit || !is_model) && std::env::var_os(key).is_none() { std::env::set_var(key, val); }
    }
}

pub fn now_ms() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64) }
pub fn random_token() -> String { format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple()) }

pub fn write_json<T: Serialize + ?Sized>(path: &Path, val: &T, private: bool) -> Result<()> { write_atomic(path, &serde_json::to_vec_pretty(val)?, private) }
pub fn write_json_durable<T: Serialize + ?Sized>(path: &Path, val: &T, private: bool) -> Result<()> { write_atomic_inner(path, &serde_json::to_vec_pretty(val)?, private, true) }

pub fn write_atomic(path: &Path, bytes: &[u8], private: bool) -> Result<()> { write_atomic_inner(path, bytes, private, false) }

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
        plain.record_model_call(100_000, 0, 0, 100);
        plain.record_model_call(0, 0, 50, 100);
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
}
