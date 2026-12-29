//! Credit-Aware Multi-Pool Hysteresis Router, Generation-Fenced Provider Health Circuit Breaker,
//! Cross-Process Session Locking, and Legacy Rewind-Journal Crash Recovery (0 new crates).

use crate::{
    bash::BashResult,
    diag::strip_volatile,
    memory::fnv1a_64,
    model::{ModelApiError, Protocol, ProviderConfig},
    session::{env_str, now_ms, read_json, sync_parent_dir, write_atomic, write_json_durable, Meter, Pricing, SessionPaths},
};
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{cell::RefCell, collections::{BTreeMap, HashMap, HashSet}, fs::{self, File, OpenOptions}, marker::PhantomData, path::{Path, PathBuf}, thread, time::{Duration, Instant}};

const CACHE_TTL_MS: u64 = 300_000;
const BENIGN_EXIT1_CMDS: &[&str] = &["grep", "rg", "egrep", "fgrep", "ag", "ack", "diff", "cmp", "test", "[", "[[", "which", "type", "command", "pgrep", "find"];

#[derive(Copy, Clone, Debug, Eq, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteMode { #[default] Off, Shadow, Auto }

#[derive(Copy, Clone, Debug, Eq, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tier { #[default] Fast, Frontier }

fn parse_pool_list(raw: &str, sep: &[char]) -> Vec<String> {
    let mut out = Vec::new();
    for s in raw.split(sep).map(str::trim).filter(|s| !s.is_empty()) {
        if !out.iter().any(|x| x == s) { out.push(s.to_owned()); }
    }
    out
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RoutePolicy { pub fast_pool: Vec<String>, pub frontier_pool: Vec<String>, pub mode: RouteMode }

impl RoutePolicy {
    pub fn is_active(&self) -> bool { self.mode != RouteMode::Off && (!self.fast_pool.is_empty() || !self.frontier_pool.is_empty()) }
    pub fn from_env() -> Self { Self::from_args(None, None) }
    pub fn to_wire_route(&self) -> Option<String> {
        match (self.fast_pool.is_empty(), self.frontier_pool.is_empty()) {
            (true, true) => None,
            (false, true) => Some(self.fast_pool.join("|")),
            _ => Some(format!("{},{}", self.fast_pool.join("|"), self.frontier_pool.join("|"))),
        }
    }
    pub fn from_args(route_arg: Option<&str>, mode_arg: Option<&str>) -> Self {
        let (mut fast_pool, mut frontier_pool) = match route_arg.map(str::to_owned).or_else(|| env_str("YOHAKU_ROUTE")) {
            Some(raw) => match raw.split_once(',') {
                Some((a, b)) => (parse_pool_list(a, &['|']), parse_pool_list(b, &['|'])),
                None => (parse_pool_list(&raw, &['|']), Vec::new()),
            },
            None => (Vec::new(), Vec::new()),
        };
        if route_arg.is_none() {
            if let Some(f) = env_str("YOHAKU_ROUTE_FAST") { fast_pool = parse_pool_list(&f, &[',', '|']); }
            if let Some(h) = env_str("YOHAKU_ROUTE_FRONTIER") { frontier_pool = parse_pool_list(&h, &[',', '|']); }
        }
        let has_pool = !fast_pool.is_empty() || !frontier_pool.is_empty();
        let mode = match mode_arg.map(str::to_owned).or_else(|| env_str("YOHAKU_ROUTE_MODE")).as_deref().map(str::trim).map(str::to_ascii_lowercase).as_deref() {
            Some("auto") => RouteMode::Auto,
            Some("shadow") => RouteMode::Shadow,
            Some("off" | "0" | "false" | "none") => RouteMode::Off,
            _ if has_pool => RouteMode::Shadow,
            _ => RouteMode::Off,
        };
        Self { fast_pool, frontier_pool, mode }
    }
}

// ---- Cross-Process Kernel-Managed Session & Health Locks (RAII, thread-reentrant) ----

#[cfg(unix)]
struct HeldLock { refs: usize, file: File }
#[cfg(not(unix))]
struct HeldLock { refs: usize, path: PathBuf }
thread_local! { static HELD_LOCKS: RefCell<HashMap<PathBuf, HeldLock>> = RefCell::new(HashMap::new()); }
pub struct SessionLockGuard { key: PathBuf, _not_send: PhantomData<*const ()> }

impl Drop for SessionLockGuard {
    fn drop(&mut self) {
        HELD_LOCKS.with(|map| {
            let mut m = map.borrow_mut();
            if let Some(entry) = m.get_mut(&self.key) {
                entry.refs = entry.refs.saturating_sub(1);
                if entry.refs == 0 {
                    if let Some(removed) = m.remove(&self.key) {
                        #[cfg(unix)]
                        { let _ = removed.file.unlock(); drop(removed.file); }
                        #[cfg(not(unix))]
                        { let _ = fs::remove_file(removed.path); }
                    }
                }
            }
        });
    }
}

pub fn acquire_session_lock(paths: &SessionPaths, wait_ms: u64) -> Result<SessionLockGuard> {
    acquire_lock_file(&paths.lock_path(), wait_ms, &format!("session '{}' is locked by another active turn", paths.session_id))
}

pub(crate) fn acquire_lock_file(lock_path: &Path, wait_ms: u64, busy_msg: &str) -> Result<SessionLockGuard> {
    if let Some(dir) = lock_path.parent() { fs::create_dir_all(dir)?; }
    let key = lock_path.parent().and_then(|d| fs::canonicalize(d).ok())
        .map_or_else(|| lock_path.to_path_buf(), |d| d.join(lock_path.file_name().unwrap_or_default()));
    if HELD_LOCKS.with(|m| m.borrow_mut().get_mut(&key).is_some_and(|e| { e.refs += 1; true })) {
        return Ok(SessionLockGuard { key, _not_send: PhantomData });
    }
    let deadline = Instant::now() + Duration::from_millis(wait_ms);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let file = OpenOptions::new().create(true).truncate(false).read(true).write(true).mode(0o600).open(lock_path)
            .with_context(|| format!("open lock {}", lock_path.display()))?;
        loop {
            match file.try_lock() {
                Ok(()) => {
                    HELD_LOCKS.with(|m| { m.borrow_mut().insert(key.clone(), HeldLock { refs: 1, file }); });
                    return Ok(SessionLockGuard { key, _not_send: PhantomData });
                }
                Err(fs::TryLockError::WouldBlock) => {
                    if Instant::now() >= deadline { bail!("{busy_msg}"); }
                    thread::sleep(Duration::from_millis(15));
                }
                Err(fs::TryLockError::Error(e)) => return Err(e).with_context(|| format!("lock {}", lock_path.display())),
            }
        }
    }
    #[cfg(not(unix))]
    {
        use std::io::Write;
        loop {
            match OpenOptions::new().write(true).create_new(true).open(lock_path) {
                Ok(mut f) => {
                    let _ = writeln!(f, "{}", std::process::id()); let _ = f.flush();
                    HELD_LOCKS.with(|m| { m.borrow_mut().insert(key.clone(), HeldLock { refs: 1, path: lock_path.to_path_buf() }); });
                    return Ok(SessionLockGuard { key, _not_send: PhantomData });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    if Instant::now() >= deadline { bail!("{busy_msg}"); }
                    thread::sleep(Duration::from_millis(15));
                }
                Err(e) => return Err(e).with_context(|| format!("acquire lock {}", lock_path.display())),
            }
        }
    }
}

// ---- Legacy v0.5.5-v0.6.1 Rewind Journal Crash Recovery ----

#[derive(Deserialize)]
struct LegacyRewindJournal { version: u32, history: Vec<Value>, control: Value, meter: Option<Meter>, provenance_json: Value }

/// Completes any interrupted v1 `rewind-journal.json` transaction safely under the session lock,
/// validating the full legacy schema before writing and failing closed on corrupt/unknown journals.
pub fn recover_pending_rewind(paths: &SessionPaths) -> Result<bool> {
    let jp = paths.rewind_journal_path();
    if !jp.is_file() { return Ok(false); }
    let journal: LegacyRewindJournal = read_json(&jp).context("corrupt rewind-journal.json")?;
    ensure!(journal.version == 1, "unsupported rewind journal version {}", journal.version);
    ensure!(journal.control.as_object().and_then(|o| o.get("version")).and_then(Value::as_u64) == Some(1), "corrupt rewind-journal.json: missing or invalid control.version");
    let ctrl: ControlState = serde_json::from_value(journal.control).context("corrupt rewind-journal.json: invalid control")?;
    ensure!(journal.provenance_json.is_object(), "corrupt rewind-journal.json: invalid provenance");
    ensure!(!journal.history.is_empty() && journal.history.iter().all(|m| m.is_object() && m["role"].as_str().is_some()), "corrupt rewind-journal.json: empty or invalid history");
    ensure!(is_valid_cut_boundary(&journal.history, journal.history.len()), "corrupt rewind-journal.json: invalid message/tool-call pairing");
    ensure!(
        journal.history.last().is_some_and(|m| m["role"].as_str() == Some("user") && m["content"].as_str().is_some_and(|c| c.starts_with("[harness:rewind | ") || c.starts_with("[harness:rewind]"))),
        "corrupt rewind-journal.json: missing user rewind marker"
    );
    write_json_durable(&paths.control_path(), &ctrl, true)?;
    write_json_durable(&paths.history, &journal.history, false)?;
    if let Some(m) = &journal.meter { write_json_durable(&paths.meter, m, false)?; }
    fs::remove_file(&jp).with_context(|| format!("remove {}", jp.display()))?;
    sync_parent_dir(&jp)?;
    Ok(true)
}

// ---- Numerical Primitives: Truncated Geometric First Moment & Dixit-Pindyck Bands ----

pub fn first_geom_moment(p: f64, h: usize) -> f64 {
    let hf = h.max(1) as f64;
    let p = if p.is_finite() { p.clamp(0.0, 1.0) } else { 0.0 };
    if p <= 0.0 { return hf; }
    if p >= 1.0 { return 1.0; }
    let m1 = -(hf * (-p).ln_1p()).exp_m1() / p;
    if m1.is_finite() && m1 >= 0.0 { m1 } else { hf }
}

pub fn solve_w_minus_tanh(sigma: f64) -> f64 {
    if !sigma.is_finite() || sigma <= 0.0 { return 0.0; }
    if sigma < 1e-6 { let u = (3.0 * sigma).cbrt(); let u2 = u * u; return u * (1.0 + (2.0 / 15.0) * u2 + (3.0 / 175.0) * u2 * u2); }
    let mut w = if sigma < 0.25 { (3.0 * sigma).cbrt() + 0.4 * sigma } else { sigma + 1.0 };
    for _ in 0..8 {
        let th = w.tanh(); let denom = th * th;
        if denom < 1e-18 { break; }
        let dw = (w - th - sigma) / denom; w = (w - dw).max(0.0);
        if dw.abs() <= 1e-14 * (1.0 + w) { break; }
    }
    w
}

#[allow(clippy::too_many_arguments)]
pub fn dixit_pindyck_bands(l_tok: u64, c_lo: f64, alpha_lo: f64, chi_lo: f64, c_hi: f64, alpha_hi: f64, chi_hi: f64, h_rem: usize) -> (f64, f64) {
    if !c_lo.is_finite() || !c_hi.is_finite() || !alpha_lo.is_finite() || !alpha_hi.is_finite() { return (0.75, 0.25); }
    let c_scale = c_lo.abs().max(c_hi.abs()).max(1e-12);
    let (cl, ch, lf) = (c_lo.max(0.0) / c_scale, c_hi.max(0.0) / c_scale, (l_tok.max(1024)) as f64 / 1_000_000.0);
    let (phi_lo, phi_hi) = ((cl * (lf + 0.030)).max(1e-9), (ch * (lf + 0.030)).max(1e-9));
    let d_phi = phi_hi - phi_lo;
    if d_phi <= 0.0 { return (-1.0, -2.0); }
    let g_cap = (2.5 * phi_hi).max(d_phi * 1.25);
    let (theta_0, rho_eff) = ((d_phi / g_cap).clamp(0.05, 0.90), 1.0 / (h_rem.max(1) as f64) + 0.03);
    let s_up = (1.0 - chi_hi.clamp(0.0, 1.0)) * (alpha_hi.clamp(1.0, 1000.0) - 1.0) * ch * lf;
    let s_dn = (1.0 - chi_lo.clamp(0.0, 1.0)) * (alpha_lo.clamp(1.0, 1000.0) - 1.0) * cl * lf;
    let (sig_up, sig_dn, beta) = (rho_eff * s_up / g_cap, rho_eff * s_dn / g_cap, (2.0 * rho_eff).sqrt() / 0.15);
    let w = solve_w_minus_tanh(0.5 * beta * (sig_up + sig_dn).max(0.015 * rho_eff));
    let mid = theta_0 + 0.5 * (sig_up - sig_dn);
    let (up, dn) = (mid + w / beta, mid - w / beta);
    if up.is_finite() && dn.is_finite() && up > dn { (up, dn) } else { (0.75, 0.25) }
}

/// Beta(3, 12) survival horizon (conservative +1 sigma upper-hazard bound on remaining rounds).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct SurvivalHorizon { #[serde(default)] pub completions: u32, #[serde(default)] pub continuations: u32 }

impl SurvivalHorizon {
    pub fn observe_continue(&mut self) { self.continuations = self.continuations.saturating_add(1); }
    pub fn observe_complete(&mut self) { self.completions = self.completions.saturating_add(1); }
    pub fn conservative_remaining(self, hard_cap: usize) -> usize {
        let cap = hard_cap.max(1);
        let (a, b) = (3.0 + f64::from(self.completions), 12.0 + f64::from(self.continuations));
        let n = a + b;
        let h_cons = (a / n + ((a * b) / (n * n * (n + 1.0))).sqrt()).clamp(1e-4, 0.95);
        (first_geom_moment(h_cons, cap).round() as usize).clamp(1, cap)
    }
}

// ---- Compact Persistent Router State (backward-compatible with v0.5.5-v0.6.1 control.json) ----

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TierCacheStats { pub observed: bool, pub last_in: u64, pub ratio: f64, pub last_ms: u64, #[serde(default)] pub profile_key: String }

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RouteDecision { pub from: Tier, pub to: Tier, pub mode: RouteMode, pub difficulty: f64, pub theta_up: f64, pub theta_down: f64, pub reason: String, pub applied: bool }

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RouterState {
    pub active: Tier, pub difficulty: f64, pub dwell: u16,
    #[serde(default)] pub shadow_dwell: u16, pub switches: u16,
    #[serde(default)] pub switches_in_window: u16, #[serde(default)] pub hold_streak: u16,
    #[serde(default)] pub last_fail_sig: u64, #[serde(default)] pub fail_repeats: u8,
    pub fast_cache: TierCacheStats, pub frontier_cache: TierCacheStats,
    #[serde(default)] pub last_decision: Option<RouteDecision>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ControlState {
    #[serde(default = "default_v1")] pub version: u32,
    #[serde(default)] pub router: RouterState,
    #[serde(default)] pub horizon: SurvivalHorizon,
    #[serde(skip)] pub corrupt: bool,
}
fn default_v1() -> u32 { 1 }

impl Default for ControlState {
    fn default() -> Self { Self { version: 1, router: RouterState::default(), horizon: SurvivalHorizon::default(), corrupt: false } }
}

impl ControlState {
    pub fn load_or_default(paths: &SessionPaths) -> Self {
        if !paths.control_path().exists() { return Self::default(); }
        match read_json::<Self>(&paths.control_path()) {
            Some(s) if s.version == 1 => s,
            _ => Self { corrupt: true, ..Self::default() },
        }
    }
    pub fn save(&self, paths: &SessionPaths) -> Result<()> { write_json_durable(&paths.control_path(), self, true) }

    pub fn observe_tier_usage(&mut self, tier: Tier, profile_key: &str, input_tokens: u64, cached_tokens: u64) {
        if input_tokens == 0 { return; }
        let slot = match tier { Tier::Fast => &mut self.router.fast_cache, Tier::Frontier => &mut self.router.frontier_cache };
        slot.ratio = (cached_tokens as f64 / input_tokens.max(1) as f64).clamp(0.0, 1.0);
        slot.last_in = input_tokens; slot.observed = true; slot.last_ms = now_ms(); slot.profile_key = profile_key.to_owned();
    }
}

pub fn is_valid_cut_boundary(history: &[Value], cut: usize) -> bool {
    if cut > history.len() || (cut < history.len() && history[cut]["role"].as_str() == Some("tool")) { return false; }
    let mut expected: Option<HashSet<&str>> = None;
    for m in &history[..cut] {
        match m["role"].as_str() {
            Some("assistant") => {
                if expected.as_ref().is_some_and(|s| !s.is_empty()) { return false; }
                match m.get("tool_calls") {
                    None => expected = None,
                    Some(Value::Array(arr)) if arr.is_empty() => expected = None,
                    Some(Value::Array(arr)) => {
                        let mut set = HashSet::with_capacity(arr.len());
                        for c in arr {
                            let Some(id) = c["id"].as_str().filter(|s| !s.trim().is_empty()) else { return false; };
                            if !set.insert(id) { return false; }
                        }
                        expected = Some(set);
                    }
                    Some(_) => return false,
                }
            }
            Some("tool") => {
                let Some(id) = m["tool_call_id"].as_str().filter(|s| !s.trim().is_empty()) else { return false; };
                let Some(set) = expected.as_mut() else { return false; };
                if !set.remove(id) { return false; }
                if set.is_empty() { expected = None; }
            }
            _ => if expected.as_ref().is_some_and(|s| !s.is_empty()) { return false; },
        }
    }
    expected.is_none_or(|s| s.is_empty())
}

// ---- Persisted Generation-Fenced Provider Credit/Quota Health Circuit Breaker ----

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ProviderCooldown {
    pub reason: String, pub until_ms: u64,
    #[serde(default)] pub fails: u32,
    #[serde(default)] pub gen: u64,
    #[serde(default)] pub probe_lease_until_ms: u64,
}

fn provider_health_path(state_dir: &Path) -> PathBuf { state_dir.join("provider-health.json") }
fn provider_health_seq_path(state_dir: &Path) -> PathBuf { state_dir.join(".provider-health.seq") }
pub fn profile_base_name(spec: &str) -> &str { spec.trim().split([':', '@']).next().unwrap_or("").trim() }
pub fn format_health_key(key: &str) -> &str { key.strip_prefix("profile:").or_else(|| key.strip_prefix("spec:")).unwrap_or(key) }

fn load_raw_health_strict(state_dir: &Path) -> Result<BTreeMap<String, ProviderCooldown>> {
    let p = provider_health_path(state_dir);
    match fs::read_to_string(&p) {
        Ok(raw) => serde_json::from_str(&raw).with_context(|| format!("corrupt {}", p.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(e).with_context(|| format!("read {}", p.display())),
    }
}

fn read_health_seq_strict(state_dir: &Path) -> Result<u64> {
    let p = provider_health_seq_path(state_dir);
    match fs::read_to_string(&p) {
        Ok(s) => s.trim().parse::<u64>().with_context(|| format!("corrupt {}", p.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(e) => Err(e).with_context(|| format!("read {}", p.display())),
    }
}

fn next_health_gen(state_dir: &Path, map: &BTreeMap<String, ProviderCooldown>) -> Result<u64> {
    let next = map.values().map(|c| c.gen).max().unwrap_or(0).max(read_health_seq_strict(state_dir)?).saturating_add(1);
    write_atomic(&provider_health_seq_path(state_dir), next.to_string().as_bytes(), true)?;
    Ok(next)
}

pub fn load_provider_health_strict(state_dir: &Path) -> Result<BTreeMap<String, ProviderCooldown>> {
    let now = now_ms();
    let mut map = load_raw_health_strict(state_dir)?;
    map.retain(|_, v| v.until_ms > now);
    Ok(map)
}

pub fn load_provider_health(state_dir: &Path) -> BTreeMap<String, ProviderCooldown> { load_provider_health_strict(state_dir).unwrap_or_default() }

pub fn spec_cooldown_until(health: &BTreeMap<String, ProviderCooldown>, spec: &str, now: u64) -> Option<u64> {
    let trim = spec.trim();
    let a = health.get(&format!("profile:{}", profile_base_name(trim))).filter(|c| c.until_ms > now).map(|c| c.until_ms);
    let b = health.get(&format!("spec:{trim}")).filter(|c| c.until_ms > now).map(|c| c.until_ms);
    a.into_iter().chain(b).max()
}

/// True iff `spec` has neither an active cooldown nor an active probe lease (and health state is readable).
pub fn is_spec_admissible_now(state_dir: &Path, spec: &str, now: u64) -> bool {
    let Ok(map) = load_raw_health_strict(state_dir) else { return false; };
    if read_health_seq_strict(state_dir).is_err() { return false; }
    let trim = spec.trim();
    [format!("profile:{}", profile_base_name(trim)), format!("spec:{trim}")].iter().all(|k| {
        map.get(k).is_none_or(|c| c.until_ms <= now && c.probe_lease_until_ms <= now)
    })
}

pub fn record_provider_failure(state_dir: &Path, spec: &str, err: &ModelApiError) -> Option<(String, u64)> {
    record_provider_failure_fenced(state_dir, spec, err, None)
}

pub fn record_provider_failure_fenced(state_dir: &Path, spec: &str, err: &ModelApiError, admission_gen: Option<u64>) -> Option<(String, u64)> {
    if !err.is_failover_eligible() { return None; }
    let (trim, base) = (spec.trim(), profile_base_name(spec));
    if base.is_empty() { return None; }
    let (key, reason, base_s) = if err.is_quota_exhausted() {
        (format!("profile:{base}"), "quota_exhausted", 7_200u64)
    } else if err.is_auth_error() {
        (format!("profile:{base}"), "auth_error", 900u64)
    } else if err.is_rate_limited() {
        (format!("spec:{trim}"), "rate_limited", err.retry_after_s.unwrap_or(30).clamp(15, 3_600))
    } else {
        (format!("spec:{trim}"), "unavailable", err.retry_after_s.unwrap_or(45).clamp(15, 3_600))
    };
    let Ok(_g) = acquire_lock_file(&state_dir.join(".provider-health.lock"), 1_000, "provider-health lock busy") else {
        return Some((reason.into(), base_s));
    };
    let now = now_ms();
    let Ok(mut map) = load_raw_health_strict(state_dir) else { return Some((reason.into(), base_s)); };
    map.retain(|_, v| v.until_ms.saturating_add(600_000) > now || v.probe_lease_until_ms > now);
    if let Some(g) = admission_gen {
        for k in [format!("profile:{base}"), format!("spec:{trim}")] {
            if let Some(c) = map.get_mut(&k) { if c.gen <= g { c.probe_lease_until_ms = 0; } }
        }
    }
    let prev = map.get(&key);
    let fails = prev.map_or(0, |c| c.fails).saturating_add(1);
    let keep_lease = prev.filter(|c| c.probe_lease_until_ms > now).map_or(0, |c| c.probe_lease_until_ms);
    let cool_s = if reason == "quota_exhausted" { (base_s.saturating_mul(1u64 << (fails.saturating_sub(1).min(2)))).min(21_600) }
        else if reason == "auth_error" { base_s }
        else { err.retry_after_s.unwrap_or_else(|| base_s.saturating_mul(1u64 << (fails.saturating_sub(1).min(3)))).clamp(15, 3_600) };
    let new_until = now.saturating_add(cool_s * 1000);
    let gen = match prev.filter(|p| admission_gen.is_some_and(|g| g < p.gen)).map(|p| p.gen) {
        Some(pg) => pg,
        None => { let Ok(g) = next_health_gen(state_dir, &map) else { return Some((reason.into(), base_s)); }; g }
    };
    let (eff_reason, eff_until, eff_cool_s) = match prev.filter(|p| p.until_ms > new_until) {
        Some(p) => (p.reason.clone(), p.until_ms, p.until_ms.saturating_sub(now).div_ceil(1000).max(cool_s)),
        None => (reason.into(), new_until, cool_s),
    };
    map.insert(key, ProviderCooldown { reason: eff_reason, until_ms: eff_until, fails, gen, probe_lease_until_ms: keep_lease });
    let _ = write_json_durable(&provider_health_path(state_dir), &map, true);
    Some((reason.into(), eff_cool_s))
}

/// Atomically inspects/reserves a single half-open probe lease under `.provider-health.lock`.
/// Fails closed (`None`) on active probe lease (even past cooldown expiry), lock contention, or corrupt/unwritable state.
pub fn try_admit_provider(state_dir: &Path, spec: &str, lease_ms: u64) -> Option<u64> {
    let trim = spec.trim();
    let keys = [format!("profile:{}", profile_base_name(trim)), format!("spec:{trim}")];
    let Ok(_g) = acquire_lock_file(&state_dir.join(".provider-health.lock"), 1_000, "provider-health lock busy") else { return None; };
    let now = now_ms();
    let mut map = load_raw_health_strict(state_dir).ok()?;
    let cur_seq = read_health_seq_strict(state_dir).ok()?;
    if keys.iter().any(|k| map.get(k).is_some_and(|c| c.probe_lease_until_ms > now)) { return None; }
    let active_keys: Vec<String> = keys.into_iter().filter(|k| map.get(k).is_some_and(|c| c.until_ms > now)).collect();
    if active_keys.is_empty() { return Some(map.values().map(|c| c.gen).max().unwrap_or(0).max(cur_seq)); }
    let next_gen = next_health_gen(state_dir, &map).ok()?;
    for k in &active_keys {
        if let Some(c) = map.get_mut(k) { c.gen = next_gen; c.probe_lease_until_ms = now.saturating_add(lease_ms.clamp(5_000, 60_000)); }
    }
    write_json_durable(&provider_health_path(state_dir), &map, true).ok()?;
    Some(next_gen)
}

pub fn record_provider_success(state_dir: &Path, spec: &str, admission_gen: Option<u64>) {
    let Some(g) = admission_gen else { return; };
    let p = provider_health_path(state_dir);
    if !p.exists() { return; }
    let trim = spec.trim();
    let (pkey, skey) = (format!("profile:{}", profile_base_name(trim)), format!("spec:{trim}"));
    let Ok(_g) = acquire_lock_file(&state_dir.join(".provider-health.lock"), 1_000, "provider-health lock busy") else { return; };
    let Ok(mut map) = load_raw_health_strict(state_dir) else { return; };
    let mut changed = false;
    for k in [&pkey, &skey] { if map.get(k).is_some_and(|c| c.gen <= g) { map.remove(k); changed = true; } }
    if changed { let _ = write_json_durable(&p, &map, true); }
}

pub fn clear_provider_health(state_dir: &Path, target: Option<&str>) -> Result<usize> {
    let target_clean = target.map(str::trim).filter(|s| !s.is_empty());
    let (p, seq_p) = (provider_health_path(state_dir), provider_health_seq_path(state_dir));
    if !p.exists() && (target_clean.is_some() || read_health_seq_strict(state_dir).is_ok()) { return Ok(0); }
    let _g = acquire_lock_file(&state_dir.join(".provider-health.lock"), 1_000, "provider-health lock busy")?;
    let mut repaired_seq = 0usize;
    if target_clean.is_none() && read_health_seq_strict(state_dir).is_err() && fs::remove_file(&seq_p).is_ok() { sync_parent_dir(&seq_p)?; repaired_seq = 1; }
    if !p.exists() { return Ok(repaired_seq); }
    let raw = fs::read_to_string(&p).with_context(|| format!("read {}", p.display()))?;
    let mut map: BTreeMap<String, ProviderCooldown> = match serde_json::from_str(&raw) {
        Ok(m) => m,
        Err(_) if target_clean.is_none() => { fs::remove_file(&p)?; sync_parent_dir(&p)?; return Ok(1 + repaired_seq); }
        Err(e) => bail!("corrupt provider-health.json ({e}); run `yohaku model health --reset` without a name to clear"),
    };
    let before = map.len();
    match target_clean {
        Some(t) => map.retain(|k, _| { let fk = format_health_key(k); fk != t && profile_base_name(fk) != t }),
        None => map.clear(),
    }
    let removed = before.saturating_sub(map.len());
    if map.is_empty() {
        match fs::remove_file(&p) { Ok(()) => sync_parent_dir(&p)?, Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}, Err(e) => return Err(e.into()) }
    } else { write_json_durable(&p, &map, true)?; }
    Ok(removed + repaired_seq)
}

// ---- Turn-Boundary Credit-Aware Multi-Pool Hysteresis Router (Zero Workspace Traversal) ----

pub struct SelectedTurnRoute {
    pub provider: ProviderConfig, pub active_tier: Option<Tier>, pub active_spec: Option<String>,
    pub profile_key: Option<String>, pub failover_specs: Vec<(Tier, String)>,
    pub decision: Option<RouteDecision>, pub provider_epoch_suffix: Option<String>,
    pub admission_gen: Option<u64>, pub unavailable_reason: Option<String>,
}

fn fresh_cache_ratio(slot: &TierCacheStats, profile_key: &str, now: u64) -> f64 {
    if slot.observed && slot.profile_key == profile_key && now.saturating_sub(slot.last_ms) <= CACHE_TTL_MS { slot.ratio } else { 0.0 }
}

fn router_cached_rate(p: &Pricing, is_anthropic: bool, fallback: f64) -> f64 {
    if p.is_configured() { p.effective_rates(is_anthropic).2 } else { fallback }
}

pub fn select_turn_provider(
    base: &ProviderConfig, paths: &SessionPaths, providers_dir: &Path, explicit_model_override: Option<&str>,
    policy: &RoutePolicy, max_rounds: usize,
) -> SelectedTurnRoute {
    let abstain = || SelectedTurnRoute { provider: base.clone(), active_tier: None, active_spec: None, profile_key: None, failover_specs: Vec::new(), decision: None, provider_epoch_suffix: None, admission_gen: None, unavailable_reason: None };
    if explicit_model_override.is_some_and(|s| !s.trim().is_empty()) || !policy.is_active() { return abstain(); }
    let Ok(_lock) = acquire_session_lock(paths, 0) else { return abstain(); };
    if recover_pending_rewind(paths).is_err() { return abstain(); }
    let Ok(history) = paths.load_history() else { return abstain(); };
    if !is_valid_cut_boundary(&history, history.len()) { return abstain(); }

    let now = now_ms();
    let health = load_provider_health(&paths.root);
    type PoolCand = (String, ProviderConfig, Option<u64>);
    let resolve_pool = |pool: &[String]| -> Vec<PoolCand> {
        let mut out: Vec<PoolCand> = Vec::new();
        for spec in pool {
            if out.iter().any(|(s, _, _)| s == spec) { continue; }
            if let Ok(cfg) = ProviderConfig::resolve_saved_profile_strict(spec, providers_dir, env_str) {
                out.push((spec.clone(), cfg, spec_cooldown_until(&health, spec, now)));
            }
        }
        out
    };
    let (fast_cands, front_cands) = (resolve_pool(&policy.fast_pool), resolve_pool(&policy.frontier_pool));
    if fast_cands.is_empty() && front_cands.is_empty() { return abstain(); }

    let mut st = ControlState::load_or_default(paths);
    if st.corrupt { return abstain(); }
    let l_tok = paths.load_meter().last_context_tokens.max(4_096);
    let pkey_of = |c: &ProviderConfig| format!("{:?}|{}|{}", c.protocol, c.url, c.model);
    fn pick_rep(cands: &[PoolCand]) -> Option<&ProviderConfig> {
        cands.iter().find(|(_, _, u)| u.is_none()).or_else(|| cands.iter().min_by_key(|(_, _, u)| u.unwrap_or(u64::MAX))).map(|(_, c, _)| c)
    }
    let (theta_up, theta_down) = match (pick_rep(&fast_cands), pick_rep(&front_cands)) {
        (Some(fc), Some(hc)) => {
            let (fa, ha) = (fc.protocol == Protocol::Anthropic, hc.protocol == Protocol::Anthropic);
            dixit_pindyck_bands(
                l_tok, router_cached_rate(&fc.pricing, fa, 0.20), fc.pricing.asymmetry_alpha(fa), fresh_cache_ratio(&st.router.fast_cache, &pkey_of(fc), now),
                router_cached_rate(&hc.pricing, ha, 1.00), hc.pricing.asymmetry_alpha(ha), fresh_cache_ratio(&st.router.frontier_cache, &pkey_of(hc), now),
                st.horizon.conservative_remaining(max_rounds),
            )
        }
        _ => (0.75, 0.25),
    };
    let applied = policy.mode == RouteMode::Auto;
    let eff_dwell = if applied { st.router.dwell } else { st.router.shadow_dwell.max(st.router.dwell) };
    let (cur, u, can_switch) = (st.router.active, st.router.difficulty, eff_dwell >= 2 && st.router.switches_in_window < 6);
    let (desired_tier, mut reason) = if fast_cands.is_empty() { (Tier::Frontier, "frontier_only_pool".into()) }
        else if front_cands.is_empty() { (Tier::Fast, "fast_only_pool".into()) }
        else if cur == Tier::Fast && u > theta_up && can_switch { (Tier::Frontier, format!("u={u:.2}>theta_up={theta_up:.2} (L={}k)", l_tok / 1000)) }
        else if cur == Tier::Frontier && u < theta_down && can_switch { (Tier::Fast, format!("u={u:.2}<theta_down={theta_down:.2} (L={}k)", l_tok / 1000)) }
        else { (cur, format!("hold u={u:.2} band=[{theta_down:.2},{theta_up:.2}] dwell={eff_dwell}")) };

    let ordered_pools: [(Tier, &[PoolCand]); 2] = match desired_tier {
        Tier::Fast => [(Tier::Fast, &fast_cands), (Tier::Frontier, &front_cands)],
        Tier::Frontier => [(Tier::Frontier, &front_cands), (Tier::Fast, &fast_cands)],
    };
    let (mut healthy, mut cooled, mut seen) = (Vec::new(), Vec::new(), HashSet::new());
    for (rank, (t, pool)) in ordered_pools.iter().enumerate() {
        for (spec, cfg, until) in *pool {
            if !seen.insert(spec.as_str()) { continue; }
            match *until {
                None => healthy.push((*t, spec.clone(), cfg.clone(), false)),
                Some(u) => cooled.push((u, rank, *t, spec.clone(), cfg.clone())),
            }
        }
    }
    cooled.sort_by_key(|(u, r, _, _, _)| (*u, *r));
    let ranked = healthy.into_iter().chain(cooled.into_iter().map(|(_, _, t, s, c)| (t, s, c, true)));
    let picked = if applied {
        ranked.filter_map(|(t, s, c, pr)| try_admit_provider(&paths.root, &s, 30_000).map(|g| (t, s, c, pr, Some(g)))).next()
    } else {
        ranked.map(|(t, s, c, pr)| (t, s, c, pr, None)).next()
    };
    let Some((target, chosen_spec, chosen_cfg, is_probe, admission_gen)) = picked else {
        return SelectedTurnRoute { unavailable_reason: applied.then(|| "all routed providers are cooled down with active probes in progress; retry shortly".into()), ..abstain() };
    };
    if is_probe { reason.push_str(if target != desired_tier { " (earliest half-open probe)" } else { " (half-open probe)" }); }
    else if target != desired_tier { reason.push_str(" (preferred pool cooled -> fallback)"); }

    let dec = RouteDecision { from: cur, to: target, mode: policy.mode, difficulty: u, theta_up, theta_down, reason, applied };
    if applied {
        if target != cur {
            st.router.active = target; st.router.dwell = 0; st.router.hold_streak = 0;
            st.router.switches = st.router.switches.saturating_add(1);
            st.router.switches_in_window = st.router.switches_in_window.saturating_add(1);
        } else {
            st.router.dwell = st.router.dwell.saturating_add(1); st.router.hold_streak = st.router.hold_streak.saturating_add(1);
            if st.router.hold_streak >= 4 && st.router.switches_in_window > 0 { st.router.hold_streak = 0; st.router.switches_in_window -= 1; }
        }
    } else if target != cur { st.router.shadow_dwell = 0; } else { st.router.shadow_dwell = st.router.shadow_dwell.saturating_add(1); }
    st.router.last_decision = Some(dec.clone());
    let _ = st.save(paths);

    if applied {
        let pkey = pkey_of(&chosen_cfg);
        let suffix = format!("{}-{}", match target { Tier::Fast => "fast", Tier::Frontier => "frontier" }, chosen_spec.replace([':', '@'], "-"));
        let failover_pools: [(Tier, &[PoolCand]); 2] = match target {
            Tier::Fast => [(Tier::Fast, &fast_cands), (Tier::Frontier, &front_cands)],
            Tier::Frontier => [(Tier::Frontier, &front_cands), (Tier::Fast, &fast_cands)],
        };
        let mut failover_specs: Vec<(Tier, String)> = Vec::new();
        for (t, pool) in failover_pools {
            for (s, _, until) in pool {
                if s != &chosen_spec && until.is_none() && !failover_specs.iter().any(|(_, x)| x == s) { failover_specs.push((t, s.clone())); }
            }
        }
        SelectedTurnRoute { provider: chosen_cfg, active_tier: Some(target), active_spec: Some(chosen_spec), profile_key: Some(pkey), failover_specs, decision: Some(dec), provider_epoch_suffix: Some(suffix), admission_gen, unavailable_reason: None }
    } else {
        SelectedTurnRoute { provider: base.clone(), active_tier: None, active_spec: None, profile_key: None, failover_specs: Vec::new(), decision: Some(dec), provider_epoch_suffix: None, admission_gen: None, unavailable_reason: None }
    }
}

// ---- Lightweight Live Router Observer (Active Only When Routing Is Configured) ----

fn simple_cmd_verb(cmd: &str) -> Option<&str> {
    let t = cmd.trim();
    if t.is_empty() || t.contains(['&', ';', '|', '\n']) { return None; }
    for seg in t.split_whitespace() {
        if seg.contains('=') && !seg.starts_with('-') { continue; }
        let base = seg.rsplit('/').next().unwrap_or(seg);
        if !matches!(base, "env" | "sudo" | "time" | "nice" | "nohup") { return Some(base); }
    }
    None
}

pub struct RouterEngine {
    pub enabled: bool, pub active_tier: Option<Tier>, pub profile_key: Option<String>, pub state: ControlState,
}

impl RouterEngine {
    pub fn load_or_new(paths: &SessionPaths, route_policy: &RoutePolicy, active_tier: Option<Tier>, profile_key: Option<String>) -> Self {
        let enabled = route_policy.is_active();
        let state = if enabled { ControlState::load_or_default(paths) } else { ControlState::default() };
        Self { enabled, active_tier, profile_key, state }
    }

    pub fn observe_model_usage(&mut self, input_tokens: u64, cached_tokens: u64) {
        if let (true, Some(tier), Some(pkey)) = (self.enabled, self.active_tier, self.profile_key.as_deref()) {
            self.state.observe_tier_usage(tier, pkey, input_tokens, cached_tokens);
        }
    }

    pub fn observe_tool_round(&mut self, outcomes: &[(&str, Result<&BashResult, &str>)], edit_reverted: bool) {
        if !self.enabled || outcomes.is_empty() || outcomes.iter().all(|(_, r)| matches!(r, Ok(b) if b.cancelled)) { return; }
        self.state.horizon.observe_continue();
        let (mut any_fail, mut any_timeout, mut any_trunc, mut fail_sig) = (false, false, false, 0u64);
        for &(cmd, res) in outcomes {
            match res {
                Ok(b) => {
                    if b.cancelled { continue; }
                    any_trunc |= b.truncated_log.is_some();
                    if b.timed_out { any_fail = true; any_timeout = true; }
                    else if b.exit_code != 0 && !(b.exit_code == 1 && simple_cmd_verb(cmd).is_some_and(|v| BENIGN_EXIT1_CMDS.contains(&v))) {
                        any_fail = true;
                        let line = b.output.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or(&b.output);
                        let mut norm = String::new(); strip_volatile(line, 160, &mut norm);
                        fail_sig = fnv1a_64(norm.as_bytes());
                    }
                }
                Err(e) => { any_fail = true; fail_sig = fnv1a_64(e.as_bytes()); }
            }
        }
        if fail_sig != 0 && fail_sig == self.state.router.last_fail_sig {
            self.state.router.fail_repeats = self.state.router.fail_repeats.saturating_add(1);
        } else if fail_sig != 0 {
            self.state.router.last_fail_sig = fail_sig; self.state.router.fail_repeats = 1;
        } else {
            self.state.router.last_fail_sig = 0; self.state.router.fail_repeats = 0;
        }
        let (f, t, x) = (if any_fail { 1.0 } else { 0.0 }, if any_timeout { 1.0 } else { 0.0 }, if any_trunc || edit_reverted { 1.0 } else { 0.0 });
        let r = if self.state.router.fail_repeats >= 2 { 1.0 - 0.5_f64.powi(i32::from(self.state.router.fail_repeats - 1).min(8)) } else { 0.0 };
        let z = 1.0 - (1.0 - 0.20 * f) * (1.0 - 0.70 * r) * (1.0 - 0.40 * t) * (1.0 - 0.50 * x);
        let lam = if z >= self.state.router.difficulty { 0.55 } else { 0.25 };
        self.state.router.difficulty = (self.state.router.difficulty + lam * (z - self.state.router.difficulty)).clamp(0.0, 1.0);
    }

    pub fn observe_turn_complete(&mut self) { if self.enabled { self.state.horizon.observe_complete(); } }
    pub fn persist(&self, paths: &SessionPaths) { if self.enabled && !self.state.corrupt { let _ = self.state.save(paths); } }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{model::build_profile_env_lines, test_util::{mock_provider, TempDir}};
    use serde_json::json;

    #[test]
    fn dixit_pindyck_puiseux_cheaper_frontier_geom_moment_and_zero_pricing_parity() {
        for &sig in &[0.0, 1e-24, 1e-12, 1e-6, 1e-5, 0.01, 0.5, 50.0, 1000.0] {
            let w = solve_w_minus_tanh(sig);
            if sig >= 1e-6 { assert!((w - w.tanh() - sig).abs() <= 1e-13 * (1.0 + sig), "sig={sig} w={w}"); }
            else if sig > 0.0 { let u = (3.0 * sig).cbrt(); assert!((w - u * (1.0 + 2.0 * u * u / 15.0 + 3.0 * u.powi(4) / 175.0)).abs() < 1e-15); }
        }
        let (u_cheap, d_cheap) = dixit_pindyck_bands(50_000, 2.0, 10.0, 0.0, 1.0, 10.0, 0.0, 20);
        assert!(0.0 > u_cheap && u_cheap > d_cheap);
        let (u0, d0) = dixit_pindyck_bands(100_000, 0.25, 1.0, 1.0, 1.0, 1.0, 1.0, 20);
        assert!(u0 > d0);
        let (uh, dh) = dixit_pindyck_bands(2_000_000, 0.2, 10.0, 0.0, 1e308, 12.5, 0.0, 20);
        assert!(uh.is_finite() && dh.is_finite() && uh > dh);
        let m1 = first_geom_moment(1e-18, 1_000_000_000_000_000_000);
        assert!((m1 - 6.3212055883e17).abs() / 6.3212055883e17 < 1e-8);
        // Explicit zero cached price stays 0.0 in BOTH metering and router effective_rates:
        let p_zero = Pricing { input_per_m: Some(2.0), cached_per_m: Some(0.0), ..Default::default() };
        assert_eq!(router_cached_rate(&p_zero, false, 0.20), 0.0);
        let p_no_cache = Pricing { input_per_m: Some(2.0), ..Default::default() };
        assert_eq!(router_cached_rate(&p_no_cache, false, 0.20), 2.0);
        assert!((router_cached_rate(&p_no_cache, true, 0.20) - 0.20).abs() < 1e-12);
    }

    #[test]
    fn boundaries_reentrant_lock_and_legacy_rewind_journal_recovery() {
        for bad in [
            vec![json!({"role": "assistant", "content": "", "tool_calls": null})],
            vec![json!({"role": "assistant", "content": "", "tool_calls": "bad"})],
            vec![json!({"role": "assistant", "content": "", "tool_calls": [{"name": "bash"}]})],
            vec![json!({"role": "assistant", "content": "", "tool_calls": [{"id": "   ", "name": "bash"}]})],
            vec![json!({"role": "tool", "tool_call_id": "c1", "content": "x"})],
            vec![json!({"role": "assistant", "content": "", "tool_calls": [{"id": "c1"}]}), json!({"role": "tool", "tool_call_id": "c1", "content": "a"}), json!({"role": "tool", "tool_call_id": "c1", "content": "b"})],
            vec![json!({"role": "assistant", "content": "", "tool_calls": [{"id": "c1"}]}), json!({"role": "user", "content": "hi"}), json!({"role": "tool", "tool_call_id": "c1", "content": "a"})],
        ] {
            assert!(!is_valid_cut_boundary(&bad, bad.len()), "accepted malformed boundary: {bad:?}");
        }
        let dir = TempDir::new("yh-ctrl-lock");
        let paths = SessionPaths::from_root(&dir, "s1");
        paths.ensure_dirs().unwrap();
        let p_lock = paths.clone();
        let (tx_locked, rx_locked) = std::sync::mpsc::channel();
        let (tx_rel, rx_rel) = std::sync::mpsc::channel();
        let holder = thread::spawn(move || {
            let g_outer = acquire_session_lock(&p_lock, 0).unwrap();
            let g_inner = acquire_session_lock(&p_lock, 0).unwrap();
            drop(g_outer);
            let _ = tx_locked.send(());
            let _ = rx_rel.recv();
            drop(g_inner);
        });
        rx_locked.recv().unwrap();
        assert!(acquire_session_lock(&paths, 0).is_err());
        let _ = tx_rel.send(());
        holder.join().unwrap();
        assert!(acquire_session_lock(&paths, 0).is_ok());

        // Legacy v0.5.5-v0.6.1 rewind-journal.json (actual "[harness:rewind | epistemic msg #...]" format) recovers idempotently and fails closed on corrupt/malformed journals:
        let j_hist = vec![json!({"role": "user", "content": "Keep"}), json!({"role": "user", "content": "[harness:rewind | epistemic msg #1/2]\nWORLD_REALITY: ok\nSUMMARY: rolled back"})];
        let j_meter = Meter { last_context_tokens: 1234, ..Meter::default() };
        write_json_durable(&paths.rewind_journal_path(), &json!({"version": 1, "history": j_hist, "control": ControlState::default(), "meter": j_meter, "provenance_json": {}}), true).unwrap();
        assert!(recover_pending_rewind(&paths).unwrap());
        assert!(!recover_pending_rewind(&paths).unwrap()); // idempotent
        assert_eq!((paths.load_history().unwrap(), paths.load_meter().last_context_tokens), (j_hist.clone(), 1234));
        assert!(!paths.rewind_journal_path().exists());
        fs::write(paths.rewind_journal_path(), r#"{"version":99,"history":[]}"#).unwrap();
        assert!(recover_pending_rewind(&paths).is_err());
        let _ = fs::remove_file(paths.rewind_journal_path());
        // Malformed legacy journals (empty, bad control.version, orphaned tool, non-user marker, missing marker) fail closed without clobbering history.json:
        let bad_ctrl = ControlState { version: 99, ..ControlState::default() };
        for bad in [
            json!({"version": 1, "history": []}),
            json!({"version": 1, "history": [{"role": "user", "content": "no marker"}], "control": ControlState::default(), "meter": null, "provenance_json": {}}),
            json!({"version": 1, "history": j_hist, "control": bad_ctrl, "meter": null, "provenance_json": {}}),
            json!({"version": 1, "history": j_hist, "control": {}, "meter": null, "provenance_json": {}}),
            json!({"version": 1, "history": [{"role": "user", "content": "x"}, {"role": "assistant", "content": "[harness:rewind | bad role]"}], "control": ControlState::default(), "meter": null, "provenance_json": {}}),
            json!({"version": 1, "history": [{"role": "tool", "tool_call_id": "orphan", "content": "y"}, {"role": "user", "content": "[harness:rewind | orphan]"}], "control": ControlState::default(), "meter": null, "provenance_json": {}}),
        ] {
            write_json_durable(&paths.rewind_journal_path(), &bad, true).unwrap();
            assert!(recover_pending_rewind(&paths).is_err(), "malformed legacy journal must fail closed: {bad}");
            assert_eq!(paths.load_history().unwrap(), j_hist, "valid history must remain untouched");
            assert!(paths.rewind_journal_path().exists(), "failed journal must not be deleted");
            let _ = fs::remove_file(paths.rewind_journal_path());
        }
    }

    #[test]
    fn router_shadow_isolation_endpoint_ttl_binding_switch_decay_and_corrupt_history_abstention() {
        let dir = TempDir::new("yh-ctrl-rt");
        let paths = SessionPaths::from_root(&dir, "r1");
        paths.ensure_dirs().unwrap();
        let pdir = dir.join("providers");
        crate::model::save_provider_profile(&pdir, "fast", &build_profile_env_lines("openai_compat", Some("m"), Some("sk-f"), Some("https://a.example/v1"), None).unwrap()).unwrap();
        crate::model::save_provider_profile(&pdir, "frontier", &build_profile_env_lines("anthropic", Some("m-hi"), Some("sk-h"), None, None).unwrap()).unwrap();
        let base = mock_provider("http://127.0.0.1:1/v1/chat/completions", "base-m");

        fs::write(&paths.history, "{not json").unwrap();
        let pol_auto = RoutePolicy { fast_pool: vec!["fast".into()], frontier_pool: vec!["frontier".into()], mode: RouteMode::Auto };
        assert!(select_turn_provider(&base, &paths, &pdir, None, &pol_auto, 20).decision.is_none());
        paths.save_history(&[json!({"role": "user", "content": "ok"})]).unwrap();

        let mut st = ControlState::default();
        st.router.difficulty = 0.99; st.router.dwell = 0; st.router.switches_in_window = 3;
        st.save(&paths).unwrap();
        let pol_sh = RoutePolicy { fast_pool: vec!["fast".into()], frontier_pool: vec!["frontier".into()], mode: RouteMode::Shadow };
        let _ = select_turn_provider(&base, &paths, &pdir, None, &pol_sh, 20);
        let _ = select_turn_provider(&base, &paths, &pdir, None, &pol_sh, 20);
        let sel_sh = select_turn_provider(&base, &paths, &pdir, None, &pol_sh, 20);
        assert!(sel_sh.active_tier.is_none() && sel_sh.decision.as_ref().is_some_and(|d| d.to == Tier::Frontier && !d.applied));
        let st_after_sh = ControlState::load_or_default(&paths);
        assert_eq!((st_after_sh.router.active, st_after_sh.router.dwell, st_after_sh.router.switches_in_window), (Tier::Fast, 0, 3));

        let now = now_ms();
        let slot = TierCacheStats { observed: true, last_in: 50_000, ratio: 0.9, last_ms: now, profile_key: "OpenAiCompat|https://a.example/v1/chat/completions|m".into() };
        assert_eq!(fresh_cache_ratio(&slot, "OpenAiCompat|https://a.example/v1/chat/completions|m", now), 0.9);
        assert_eq!(fresh_cache_ratio(&slot, "OpenAiCompat|https://b.example/v1/chat/completions|m", now), 0.0);
        assert_eq!(fresh_cache_ratio(&slot, "OpenAiCompat|https://a.example/v1/chat/completions|m", now + CACHE_TTL_MS + 1), 0.0);

        let mut st_dec = ControlState::default();
        st_dec.router.difficulty = 0.0; st_dec.router.switches_in_window = 6;
        st_dec.save(&paths).unwrap();
        for _ in 0..4 { let _ = select_turn_provider(&base, &paths, &pdir, None, &pol_auto, 20); }
        assert_eq!(ControlState::load_or_default(&paths).router.switches_in_window, 5);

        // All-cancelled tool batch must NOT decay difficulty or clear fail_repeats.
        let mut eng = RouterEngine::load_or_new(&paths, &pol_auto, Some(Tier::Fast), Some("k".into()));
        eng.state.router.difficulty = 0.8; eng.state.router.fail_repeats = 3; eng.state.router.last_fail_sig = 42;
        let canc = BashResult { exit_code: -1, timed_out: false, cancelled: true, duration_ms: 1, output: String::new(), truncated_log: None, stdout_path: None, stderr_path: None, stdout_bytes: 0, stderr_bytes: 0, bg_process_alive: false, killed_by_signal: None };
        eng.observe_tool_round(&[("sleep 10", Ok(&canc))], false);
        assert_eq!((eng.state.router.difficulty, eng.state.router.fail_repeats, eng.state.router.last_fail_sig), (0.8, 3, 42));
    }

    #[test]
    fn credit_health_classification_scoped_keys_earliest_probe_and_corrupt_reset() {
        let mk = |status, body: &str| ModelApiError { status, body: body.into(), retry_after_s: None };
        let cases: &[(_, &str, bool, bool, bool, bool, bool)] = &[
            (402, "insufficient credit balance", true, false, false, false, true),
            (429, "You exceeded your current quota, please check your plan and billing details", true, false, false, false, true),
            (429, "spending_limit reached for workspace", true, false, false, false, true),
            (400, "billing_not_active on account", true, false, false, false, true),
            (429, r#"{"error":{"code":429,"message":"Quota exceeded for quota metric 'Generate Content API requests per minute'","status":"RESOURCE_EXHAUSTED"}}"#, false, true, false, false, true),
            (401, "invalid_api_key", false, false, true, false, true),
            (403, "Your request was blocked by content policy safety filter", false, false, false, true, false),
            (400, "maximum context length exceeded", false, false, false, false, false),
        ];
        for &(st, body, q, rl, au, pol, fo) in cases {
            let e = mk(st, body);
            assert_eq!((e.is_quota_exhausted(), e.is_rate_limited(), e.is_auth_error(), e.is_policy_rejection(), e.is_failover_eligible()), (q, rl, au, pol, fo), "case: {st} {body}");
        }

        let dir = TempDir::new("yh-health");
        let pdir = dir.join("providers");
        let paths = SessionPaths::from_root(&dir, "h1");
        paths.ensure_dirs().unwrap();
        paths.save_history(&[json!({"role": "user", "content": "hi"})]).unwrap();
        for (name, m) in [("p1", "m1"), ("p2", "m2"), ("p3", "m3")] {
            crate::model::save_provider_profile(&pdir, name, &build_profile_env_lines("openai_compat", Some(m), Some("sk-x"), Some("https://e.example/v1"), None).unwrap()).unwrap();
        }
        assert!(record_provider_failure(&dir, "p1:fast", &mk(429, "rate limit per minute")).is_some());
        let h = load_provider_health_strict(&dir).unwrap();
        assert!(h.contains_key("spec:p1:fast") && spec_cooldown_until(&h, "p1:fast", now_ms()).is_some() && spec_cooldown_until(&h, "p1:other", now_ms()).is_none());
        assert!(record_provider_failure(&dir, "p1:fast", &mk(402, "insufficient_quota")).is_some());
        let h2 = load_provider_health(&dir);
        assert!(h2.contains_key("profile:p1") && spec_cooldown_until(&h2, "p1:other", now_ms()).is_some());

        let g1 = try_admit_provider(&dir, "p1:fast", 30_000).unwrap();
        assert!(try_admit_provider(&dir, "p1:fast", 30_000).is_none());
        // Stale older-generation success must NOT clear a newer cooldown, and delayed shorter failure must NOT clear probe lease or shorten a longer cooldown!
        record_provider_success(&dir, "p1:fast", Some(g1.saturating_sub(1)));
        assert!(!load_provider_health(&dir).is_empty(), "stale success must not clear newer cooldown");
        let long_429 = ModelApiError { status: 429, body: "rate limit per minute".into(), retry_after_s: Some(3_600) };
        assert!(record_provider_failure_fenced(&dir, "p1:fast", &long_429, Some(g1)).is_some());
        let g2 = try_admit_provider(&dir, "p1:fast", 30_000).unwrap();
        let before_until = load_provider_health_strict(&dir).unwrap()["spec:p1:fast"].until_ms;
        let short_503 = ModelApiError { status: 503, body: "unavailable".into(), retry_after_s: Some(15) };
        assert!(record_provider_failure_fenced(&dir, "p1:fast", &short_503, Some(g2.saturating_sub(1))).is_some());
        let after = load_provider_health_strict(&dir).unwrap();
        assert!(after["spec:p1:fast"].until_ms >= before_until, "delayed 503 must not shorten 3600s 429 cooldown");
        assert!(after["spec:p1:fast"].probe_lease_until_ms > now_ms(), "delayed failure must preserve newer probe lease");
        // Even a delayed failure with a LONGER cooldown must NOT advance gen past the newer probe's gen!
        let longer_429 = ModelApiError { status: 429, body: "rate limit per minute".into(), retry_after_s: Some(3_600) };
        let mut short_lease = load_raw_health_strict(&dir).unwrap();
        short_lease.get_mut("spec:p1:fast").unwrap().until_ms = now_ms() + 10_000;
        write_json_durable(&provider_health_path(&dir), &short_lease, true).unwrap();
        assert!(record_provider_failure_fenced(&dir, "p1:fast", &longer_429, Some(g2.saturating_sub(1))).is_some());
        assert_eq!(load_raw_health_strict(&dir).unwrap()["spec:p1:fast"].gen, g2, "stale longer failure must preserve newer probe gen");
        assert!(try_admit_provider(&dir, "p1:fast", 30_000).is_none(), "active probe lease must block concurrent probes");
        // Active probe lease survives cooldown expiry AND reports non-admissible for fast-failover!
        let mut leased = load_provider_health_strict(&dir).unwrap();
        leased.get_mut("spec:p1:fast").unwrap().until_ms = now_ms().saturating_sub(1000);
        write_json_durable(&provider_health_path(&dir), &leased, true).unwrap();
        assert!(!is_spec_admissible_now(&dir, "p1:fast", now_ms()), "expired cooldown with active probe lease is NOT immediately admissible");
        assert!(try_admit_provider(&dir, "p1:fast", 30_000).is_none(), "active probe lease must survive cooldown expiry");
        record_provider_success(&dir, "p1:fast", Some(g2));
        assert!(load_provider_health(&dir).is_empty());

        let now = now_ms();
        write_json_durable(&provider_health_path(&dir), &BTreeMap::from([
            ("profile:p1".to_owned(), ProviderCooldown { reason: "quota_exhausted".into(), until_ms: now + 7_200_000, fails: 1, gen: 1, probe_lease_until_ms: 0 }),
            ("spec:p2".to_owned(), ProviderCooldown { reason: "rate_limited".into(), until_ms: now + 30_000, fails: 1, gen: 2, probe_lease_until_ms: 0 }),
            ("profile:p3".to_owned(), ProviderCooldown { reason: "quota_exhausted".into(), until_ms: now + 3_600_000, fails: 1, gen: 3, probe_lease_until_ms: 0 }),
        ]), true).unwrap();
        let pol = RoutePolicy::from_args(Some("p1,p2|p3"), Some("auto"));
        let sel = select_turn_provider(&mock_provider("http://127.0.0.1:1/v1/chat/completions", "base"), &paths, &pdir, None, &pol, 10);
        assert_eq!(sel.active_spec.as_deref(), Some("p2"));

        fs::write(provider_health_path(&dir), "{broken json").unwrap();
        assert!(load_provider_health_strict(&dir).is_err(), "corrupt health file must surface error on strict inspection");
        assert!(clear_provider_health(&dir, Some("p1")).is_err());
        assert_eq!(clear_provider_health(&dir, None).unwrap(), 1);
        assert!(load_provider_health_strict(&dir).unwrap().is_empty());
    }
}
