//! Conflict-Driven Trajectory Control (CDTC) + Dixit-Pindyck Hysteresis Multi-Model Routing.
//! Single bounded execution evidence ledger (`control.json`, 0600, zero new crates):
//! shared bounded workspace scan, typed Evidence DAG + dominator 1-UIP conflict analysis,
//! owner/event-safe journaled epistemic rewind, conditional nogoods, and turn-boundary routing.

use crate::{
    epuc::{hex_encode, sha256, strip_volatile, Authority, LatticeLabel, ProvenanceLedger, Taint},
    memory::fnv1a_64,
    model::{ModelApiError, Protocol, ProviderConfig},
    secrets,
    session::{env_str, floor_char_boundary, now_ms, read_json, sync_parent_dir, write_json_durable, Meter, Pricing, SessionPaths},
};
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{cell::RefCell, collections::{BTreeMap, HashMap, HashSet, VecDeque}, fs::{self, File, OpenOptions}, path::{Path, PathBuf}, thread, time::{Duration, Instant, UNIX_EPOCH}};

const MAX_ROUNDS_STORED: usize = 64;
const MAX_NOGOODS: usize = 16;
const MAX_STRIKE_KEYS: usize = 64;
const MAX_WS_ENTRIES: usize = 2048;
const MAX_HASH_FILE_BYTES: u64 = 512 * 1024;
const MAX_SCAN_HASH_BYTES: u64 = 8 * 1024 * 1024;
const CACHE_TTL_MS: u64 = 300_000;
const EXCLUDED_DIRS: &[&str] = &[".git", ".hg", ".svn", "target", "node_modules", ".venv", "venv", "__pycache__", "dist", "build", ".next", ".cache"];
const BENIGN_EXIT1_CMDS: &[&str] = &["grep", "rg", "egrep", "fgrep", "ag", "ack", "diff", "cmp", "test", "[", "[[", "which", "type", "command", "pgrep", "find"];

#[derive(Copy, Clone, Debug, Eq, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlMode { #[default] Off, Advise }

#[derive(Copy, Clone, Debug, Eq, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteMode { #[default] Off, Shadow, Auto }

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

pub fn parse_control_mode(arg: Option<&str>) -> ControlMode {
    match arg.map(str::to_owned).or_else(|| env_str("YOHAKU_CONTROL")).as_deref().map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        Some("advise" | "on" | "1" | "true") => ControlMode::Advise,
        _ => ControlMode::Off,
    }
}

fn snapshot_content_enabled(paths: &SessionPaths) -> bool {
    paths.is_session_owned_workspace() && matches!(env_str("YOHAKU_SNAPSHOT").as_deref().map(str::to_ascii_lowercase).as_deref(), Some("on" | "1" | "true" | "hash"))
}

// ---- Cross-Process Kernel-Managed Session Lock (RAII, refcounted thread-reentrant) ----

struct HeldLock {
    refs: usize,
    #[cfg(unix)]
    _file: File,
    #[cfg(not(unix))]
    path: PathBuf,
}

thread_local! {
    static HELD_LOCKS: RefCell<HashMap<PathBuf, HeldLock>> = RefCell::new(HashMap::new());
}

pub struct SessionLockGuard { key: PathBuf }

impl Drop for SessionLockGuard {
    fn drop(&mut self) {
        HELD_LOCKS.with(|map| {
            let mut m = map.borrow_mut();
            if let Some(entry) = m.get_mut(&self.key) {
                entry.refs = entry.refs.saturating_sub(1);
                if entry.refs == 0 {
                    if let Some(removed) = m.remove(&self.key) {
                        #[cfg(not(unix))]
                        let _ = fs::remove_file(removed.path);
                        #[cfg(unix)]
                        {
                            use std::os::unix::io::AsRawFd;
                            unsafe { libc::flock(removed._file.as_raw_fd(), libc::LOCK_UN); }
                            drop(removed._file);
                        }
                    }
                }
            }
        });
    }
}

pub fn acquire_session_lock(paths: &SessionPaths, wait_ms: u64) -> Result<SessionLockGuard> {
    acquire_lock_file(&paths.lock_path(), wait_ms, &format!("session '{}' is locked by another active turn or rewind process", paths.session_id))
}

fn acquire_lock_file(lock_path: &Path, wait_ms: u64, busy_msg: &str) -> Result<SessionLockGuard> {
    if let Some(dir) = lock_path.parent() { fs::create_dir_all(dir)?; }
    let key = lock_path.parent().and_then(|d| fs::canonicalize(d).ok())
        .map_or_else(|| lock_path.to_path_buf(), |d| d.join(lock_path.file_name().unwrap_or_default()));
    let reused = HELD_LOCKS.with(|map| {
        if let Some(e) = map.borrow_mut().get_mut(&key) { e.refs += 1; true } else { false }
    });
    if reused { return Ok(SessionLockGuard { key }); }
    let deadline = Instant::now() + Duration::from_millis(wait_ms);
    #[cfg(unix)]
    {
        use std::os::unix::{fs::OpenOptionsExt, io::AsRawFd};
        let file = OpenOptions::new().create(true).truncate(false).read(true).write(true).mode(0o600).open(lock_path)
            .with_context(|| format!("open lock {}", lock_path.display()))?;
        loop {
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                HELD_LOCKS.with(|map| { map.borrow_mut().insert(key.clone(), HeldLock { refs: 1, _file: file }); });
                return Ok(SessionLockGuard { key });
            }
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EWOULDBLOCK) || err.raw_os_error() == Some(libc::EAGAIN) {
                if Instant::now() >= deadline { bail!("{busy_msg}"); }
                thread::sleep(Duration::from_millis(15));
                continue;
            }
            return Err(err).with_context(|| format!("flock {}", lock_path.display()));
        }
    }
    #[cfg(not(unix))]
    {
        use std::io::Write;
        loop {
            match OpenOptions::new().write(true).create_new(true).open(lock_path) {
                Ok(mut f) => {
                    let _ = writeln!(f, "{}", std::process::id()); let _ = f.flush();
                    HELD_LOCKS.with(|map| { map.borrow_mut().insert(key.clone(), HeldLock { refs: 1, path: lock_path.to_path_buf() }); });
                    return Ok(SessionLockGuard { key });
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

// ---- Bounded Workspace Evidence (shared with EPUC) & 3-Valued Reversibility ----

#[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotCoverage { Complete, Partial }

#[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reversibility { LocalOnly, PotentiallyIrreversible, ConfirmedIrreversible }

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FileEntry { pub len: u64, pub mtime_ns: u128, #[serde(default, skip_serializing_if = "Option::is_none")] pub sha256_hex: Option<String> }

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkspaceSnapshot { pub coverage: SnapshotCoverage, pub entries: BTreeMap<String, FileEntry>, pub skipped_count: u32, pub fingerprint: u64 }

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FileDelta { pub path: String, pub kind: String, pub pre_digest: Option<String>, pub post_digest: Option<String> }

pub fn capture_workspace_snapshot(workspace: &Path, hash_content: bool) -> WorkspaceSnapshot {
    let (mut entries, mut skipped, mut hashed_bytes, mut visited, mut partial) = (BTreeMap::new(), 0u32, 0u64, 0usize, false);
    #[allow(clippy::too_many_arguments)]
    fn walk(base: &Path, dir: &Path, depth: usize, hash_content: bool, visited: &mut usize, entries: &mut BTreeMap<String, FileEntry>, skipped: &mut u32, hashed_bytes: &mut u64, partial: &mut bool) {
        if *visited >= MAX_WS_ENTRIES { *partial = true; return; }
        let Ok(rd) = fs::read_dir(dir) else { *partial = true; *skipped = skipped.saturating_add(1); return; };
        let mut batch = Vec::new();
        for item in rd {
            if *visited >= MAX_WS_ENTRIES { *partial = true; break; }
            *visited += 1;
            let Ok(e) = item else { *partial = true; *skipped = skipped.saturating_add(1); continue; };
            if EXCLUDED_DIRS.contains(&e.file_name().to_string_lossy().as_ref()) { *partial = true; *skipped = skipped.saturating_add(1); continue; }
            batch.push(e);
        }
        batch.sort_by_key(|e| e.file_name());
        for e in batch {
            let path = e.path();
            let Ok(meta) = fs::symlink_metadata(&path) else { *partial = true; *skipped = skipped.saturating_add(1); continue; };
            let ft = meta.file_type();
            if ft.is_symlink() || (!ft.is_file() && !ft.is_dir()) { *partial = true; *skipped = skipped.saturating_add(1); continue; }
            if ft.is_dir() {
                if depth < 4 && *visited < MAX_WS_ENTRIES { walk(base, &path, depth + 1, hash_content, visited, entries, skipped, hashed_bytes, partial); }
                else { *partial = true; *skipped = skipped.saturating_add(1); }
                continue;
            }
            let rel = path.strip_prefix(base).unwrap_or(&path).to_string_lossy().replace('\\', "/");
            let mt = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos());
            let sha256_hex = if hash_content && meta.len() <= MAX_HASH_FILE_BYTES && hashed_bytes.saturating_add(meta.len()) <= MAX_SCAN_HASH_BYTES {
                match fs::read(&path) {
                    Ok(bytes) => {
                        *hashed_bytes = hashed_bytes.saturating_add(bytes.len() as u64);
                        let mut framed = Vec::with_capacity(9 + bytes.len());
                        framed.push(0x00); framed.extend_from_slice(&(bytes.len() as u64).to_le_bytes()); framed.extend_from_slice(&bytes);
                        Some(hex_encode(&sha256(&framed))[..16].to_owned())
                    }
                    Err(_) => { *partial = true; *skipped = skipped.saturating_add(1); None }
                }
            } else { if hash_content { *partial = true; } None };
            entries.insert(rel, FileEntry { len: meta.len(), mtime_ns: mt, sha256_hex });
        }
    }
    walk(workspace, workspace, 0, hash_content, &mut visited, &mut entries, &mut skipped, &mut hashed_bytes, &mut partial);
    let mut fp_buf = Vec::with_capacity(entries.len() * 32);
    for (rel, e) in &entries {
        fp_buf.extend_from_slice(rel.as_bytes()); fp_buf.extend_from_slice(&e.len.to_le_bytes()); fp_buf.extend_from_slice(&e.mtime_ns.to_le_bytes());
        if let Some(h) = &e.sha256_hex { fp_buf.extend_from_slice(h.as_bytes()); }
    }
    WorkspaceSnapshot { coverage: if partial { SnapshotCoverage::Partial } else { SnapshotCoverage::Complete }, fingerprint: fnv1a_64(&fp_buf), entries, skipped_count: skipped }
}

fn entry_digest(e: &FileEntry) -> String { e.sha256_hex.clone().unwrap_or_else(|| format!("m:{}:{}", e.len, e.mtime_ns)) }

pub fn diff_snapshots(pre: &WorkspaceSnapshot, post: &WorkspaceSnapshot) -> (Vec<FileDelta>, bool) {
    let mut deltas = Vec::new();
    for (p, after) in &post.entries {
        match pre.entries.get(p) {
            None => deltas.push(FileDelta { path: p.clone(), kind: "create".into(), pre_digest: None, post_digest: Some(entry_digest(after)) }),
            Some(before) if before != after => deltas.push(FileDelta { path: p.clone(), kind: "modify".into(), pre_digest: Some(entry_digest(before)), post_digest: Some(entry_digest(after)) }),
            _ => {}
        }
    }
    for (p, before) in &pre.entries {
        if !post.entries.contains_key(p) { deltas.push(FileDelta { path: p.clone(), kind: "delete".into(), pre_digest: Some(entry_digest(before)), post_digest: None }); }
    }
    let truncated = deltas.len() > 64; deltas.truncate(64); (deltas, truncated)
}

// ---- Receipt Classification, Benign-Probe Filter & Reversibility ----

#[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome { Success, BenignProbe, Failed, Timeout, Cancelled, Unknown }

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Receipt {
    pub ordinal: u16, pub action_hash: u64, pub diagnostic_hash: u64, pub outcome: Outcome,
    #[serde(default, skip_serializing_if = "String::is_empty")] pub err_snippet: String,
}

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

pub fn classify_receipt(ordinal: u16, cmd: &str, tool_json: &str) -> (Receipt, bool) {
    let parsed = serde_json::from_str::<Value>(tool_json).ok();
    let timed_out = parsed.as_ref().and_then(|v| v["timed_out"].as_bool()).unwrap_or(false);
    let cancelled = parsed.as_ref().and_then(|v| v["cancelled"].as_bool()).unwrap_or(false);
    let output = parsed.as_ref().and_then(|v| v["output"].as_str()).unwrap_or(tool_json);
    let truncated = parsed.as_ref().is_some_and(|v| v.get("truncated_log").is_some()) || output.contains("... [truncated ");
    let exit_opt = parsed.as_ref().and_then(|v| v["exit_code"].as_i64());
    let has_err = parsed.as_ref().is_some_and(|v| v.get("error").is_some());

    let outcome = if cancelled { Outcome::Cancelled }
        else if timed_out { Outcome::Timeout }
        else if tool_json.contains("uncertain side effects") || (exit_opt.is_none() && !has_err) { Outcome::Unknown }
        else if has_err { Outcome::Failed }
        else {
            match exit_opt.unwrap_or(0) {
                0 => Outcome::Success,
                1 if simple_cmd_verb(cmd).is_some_and(|v| BENIGN_EXIT1_CMDS.contains(&v)) => Outcome::BenignProbe,
                _ => Outcome::Failed,
            }
        };
    let mut norm_cmd = String::new(); strip_volatile(cmd, 128, &mut norm_cmd);
    let action_hash = fnv1a_64(norm_cmd.as_bytes());
    let (diagnostic_hash, err_snippet) = if matches!(outcome, Outcome::Failed | Outcome::Timeout) {
        let mut norm_out = String::new();
        let line = output.lines().rev().find(|l| !l.trim().is_empty() && !l.starts_with("[meter]")).unwrap_or(output);
        strip_volatile(line, 160, &mut norm_out);
        let snip = line.trim();
        (fnv1a_64(norm_out.as_bytes()), snip[..floor_char_boundary(snip, 140)].to_owned())
    } else { (0, String::new()) };
    (Receipt { ordinal, action_hash, diagnostic_hash, outcome, err_snippet }, truncated)
}

fn classify_reversibility(paths: &SessionPaths, cmds: &[&str], bg_alive: bool, coverage: SnapshotCoverage) -> (Reversibility, Vec<String>) {
    let (mut reasons, mut confirmed) = (Vec::new(), false);
    if bg_alive { confirmed = true; reasons.push("surviving_bg_process".into()); }
    if paths.outbox.is_dir() && fs::read_dir(&paths.outbox).ok().is_some_and(|mut r| r.next().is_some()) { confirmed = true; reasons.push("outbox_pending".into()); }
    for &c in cmds {
        let lo = c.to_ascii_lowercase();
        if ["git push", "yohaku notify", "yohaku react", "yohaku emit", "yohaku schedule", "yohaku handoff", "ssh ", "scp ", "rsync ", "npm publish", "cargo publish"]
            .iter().any(|k| lo.contains(k))
            || ((lo.contains("curl ") || lo.contains("wget ")) && ["-x post", "-x put", "-x delete", "-x patch", " -d ", "--data"].iter().any(|k| lo.contains(k)))
        { confirmed = true; reasons.push("external_side_effect_cmd".into()); }
        else if lo.contains("$yohaku_secret_") || lo.contains("yohaku_memory") || lo.contains("yohaku_skills") || lo.contains("..") { reasons.push("secret_or_external_path_ref".into()); }
        else if (lo.contains('>') || ["rm ", "mv ", "cp ", "tee ", "chmod ", "chown ", "ln ", "touch ", "truncate ", "dd ", "sed -i"].iter().any(|k| lo.contains(k))) && {
            let noq: String = lo.chars().filter(|c| !matches!(c, '"' | '\'' | '{' | '}')).collect();
            noq.contains(" /") || noq.contains(">/") || noq.contains("~/") || noq.contains("$home")
        } { reasons.push("outside_workspace_path_ref".into()); }
        else if ["python", "node ", "cargo run", "./"].iter().any(|k| lo.contains(k)) { reasons.push("opaque_runtime_exec".into()); }
    }
    if !paths.is_session_owned_workspace() { reasons.push("workspace_override".into()); }
    if coverage == SnapshotCoverage::Partial { reasons.push("partial_snapshot_coverage".into()); }
    reasons.sort(); reasons.dedup();
    let rev = if confirmed { Reversibility::ConfirmedIrreversible } else if !reasons.is_empty() { Reversibility::PotentiallyIrreversible } else { Reversibility::LocalOnly };
    (rev, reasons)
}

fn extract_referenced_paths(cmds_and_outs: &[(&str, &str)], ws_files: &BTreeMap<String, FileEntry>) -> Vec<String> {
    if ws_files.is_empty() { return Vec::new(); }
    let mut basenames: HashMap<&str, &str> = HashMap::new();
    for p in ws_files.keys() { if let Some(b) = p.rsplit('/').next() { basenames.entry(b).and_modify(|v| *v = "").or_insert(p.as_str()); } }
    let mut found = HashSet::new();
    for &(cmd, out) in cmds_and_outs {
        for text in [cmd, &out[..floor_char_boundary(out, 4096)]] {
            for tok in text.split(|c: char| c.is_whitespace() || matches!(c, '\'' | '"' | '`' | ',' | ';' | '(' | ')' | '[' | ']' | '{' | '}')) {
                let clean = tok.trim_start_matches("./").split(':').next().unwrap_or("");
                if clean.is_empty() { continue; }
                if ws_files.contains_key(clean) { found.insert(clean.to_owned()); }
                else if let Some(&full) = basenames.get(clean).filter(|s| !s.is_empty()) { found.insert(full.to_owned()); }
            }
        }
    }
    let mut v: Vec<String> = found.into_iter().collect(); v.sort(); v.truncate(24); v
}

// ---- Numerical Primitives: Truncated Geometric Moments & Dixit-Pindyck Hysteresis ----

pub fn truncated_geom_moments(p: f64, h: usize) -> (f64, f64) {
    let hf = h.max(1) as f64;
    let p = if p.is_finite() { p.clamp(0.0, 1.0) } else { 0.0 };
    if p * hf < 1e-3 {
        let m1 = hf * (1.0 - 0.5 * (hf - 1.0) * p + ((hf - 1.0) * (hf - 2.0) / 6.0) * p * p);
        let m2 = 0.5 * hf * (hf - 1.0) * (1.0 - ((2.0 * hf - 1.0) / 3.0) * p + ((hf - 2.0) * (3.0 * hf - 1.0) / 12.0) * p * p);
        return (m1.max(0.0), m2.max(0.0));
    }
    if p >= 1.0 { return (1.0, 0.0); }
    let ln_q = (-p).ln_1p();
    let (qh, qhm1, q) = ((hf * ln_q).exp(), ((hf - 1.0) * ln_q).exp(), 1.0 - p);
    let m1 = ((1.0 - qh) / p).max(0.0);
    let m2 = (q * (1.0 - qhm1 * (1.0 + (hf - 1.0) * p)) / (p * p)).max(0.0);
    (if m1.is_finite() { m1 } else { hf }, if m2.is_finite() { m2 } else { 0.0 })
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

// ---- Shared Evidence Ledger, Typed Evidence DAG & Hysteresis Router State ----

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RoundEvidence {
    pub round: u32, pub msg_start: usize, pub msg_end: usize, pub history_generation: u64,
    pub tokens_at_start: u64, pub taint: Taint, pub mutated_files: Vec<FileDelta>,
    pub referenced_files: Vec<String>, pub receipts: Vec<Receipt>,
    pub reversibility: Reversibility, #[serde(default)] pub irrev_reasons: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ConditionalNogood {
    pub id: u64, pub anchor_round: u32, pub msg_cut: usize, pub action_hash: u64, pub diagnostic_hash: u64,
    #[serde(default)] pub file_conditions: BTreeMap<String, Option<String>>,
    pub strikes: u32, pub expires_at_round: u32, pub taint: Taint, pub summary: String,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tier { #[default] Fast, Frontier }

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TierCacheStats { pub observed: bool, pub last_in: u64, pub ratio: f64, pub last_ms: u64, #[serde(default)] pub profile_key: String }

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RouteDecision { pub from: Tier, pub to: Tier, pub mode: RouteMode, pub difficulty: f64, pub theta_up: f64, pub theta_down: f64, pub reason: String, pub applied: bool }

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RouterState {
    pub active: Tier, pub difficulty: f64, pub churn_streak: u32, pub dwell: u16,
    #[serde(default)] pub shadow_dwell: u16, pub switches: u16, #[serde(default)] pub switches_in_window: u16,
    #[serde(default)] pub hold_streak: u16, pub fast_cache: TierCacheStats, pub frontier_cache: TierCacheStats,
    #[serde(default)] pub last_decision: Option<RouteDecision>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ControlState {
    pub version: u32, pub history_generation: u64, pub total_rounds: u32, pub residual_taint: Taint,
    #[serde(default)] pub last_ctw_sr_bits: f64, #[serde(default)] pub last_ctw_stall: bool,
    #[serde(default)] pub last_alpha: f64, #[serde(default)] pub last_h_rem: usize,
    pub next_nogood_id: u64, #[serde(default)] pub strikes_by_key: HashMap<String, u32>,
    pub rounds: VecDeque<RoundEvidence>, pub nogoods: VecDeque<ConditionalNogood>,
    pub router: RouterState, #[serde(default)] pub horizon: crate::epuc::SurvivalHorizon,
    #[serde(default)] pub prefetch_masks: Vec<u8>, #[serde(skip)] pub corrupt: bool,
}

impl Default for ControlState {
    fn default() -> Self {
        Self { version: 1, history_generation: 1, total_rounds: 0, residual_taint: Taint::Clean, last_ctw_sr_bits: 0.0, last_ctw_stall: false, last_alpha: 10.0, last_h_rem: 20, next_nogood_id: 1, strikes_by_key: HashMap::new(), rounds: VecDeque::new(), nogoods: VecDeque::new(), router: RouterState::default(), horizon: crate::epuc::SurvivalHorizon::default(), prefetch_masks: Vec::new(), corrupt: false }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct BackjumpProposal {
    pub target_round: u32, pub msg_cut: usize, pub owner_floor: usize, pub kv_preserved_est: u64,
    pub net_gain: f64, pub reversibility: Reversibility, pub action_hash: u64, pub err_sig: u64,
    pub conflict_key: String, pub nogood_text: String,
}

pub fn load_residual_taint(paths: &SessionPaths) -> Taint {
    if !paths.control_path().exists() { return Taint::Clean; }
    match read_json::<ControlState>(&paths.control_path()) { Some(s) if s.version == 1 => s.residual_taint, _ => Taint::Tainted }
}

fn conflict_key(paths: &[String], err_sig: u64) -> String {
    let mut s = paths.to_vec(); s.sort(); s.dedup(); s.truncate(8);
    format!("{:016x}:{err_sig:016x}", fnv1a_64(s.join("|").as_bytes()))
}

impl ControlState {
    pub fn load_or_default(paths: &SessionPaths) -> Self {
        if !paths.control_path().exists() { return Self::default(); }
        match read_json::<Self>(&paths.control_path()) {
            Some(s) if s.version == 1 => s,
            _ => Self { residual_taint: Taint::Tainted, corrupt: true, ..Self::default() },
        }
    }

    pub fn save(&self, paths: &SessionPaths) -> Result<()> { write_json_durable(&paths.control_path(), self, true) }
    pub fn bump_generation(&mut self) { self.history_generation = self.history_generation.saturating_add(1); }
    fn eff_alpha(&self) -> f64 { if self.last_alpha.is_finite() && self.last_alpha >= 1.0 { self.last_alpha } else { 10.0 } }
    fn eff_h_rem(&self) -> usize { if self.last_h_rem > 0 { self.last_h_rem } else { 20 } }

    pub fn observe_tier_usage(&mut self, tier: Tier, profile_key: &str, input_tokens: u64, cached_tokens: u64) {
        if input_tokens == 0 { return; }
        let slot = match tier { Tier::Fast => &mut self.router.fast_cache, Tier::Frontier => &mut self.router.frontier_cache };
        slot.ratio = (cached_tokens as f64 / input_tokens.max(1) as f64).clamp(0.0, 1.0);
        slot.last_in = input_tokens; slot.observed = true; slot.last_ms = now_ms(); slot.profile_key = profile_key.to_owned();
    }

    pub fn prune_nogoods(&mut self, workspace: &Path, snap: &WorkspaceSnapshot, hash_content: bool, succeeded_actions: &[u64]) {
        let cur_r = self.total_rounds;
        let check_path = |p: &str| -> Option<String> {
            if let Some(e) = snap.entries.get(p) { return Some(entry_digest(e)); }
            if snap.coverage == SnapshotCoverage::Complete { return None; }
            let full = workspace.join(p);
            let meta = fs::symlink_metadata(&full).ok()?;
            if !meta.file_type().is_file() { return None; }
            let mt = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos());
            if hash_content && meta.len() <= MAX_HASH_FILE_BYTES {
                if let Ok(bytes) = fs::read(&full) {
                    let mut framed = Vec::with_capacity(9 + bytes.len());
                    framed.push(0x00); framed.extend_from_slice(&(bytes.len() as u64).to_le_bytes()); framed.extend_from_slice(&bytes);
                    return Some(hex_encode(&sha256(&framed))[..16].to_owned());
                }
            }
            Some(format!("m:{}:{mt}", meta.len()))
        };
        self.nogoods.retain(|ng| {
            cur_r <= ng.expires_at_round
                && (ng.action_hash == 0 || !succeeded_actions.contains(&ng.action_hash))
                && ng.file_conditions.iter().all(|(p, want)| check_path(p) == *want)
        });
    }

    pub fn active_nogood_transient_note(&self) -> Option<String> {
        if self.nogoods.is_empty() { return None; }
        let mut s = String::from("[harness:active_nogoods] Active conditional constraints:\n");
        for ng in self.nogoods.iter().rev().take(3) {
            let line = format!("- #{}: {}\n", ng.id, ng.summary.replace('\n', " | "));
            if s.len() + line.len() > 480 { break; }
            s.push_str(&line);
        }
        Some(s[..floor_char_boundary(&s, 480)].trim_end().to_owned())
    }

    pub fn update_difficulty(&mut self, receipts: &[Receipt], mutated_count: usize, ctw_sr_bits: f64, truncated: bool, edit_reverted: bool) {
        if receipts.is_empty() || receipts.iter().all(|r| matches!(r.outcome, Outcome::Unknown | Outcome::Cancelled)) { return; }
        let any_fail = receipts.iter().any(|r| matches!(r.outcome, Outcome::Failed | Outcome::Timeout));
        let any_timeout = receipts.iter().any(|r| r.outcome == Outcome::Timeout);
        if receipts.iter().any(|r| r.outcome == Outcome::Success) && !any_fail { self.router.churn_streak = 0; }
        else if mutated_count > 0 || any_fail { self.router.churn_streak = self.router.churn_streak.saturating_add(1); }

        let max_recur = receipts.iter().filter(|r| r.diagnostic_hash != 0).map(|r| {
            self.rounds.iter().rev().take(16).filter(|rd| rd.receipts.iter().any(|x| x.diagnostic_hash == r.diagnostic_hash)).count()
        }).max().unwrap_or(0);
        let f_t = if any_fail { 1.0 } else { 0.0 };
        let r_t = if max_recur >= 2 { 1.0 - 0.5_f64.powi((max_recur - 1).min(8) as i32) } else { 0.0 };
        let w_t = if self.router.churn_streak >= 2 || (any_fail && mutated_count > 0) {
            1.0 - (-0.30 * (self.router.churn_streak as f64) - 0.15 * f_t * (1.0 + mutated_count as f64).ln()).exp()
        } else { 0.0 };
        let (sr, m_t) = (ctw_sr_bits.max(0.0), (if truncated { 0.5 } else { 0.0 } + if any_timeout { 0.4 } else { 0.0 } + if edit_reverted { 0.5 } else { 0.0_f64 }).min(1.0));
        let z_t = 1.0 - (1.0 - 0.20 * f_t) * (1.0 - 0.70 * r_t) * (1.0 - 0.65 * w_t) * (1.0 - 0.80 * (sr / (sr + 6.0))) * (1.0 - 0.85 * m_t);
        let lam = if z_t >= self.router.difficulty { 0.55 } else { 0.25 };
        self.router.difficulty = ((1.0 - lam) * self.router.difficulty + lam * z_t).clamp(0.0, 1.0);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn propose_backjump(&self, prov: &mut ProvenanceLedger, history: &[Value], ctw_sr_bits: f64, ctw_stall: bool, alpha: f64, cur_tokens: u64, h_rem: usize) -> Option<BackjumpProposal> {
        let cur_gen = self.history_generation;
        let valid_rounds: Vec<&RoundEvidence> = self.rounds.iter().filter(|r| r.history_generation == cur_gen && r.msg_start < history.len() && r.msg_end <= history.len()).collect();
        if valid_rounds.len() < 2 { return None; }
        let last = *valid_rounds.last()?;
        let conflict_rec = last.receipts.iter().find(|r| r.diagnostic_hash != 0);
        let recur_count = conflict_rec.map_or(0, |cr| valid_rounds.iter().rev().take(16).filter(|rd| rd.receipts.iter().any(|x| x.diagnostic_hash == cr.diagnostic_hash)).count());
        if recur_count < 2 && !ctw_stall { return None; }

        let owner_floor = latest_protected_msg_boundary(history, prov);
        let admissible: Vec<&RoundEvidence> = valid_rounds.iter().copied()
            .filter(|r| r.msg_start >= owner_floor && r.msg_start < history.len() && is_valid_cut_boundary(history, r.msg_start)).collect();
        if admissible.is_empty() { return None; }

        let n = admissible.len();
        let mut preds: Vec<Vec<usize>> = vec![Vec::new(); n];
        let (mut last_writer, mut err_origin): (HashMap<&str, usize>, HashMap<u64, usize>) = (HashMap::new(), HashMap::new());
        for (i, r) in admissible.iter().enumerate() {
            for p in &r.referenced_files { if let Some(&w) = last_writer.get(p.as_str()) { if w < i { preds[i].push(w); } } }
            for d in &r.mutated_files { if let Some(&w) = last_writer.get(d.path.as_str()) { if w < i { preds[i].push(w); } } last_writer.insert(d.path.as_str(), i); }
            for rec in &r.receipts {
                if rec.diagnostic_hash != 0 {
                    if let Some(&orig) = err_origin.get(&rec.diagnostic_hash) { if orig < i { preds[i].push(orig); } } else { err_origin.insert(rec.diagnostic_hash, i); }
                }
            }
            if preds[i].is_empty() && i > 0 && r.receipts.iter().any(|x| matches!(x.outcome, Outcome::Failed | Outcome::Timeout)) {
                if let Some(prev_mut) = (0..i).rev().find(|&j| !admissible[j].mutated_files.is_empty()) { preds[i].push(prev_mut); }
            }
            preds[i].sort_unstable(); preds[i].dedup();
        }

        let (mut in_cone, mut stack) = (vec![false; n], vec![n - 1]);
        while let Some(u) = stack.pop() {
            if !in_cone[u] { in_cone[u] = true; for &p in &preds[u] { if !in_cone[p] { stack.push(p); } } }
        }
        let (vroot, mut idom) = (n, vec![n; n + 1]);
        let intersect = |mut a: usize, mut b: usize, idom: &[usize]| -> usize {
            while a != b {
                while a > b && a != vroot { a = idom[a]; }
                while b > a && b != vroot { b = idom[b]; }
                if a == vroot || b == vroot { return vroot; }
            }
            a
        };
        for i in 0..n {
            if in_cone[i] {
                idom[i] = preds[i].iter().copied().filter(|&p| in_cone[p]).reduce(|a, b| intersect(a, b, &idom)).unwrap_or(vroot);
            }
        }

        let (err_sig, action_hash, err_snip) = (conflict_rec.map_or(0, |r| r.diagnostic_hash), conflict_rec.map_or(0, |r| r.action_hash), conflict_rec.map_or("", |r| r.err_snippet.as_str()));
        let (mut dom_muts, mut cur) = (Vec::new(), idom[n - 1]);
        while cur != vroot { if !admissible[cur].mutated_files.is_empty() { dom_muts.push(cur); } cur = idom[cur]; }
        let cone_muts: Vec<usize> = (0..n).filter(|&i| in_cone[i] && !admissible[i].mutated_files.is_empty()).collect();
        let strike_for = |idx: usize| -> u32 {
            let ps: Vec<String> = admissible[idx..].iter().flat_map(|r| r.mutated_files.iter().map(|d| d.path.clone())).collect();
            self.strikes_by_key.get(&conflict_key(&ps, err_sig)).copied().unwrap_or(0)
        };
        let chosen_idx = dom_muts.iter().copied().find(|&i| strike_for(i) < 2)
            .or_else(|| cone_muts.iter().rev().copied().find(|&i| strike_for(i) < 2))
            .or_else(|| cone_muts.first().copied())
            .or_else(|| (0..n).find(|&i| in_cone[i]))?;
        let target = admissible[chosen_idx];
        if target.msg_start >= last.msg_start && admissible.len() == 1 { return None; }

        let (rev, _, mutated_paths, _, pure_reads, branch_taint) = summarize_aborted_slice(&admissible[chosen_idx..], self.residual_taint);
        let ckey = conflict_key(&mutated_paths, err_sig);
        let strikes = self.strikes_by_key.get(&ckey).copied().unwrap_or(0);
        let p_bj = 1.0 / (3.0 + 2.0 * strikes as f64);
        let p_cont = (0.25 / (1.0 + recur_count as f64 + ctw_sr_bits.max(0.0) / 8.0)).clamp(0.02, 0.25);
        let kv_kept = target.tokens_at_start.min(cur_tokens);
        let ((m1_bj, _), (m1_cont, _)) = (truncated_geom_moments(p_bj, h_rem.max(1)), truncated_geom_moments(p_cont, h_rem.max(1)));
        let c_unc = match rev { Reversibility::LocalOnly => 0.0, Reversibility::PotentiallyIrreversible => 600.0, Reversibility::ConfirmedIrreversible => 1800.0 };
        let net_gain = (cur_tokens.saturating_sub(kv_kept) as f64) * (m1_cont - m1_bj).max(0.0) + (cur_tokens as f64) * (m1_cont - m1_bj) * 0.25 - (alpha.clamp(1.0, 1000.0) - 1.0) * 110.0 - c_unc;

        let prefix_taint = admissible[..chosen_idx].iter().fold(Taint::Clean, |acc, r| acc.max(r.taint));
        let safe_snip = if branch_taint == Taint::Tainted && prefix_taint == Taint::Clean { "[redacted_tainted_snippet]" } else { err_snip };
        let raw_ng = format!("REFUTED_BRANCH (r{}->r{}, err#{err_sig:x}, strikes={}): files=[{}] witness={safe_snip}; PURE_READS=[{}]", last.round, target.round, strikes.saturating_add(1), mutated_paths.join(","), pure_reads.join(","));
        Some(BackjumpProposal {
            target_round: target.round, msg_cut: target.msg_start, owner_floor, kv_preserved_est: kv_kept, net_gain,
            reversibility: rev, action_hash, err_sig, conflict_key: ckey, nogood_text: raw_ng[..floor_char_boundary(&raw_ng, 360)].to_owned(),
        })
    }
}

type BranchSummary = (Reversibility, Vec<String>, Vec<String>, BTreeMap<String, Option<String>>, Vec<String>, Taint);

fn summarize_aborted_slice(slice: &[&RoundEvidence], base_taint: Taint) -> BranchSummary {
    let (mut rev, mut irrev, mut paths, mut conds, mut reads, mut taint, mut seen) =
        (Reversibility::LocalOnly, Vec::new(), Vec::new(), BTreeMap::new(), Vec::new(), base_taint, HashSet::new());
    for r in slice {
        taint = taint.max(r.taint);
        if r.reversibility == Reversibility::ConfirmedIrreversible { rev = Reversibility::ConfirmedIrreversible; }
        else if r.reversibility == Reversibility::PotentiallyIrreversible && rev == Reversibility::LocalOnly { rev = Reversibility::PotentiallyIrreversible; }
        irrev.extend(r.irrev_reasons.iter().cloned());
        for d in &r.mutated_files {
            if seen.insert(d.path.clone()) { paths.push(d.path.clone()); }
            conds.insert(d.path.clone(), d.post_digest.clone());
        }
        if r.mutated_files.is_empty() && !r.referenced_files.is_empty() && r.receipts.iter().all(|x| x.outcome == Outcome::Success) {
            for p in &r.referenced_files { if !seen.contains(p) { reads.push(p.clone()); } }
        }
    }
    irrev.sort(); irrev.dedup(); reads.sort(); reads.dedup(); reads.truncate(6);
    paths.sort(); paths.dedup(); paths.truncate(8);
    (rev, irrev, paths, conds, reads, taint)
}

fn latest_protected_msg_boundary(history: &[Value], prov: &mut ProvenanceLedger) -> usize {
    for (i, m) in history.iter().enumerate().rev() {
        if m["role"].as_str() != Some("user") { continue; }
        if m["event_ids"].as_array().is_some_and(|a| !a.is_empty()) { return i + 1; }
        if !prov.tampered {
            if let Some(lbl) = prov.label_for_message(m) { if lbl.auth == Authority::Owner { return i + 1; } continue; }
        }
        let txt = m["content"].as_str().unwrap_or("");
        if txt.starts_with("[note] Previous history.json was corrupted")
            || !["[harness]", "[harness:", "[truncated:", "[Observed image(s):", "[note]"].iter().any(|p| txt.starts_with(p)) { return i + 1; }
    }
    0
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

// ---- Persisted Provider Credit/Quota Health Circuit Breaker ----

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

fn load_raw_health_strict(state_dir: &Path) -> Result<BTreeMap<String, ProviderCooldown>> {
    let p = provider_health_path(state_dir);
    match fs::read_to_string(&p) {
        Ok(raw) => serde_json::from_str(&raw).with_context(|| format!("corrupt {}", p.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(e).with_context(|| format!("read {}", p.display())),
    }
}

fn load_raw_health(state_dir: &Path) -> BTreeMap<String, ProviderCooldown> {
    load_raw_health_strict(state_dir).unwrap_or_default()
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
    crate::session::write_atomic(&provider_health_seq_path(state_dir), next.to_string().as_bytes(), true)?;
    Ok(next)
}

pub fn load_provider_health(state_dir: &Path) -> BTreeMap<String, ProviderCooldown> {
    let now = now_ms();
    let mut map = load_raw_health(state_dir);
    map.retain(|_, v| v.until_ms > now);
    map
}

/// Shared scoped cooldown lookup: checks both `profile:<base>` (account-wide quota/auth) and `spec:<exact>` (model throttle).
pub fn spec_cooldown_until(health: &BTreeMap<String, ProviderCooldown>, spec: &str, now: u64) -> Option<u64> {
    let trim = spec.trim();
    let pkey = format!("profile:{}", profile_base_name(trim));
    let skey = format!("spec:{trim}");
    let a = health.get(&pkey).filter(|c| c.until_ms > now).map(|c| c.until_ms);
    let b = health.get(&skey).filter(|c| c.until_ms > now).map(|c| c.until_ms);
    a.into_iter().chain(b).max()
}

pub fn format_health_key(key: &str) -> &str { key.strip_prefix("profile:").or_else(|| key.strip_prefix("spec:")).unwrap_or(key) }

pub fn record_provider_failure(state_dir: &Path, spec: &str, err: &ModelApiError) -> Option<(String, u64)> {
    record_provider_failure_fenced(state_dir, spec, err, None)
}

pub fn record_provider_failure_fenced(state_dir: &Path, spec: &str, err: &ModelApiError, admission_gen: Option<u64>) -> Option<(String, u64)> {
    if !err.is_failover_eligible() { return None; }
    let trim = spec.trim();
    let base = profile_base_name(trim);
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
        return Some((reason.into(), base_s)); // Never mutate unlocked; caller still fails over in-RAM!
    };
    let now = now_ms();
    let Ok(mut map) = load_raw_health_strict(state_dir) else { return Some((reason.into(), base_s)); };
    // Keep recently-expired entries for 10m (and any live probe lease!) so escalation and lease fencing stay intact.
    map.retain(|_, v| v.until_ms.saturating_add(600_000) > now || v.probe_lease_until_ms > now);
    if let Some(g) = admission_gen {
        for k in [format!("profile:{base}"), format!("spec:{trim}")] {
            if let Some(c) = map.get_mut(&k) { if c.gen <= g { c.probe_lease_until_ms = 0; } }
        }
    }
    let prev = map.get(&key);
    let fails = prev.map_or(0, |c| c.fails).saturating_add(1);
    let keep_lease = prev.filter(|c| c.probe_lease_until_ms > now).map_or(0, |c| c.probe_lease_until_ms);
    let Ok(gen) = next_health_gen(state_dir, &map) else { return Some((reason.into(), base_s)); };
    let cool_s = if reason == "quota_exhausted" { (base_s.saturating_mul(1u64 << (fails.saturating_sub(1).min(2)))).min(21_600) }
        else if reason == "auth_error" { base_s }
        else { err.retry_after_s.unwrap_or_else(|| base_s.saturating_mul(1u64 << (fails.saturating_sub(1).min(3)))).clamp(15, 3_600) };
    map.insert(key, ProviderCooldown { reason: reason.into(), until_ms: now.saturating_add(cool_s * 1000), fails, gen, probe_lease_until_ms: keep_lease });
    let _ = write_json_durable(&provider_health_path(state_dir), &map, true);
    Some((reason.into(), cool_s))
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
    if active_keys.is_empty() {
        return Some(map.values().map(|c| c.gen).max().unwrap_or(0).max(cur_seq));
    }
    let next_gen = next_health_gen(state_dir, &map).ok()?;
    for k in &active_keys {
        if let Some(c) = map.get_mut(k) {
            c.gen = next_gen;
            c.probe_lease_until_ms = now.saturating_add(lease_ms.clamp(5_000, 60_000));
        }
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
    let p = provider_health_path(state_dir);
    let seq_p = provider_health_seq_path(state_dir);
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

// ---- Turn-Boundary Credit-Aware Multi-Pool Hysteresis Router ----

pub struct SelectedTurnRoute {
    pub provider: ProviderConfig, pub active_tier: Option<Tier>, pub active_spec: Option<String>,
    pub profile_key: Option<String>, pub failover_specs: Vec<(Tier, String)>,
    pub decision: Option<RouteDecision>, pub provider_epoch_suffix: Option<String>,
    pub admission_gen: Option<u64>, pub unavailable_reason: Option<String>,
}

fn fresh_cache_ratio(slot: &TierCacheStats, profile_key: &str, now: u64) -> f64 {
    if slot.observed && slot.profile_key == profile_key && now.saturating_sub(slot.last_ms) <= CACHE_TTL_MS { slot.ratio } else { 0.0 }
}

/// Returns `(spec, cfg, cooled_until_ms)` where `None` = healthy, `Some(until)` = earliest-expiring unleased cooled candidate.
fn pick_pool_candidate(pool: &[String], providers_dir: &Path, health: &BTreeMap<String, ProviderCooldown>, now: u64) -> Option<(String, ProviderConfig, Option<u64>)> {
    let mut best_unleased: Option<(u64, String, ProviderConfig)> = None;
    let mut best_leased: Option<(u64, String, ProviderConfig)> = None;
    for spec in pool {
        let Ok(cfg) = ProviderConfig::resolve_saved_profile_strict(spec, providers_dir, env_str) else { continue; };
        match spec_cooldown_until(health, spec, now) {
            None => return Some((spec.clone(), cfg, None)),
            Some(until) => {
                let trim = spec.trim();
                let leased = [format!("profile:{}", profile_base_name(trim)), format!("spec:{trim}")].iter()
                    .any(|k| health.get(k).is_some_and(|c| c.until_ms > now && c.probe_lease_until_ms > now));
                let slot = if leased { &mut best_leased } else { &mut best_unleased };
                if slot.as_ref().is_none_or(|(u, _, _)| until < *u) { *slot = Some((until, spec.clone(), cfg)); }
            }
        }
    }
    best_unleased.or(best_leased).map(|(u, s, c)| (s, c, Some(u)))
}

pub fn select_turn_provider(
    base: &ProviderConfig, paths: &SessionPaths, providers_dir: &Path, explicit_model_override: Option<&str>,
    policy: &RoutePolicy, max_rounds: usize,
) -> SelectedTurnRoute {
    let abstain = || SelectedTurnRoute { provider: base.clone(), active_tier: None, active_spec: None, profile_key: None, failover_specs: Vec::new(), decision: None, provider_epoch_suffix: None, admission_gen: None, unavailable_reason: None };
    if explicit_model_override.is_some_and(|s| !s.trim().is_empty()) || !policy.is_active() { return abstain(); }
    let Ok(_lock) = acquire_session_lock(paths, 0) else { return abstain(); };
    let Ok(history) = paths.load_history() else { return abstain(); };
    if !is_valid_cut_boundary(&history, history.len()) { return abstain(); }

    let now = now_ms();
    let health = load_provider_health(&paths.root);
    let fast_pick = pick_pool_candidate(&policy.fast_pool, providers_dir, &health, now);
    let front_pick = pick_pool_candidate(&policy.frontier_pool, providers_dir, &health, now);
    if fast_pick.is_none() && front_pick.is_none() { return abstain(); }

    let mut st = ControlState::load_or_default(paths);
    if st.corrupt { return abstain(); }
    let l_tok = paths.load_meter().last_context_tokens.max(4_096);
    let eff_rate = |p: &Pricing, fb: f64| p.cached_per_m.or_else(|| p.input_per_m.map(|r| r * 0.10)).unwrap_or(fb).max(1e-6);
    let pkey_of = |c: &ProviderConfig| format!("{:?}|{}|{}", c.protocol, c.url, c.model);

    let (theta_up, theta_down) = match (&fast_pick, &front_pick) {
        (Some((_, fc, _)), Some((_, hc, _))) => dixit_pindyck_bands(
            l_tok, eff_rate(&fc.pricing, 0.20), fc.pricing.asymmetry_alpha(fc.protocol == Protocol::Anthropic), fresh_cache_ratio(&st.router.fast_cache, &pkey_of(fc), now),
            eff_rate(&hc.pricing, 1.00), hc.pricing.asymmetry_alpha(hc.protocol == Protocol::Anthropic), fresh_cache_ratio(&st.router.frontier_cache, &pkey_of(hc), now), st.horizon.conservative_remaining(max_rounds),
        ),
        _ => (0.75, 0.25),
    };
    let applied = policy.mode == RouteMode::Auto;
    let eff_dwell = if applied { st.router.dwell } else { st.router.shadow_dwell.max(st.router.dwell) };
    let (cur, u, can_switch) = (st.router.active, st.router.difficulty, eff_dwell >= 2 && st.router.switches_in_window < 6);
    let (desired_tier, mut reason) = if fast_pick.is_none() { (Tier::Frontier, "frontier_only_pool".into()) }
        else if front_pick.is_none() { (Tier::Fast, "fast_only_pool".into()) }
        else if cur == Tier::Fast && u > theta_up && can_switch { (Tier::Frontier, format!("u={u:.2}>theta_up={theta_up:.2} (L={}k)", l_tok / 1000)) }
        else if cur == Tier::Frontier && u < theta_down && can_switch { (Tier::Fast, format!("u={u:.2}<theta_down={theta_down:.2} (L={}k)", l_tok / 1000)) }
        else { (cur, format!("hold u={u:.2} band=[{theta_down:.2},{theta_up:.2}] dwell={eff_dwell}")) };

    // Unified candidate ranking (healthy desired -> healthy alternate -> earliest-expiring cooled) + atomic probe admission when Auto.
    let (p_tier, primary_pool, s_tier, secondary_pool) = match desired_tier {
        Tier::Fast => (Tier::Fast, &policy.fast_pool, Tier::Frontier, &policy.frontier_pool),
        Tier::Frontier => (Tier::Frontier, &policy.frontier_pool, Tier::Fast, &policy.fast_pool),
    };
    let (mut healthy, mut cooled, mut seen) = (Vec::new(), Vec::new(), std::collections::HashSet::new());
    for (rank, (t, pool)) in [(0u8, (p_tier, primary_pool)), (1u8, (s_tier, secondary_pool))] {
        for spec in pool {
            if !seen.insert(spec.clone()) { continue; }
            let Ok(cfg) = ProviderConfig::resolve_saved_profile_strict(spec, providers_dir, env_str) else { continue; };
            match spec_cooldown_until(&health, spec, now) {
                None => healthy.push((t, spec.clone(), cfg, false)),
                Some(until) => cooled.push((until, rank, t, spec.clone(), cfg)),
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
        return SelectedTurnRoute {
            unavailable_reason: applied.then(|| "all routed providers are cooled down with active probes in progress; retry shortly".into()),
            ..abstain()
        };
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
    } else if target != cur {
        st.router.shadow_dwell = 0;
    } else {
        st.router.shadow_dwell = st.router.shadow_dwell.saturating_add(1);
    }
    st.router.last_decision = Some(dec.clone());
    let _ = st.save(paths);

    if applied {
        let pkey = pkey_of(&chosen_cfg);
        let suffix = format!("{}-{}", match target { Tier::Fast => "fast", Tier::Frontier => "frontier" }, chosen_spec.replace([':', '@'], "-"));
        // Ordered mid-turn failover chain: remaining specs in active tier pool first, then the other tier pool.
        let (p_tier, primary_pool, s_tier, secondary_pool) = match target {
            Tier::Fast => (Tier::Fast, &policy.fast_pool, Tier::Frontier, &policy.frontier_pool),
            Tier::Frontier => (Tier::Frontier, &policy.frontier_pool, Tier::Fast, &policy.fast_pool),
        };
        let mut failover_specs: Vec<(Tier, String)> = Vec::new();
        for (t, s) in primary_pool.iter().map(|s| (p_tier, s)).chain(secondary_pool.iter().map(|s| (s_tier, s))) {
            if s != &chosen_spec && !failover_specs.iter().any(|(_, x)| x == s) && spec_cooldown_until(&health, s, now).is_none() {
                failover_specs.push((t, s.clone()));
            }
        }
        SelectedTurnRoute { provider: chosen_cfg, active_tier: Some(target), active_spec: Some(chosen_spec), profile_key: Some(pkey), failover_specs, decision: Some(dec), provider_epoch_suffix: Some(suffix), admission_gen, unavailable_reason: None }
    } else {
        SelectedTurnRoute { provider: base.clone(), active_tier: None, active_spec: None, profile_key: None, failover_specs: Vec::new(), decision: Some(dec), provider_epoch_suffix: None, admission_gen: None, unavailable_reason: None }
    }
}

// ---- Live Per-Turn Controller & Crash-Recoverable Journaled Rewind ----

pub struct ControlEngine {
    pub enabled: bool, pub mode: ControlMode, pub active_tier: Option<Tier>, pub profile_key: Option<String>,
    hash_content: bool, pub state: ControlState,
    last_snap: Option<WorkspaceSnapshot>, pending_step: Option<(Vec<FileDelta>, bool, SnapshotCoverage)>,
}

impl ControlEngine {
    pub fn load_or_new(paths: &SessionPaths, mode: ControlMode, route_policy: RoutePolicy, active_tier: Option<Tier>, profile_key: Option<String>) -> Self {
        let enabled = mode != ControlMode::Off || route_policy.is_active();
        let hash_content = enabled && snapshot_content_enabled(paths);
        let mut state = if enabled { ControlState::load_or_default(paths) } else { ControlState::default() };
        let last_snap = enabled.then(|| { let s = capture_workspace_snapshot(&paths.workspace, hash_content); state.prune_nogoods(&paths.workspace, &s, hash_content, &[]); s });
        Self { enabled, mode, active_tier, profile_key, hash_content, state, last_snap, pending_step: None }
    }

    pub fn initial_ws_fingerprint(&self) -> u64 { self.last_snap.as_ref().map_or(0, |s| s.fingerprint) }

    pub fn step_snapshot(&mut self, workspace: &Path) -> u64 {
        if !self.enabled { return 0; }
        let post = capture_workspace_snapshot(workspace, self.hash_content);
        let fp = post.fingerprint;
        let pre_partial = self.last_snap.as_ref().is_some_and(|p| p.coverage == SnapshotCoverage::Partial);
        let (deltas, trunc) = self.last_snap.as_ref().map_or_else(|| (Vec::new(), false), |pre| diff_snapshots(pre, &post));
        let cov = if pre_partial || post.coverage == SnapshotCoverage::Partial || trunc { SnapshotCoverage::Partial } else { SnapshotCoverage::Complete };
        self.last_snap = Some(post); self.pending_step = Some((deltas, trunc, cov)); fp
    }

    pub fn observe_model_usage(&mut self, input_tokens: u64, cached_tokens: u64) {
        if let (true, Some(tier), Some(pkey)) = (self.enabled, self.active_tier, self.profile_key.as_deref()) {
            self.state.observe_tier_usage(tier, pkey, input_tokens, cached_tokens);
        }
    }

    pub fn mark_history_mutated(&mut self, paths: &SessionPaths) {
        if self.enabled { self.state.bump_generation(); let _ = self.state.save(paths); }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn after_tool_round(
        &mut self, paths: &SessionPaths, prov: &mut ProvenanceLedger, _turn_id: &str, msg_start: usize, history: &[Value],
        calls: &[(&str, &str)], any_bg_alive: bool, tokens_at_start: u64, cur_tokens: u64, round_taint: Taint,
        ctw_sr_bits: f64, ctw_stall: bool, alpha: f64, h_rem: usize, edit_reverted: bool,
    ) -> (Option<String>, Option<String>) {
        if !self.enabled { return (None, None); }
        let (deltas, deltas_trunc, eff_cov) = self.pending_step.take().unwrap_or((Vec::new(), false, SnapshotCoverage::Partial));
        let (mut receipts, mut any_trunc, mut ok_actions) = (Vec::with_capacity(calls.len()), false, Vec::new());
        for (i, &(cmd, out)) in calls.iter().enumerate() {
            let (rec, trunc) = classify_receipt(i as u16, cmd, out);
            any_trunc |= trunc;
            if rec.outcome == Outcome::Success { ok_actions.push(rec.action_hash); }
            receipts.push(rec);
        }
        let cmds: Vec<&str> = calls.iter().map(|&(c, _)| c).collect();
        let (rev, irrev_reasons) = classify_reversibility(paths, &cmds, any_bg_alive, eff_cov);
        let referenced = self.last_snap.as_ref().map_or_else(Vec::new, |s| extract_referenced_paths(calls, &s.entries));
        let mut_cnt = deltas.len();

        self.state.total_rounds = self.state.total_rounds.saturating_add(1);
        self.state.horizon.observe_continue();
        let eff_h = self.state.horizon.conservative_remaining(h_rem);
        self.state.residual_taint = self.state.residual_taint.max(round_taint);
        self.state.last_ctw_sr_bits = ctw_sr_bits; self.state.last_ctw_stall = ctw_stall;
        self.state.last_alpha = alpha; self.state.last_h_rem = eff_h;
        self.state.rounds.push_back(RoundEvidence {
            round: self.state.total_rounds, msg_start, msg_end: history.len(), history_generation: self.state.history_generation,
            tokens_at_start, taint: round_taint, mutated_files: deltas, referenced_files: referenced,
            receipts: receipts.clone(), reversibility: rev, irrev_reasons,
        });
        while self.state.rounds.len() > MAX_ROUNDS_STORED { self.state.rounds.pop_front(); }
        self.state.update_difficulty(&receipts, mut_cnt, ctw_sr_bits, any_trunc || deltas_trunc, edit_reverted);
        if let Some(snap) = &self.last_snap { self.state.prune_nogoods(&paths.workspace, snap, self.hash_content, &ok_actions); }

        let proposal = self.state.propose_backjump(prov, history, ctw_sr_bits, ctw_stall, alpha, cur_tokens, eff_h);
        let tier_lbl = self.active_tier.map_or("incumbent", |t| match t { Tier::Fast => "fast", Tier::Frontier => "frontier" });
        let tag = format!(
            "cdtc[u={:.2} tier={tier_lbl}{}{}]", self.state.router.difficulty,
            if mut_cnt > 0 { format!(" df={mut_cnt}") } else { String::new() },
            proposal.as_ref().filter(|p| p.net_gain > 0.0).map_or(String::new(), |p| format!(" uip=msg#{}", p.msg_cut)),
        );
        let advisory = (self.mode == ControlMode::Advise).then(|| proposal.filter(|p| p.net_gain > 0.0).map(|p| {
            format!("[cdtc] Conflict DAG 1-UIP cut at msg #{} (preserves ~{}k KV, rev={:?}). Run `yohaku rewind -s {} --to {} --apply` or change approach.", p.msg_cut, p.kv_preserved_est / 1000, p.reversibility, paths.session_id, p.msg_cut)
        })).flatten();
        (Some(tag), advisory)
    }

    pub fn observe_turn_complete(&mut self) { if self.enabled { self.state.horizon.observe_complete(); } }
    pub fn persist(&self, paths: &SessionPaths) { if self.enabled { let _ = self.state.save(paths); } }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct RewindJournal { version: u32, history: Vec<Value>, control: ControlState, meter: Option<Meter>, provenance_json: Value }

fn apply_rewind_journal(paths: &SessionPaths, j: &RewindJournal) -> Result<()> {
    ensure!(j.version == 1, "unsupported rewind journal version {}", j.version);
    write_json_durable(&paths.provenance_path(), &j.provenance_json, true)?;
    write_json_durable(&paths.control_path(), &j.control, true)?;
    write_json_durable(&paths.history, &j.history, false)?;
    if let Some(m) = &j.meter { write_json_durable(&paths.meter, m, false)?; }
    Ok(())
}

pub fn recover_pending_rewind(paths: &SessionPaths) -> Result<bool> {
    let jp = paths.rewind_journal_path();
    if !jp.is_file() { return Ok(false); }
    let journal: RewindJournal = read_json(&jp).context("corrupt rewind-journal.json")?;
    apply_rewind_journal(paths, &journal)?;
    fs::remove_file(&jp).with_context(|| format!("remove {}", jp.display()))?;
    sync_parent_dir(&jp)?;
    Ok(true)
}

pub fn rewind_session(paths: &SessionPaths, target_msg: Option<usize>, custom_nogood: Option<&str>, apply: bool) -> Result<Value> {
    if !paths.session_dir.is_dir() || !paths.history.is_file() { bail!("session '{}' not found", paths.session_id); }
    let _lock = if apply {
        let g = acquire_session_lock(paths, 0)?;
        if let Some(s) = read_json::<Value>(&paths.turn_state_path()).and_then(|v| v["state"].as_str().map(str::to_owned)) {
            if matches!(s.as_str(), "running" | "finalizing") { bail!("session '{}' has an active {s} turn; stop it first before rewinding", paths.session_id); }
        }
        recover_pending_rewind(paths)?;
        Some(g)
    } else { None };

    let mut history = paths.load_history()?;
    ensure!(!history.is_empty() && history.iter().all(|m| m.is_object() && m["role"].as_str().is_some()), "cannot rewind empty or invalid history.json");
    let mut st = ControlState::load_or_default(paths);
    let mut prov = if apply { ProvenanceLedger::load_or_new_with_taint(paths, st.residual_taint) } else { ProvenanceLedger::load_readonly(paths) };
    let owner_floor = latest_protected_msg_boundary(&history, &mut prov);
    let meter_before = paths.load_meter();
    let auto_prop = st.propose_backjump(&mut prov, &history, st.last_ctw_sr_bits, st.last_ctw_stall, st.eff_alpha(), meter_before.last_context_tokens, st.eff_h_rem()).filter(|p| p.net_gain > 0.0);

    let (cut, matched) = match target_msg {
        Some(idx) => {
            ensure!(idx < history.len(), "target msg #{idx} must be < history length {} (zero-drop rewind refused)", history.len());
            ensure!(idx >= owner_floor, "refusing to rewind past protected Owner/event boundary msg #{owner_floor}");
            ensure!(is_valid_cut_boundary(&history, idx), "msg #{idx} is not a structurally valid closed tool-call boundary");
            (idx, auto_prop.filter(|p| p.msg_cut == idx))
        }
        None => match auto_prop {
            Some(p) if p.msg_cut < history.len() => (p.msg_cut, Some(p)),
            _ => bail!("no qualifying conflict cut found (protected owner_floor={owner_floor}, history_len={}); pass --to <msg_idx>", history.len()),
        },
    };

    let cur_gen = st.history_generation;
    let dropped_rounds: Vec<&RoundEvidence> = st.rounds.iter()
        .filter(|r| r.history_generation == cur_gen && r.msg_start >= cut && r.msg_start < history.len() && r.msg_end <= history.len()).collect();
    let has_dropped = !dropped_rounds.is_empty();
    let (rev, irrev, mutated_paths, file_conditions, pure_reads, drop_taint) = summarize_aborted_slice(&dropped_rounds, st.residual_taint);
    let fb_fail = dropped_rounds.iter().rev().flat_map(|r| r.receipts.iter()).find(|x| x.diagnostic_hash != 0).map(|x| (x.action_hash, x.diagnostic_hash));
    let fb_anchor = dropped_rounds.first().map(|r| r.round);
    drop(dropped_rounds);

    let branch_taint = drop_taint.max(prov.sync_history(&history));
    let needles = secrets::needles(&secrets::resolve_all(&paths.root));
    let world_axiom = format!("world_state: mode=epistemic_only rev={rev:?} files_changed=[{}] external=[{}]", mutated_paths.join(","), irrev.join(","));
    let ng_raw = match custom_nogood.map(str::trim).filter(|s| !s.is_empty()) {
        Some(t) => t.to_owned(),
        None => matched.as_ref().map_or_else(|| format!("Epistemic rewind msg #{cut}/{}: files=[{}] pure_reads=[{}]", history.len(), mutated_paths.join(","), pure_reads.join(",")), |p| p.nogood_text.clone()),
    };
    let ng_red = secrets::redact_with_needles(&ng_raw, &needles);
    let ng_summary = ng_red[..floor_char_boundary(&ng_red, 360)].to_owned();
    let mk_red = secrets::redact_with_needles(&format!("[harness:rewind | epistemic msg #{cut}/{}]\nWORLD_REALITY: {world_axiom}\nSUMMARY: {ng_summary}", history.len()), &needles);
    let marker = mk_red[..floor_char_boundary(&mk_red, 480)].to_owned();

    if apply {
        let before_bytes = serde_json::to_vec_pretty(&history).map_or(1, |b| b.len()).max(1);
        let dropped = history.len().saturating_sub(cut);
        history.truncate(cut);
        let marker_msg = json!({"role": "user", "content": marker});
        history.push(marker_msg.clone());
        prov.record_message(&marker_msg, LatticeLabel { auth: Authority::AgentSynthesis, taint: branch_taint });
        prov.invalidate_sync();

        st.residual_taint = branch_taint;
        st.bump_generation();
        if matched.is_some() || has_dropped || custom_nogood.is_some_and(|s| !s.trim().is_empty()) {
            let (action_hash, err_sig, ckey, anchor_round) = match &matched {
                Some(p) => (p.action_hash, p.err_sig, p.conflict_key.clone(), p.target_round),
                None => { let (a, s) = fb_fail.unwrap_or((0, 0)); (a, s, conflict_key(&mutated_paths, s), fb_anchor.unwrap_or(st.total_rounds)) }
            };
            let strikes = if matched.is_some() || has_dropped {
                let e = st.strikes_by_key.entry(ckey).or_insert(0); *e = e.saturating_add(1); let s = *e;
                while st.strikes_by_key.len() > MAX_STRIKE_KEYS { if let Some(k) = st.strikes_by_key.keys().next().cloned() { st.strikes_by_key.remove(&k); } else { break; } }
                s
            } else { 0 };
            let id = st.next_nogood_id; st.next_nogood_id = st.next_nogood_id.saturating_add(1);
            st.nogoods.push_back(ConditionalNogood { id, anchor_round, msg_cut: cut, action_hash, diagnostic_hash: err_sig, file_conditions: file_conditions.clone(), strikes, expires_at_round: st.total_rounds.saturating_add(24), taint: branch_taint, summary: ng_summary });
            while st.nogoods.len() > MAX_NOGOODS { st.nogoods.pop_front(); }
        }

        let after_bytes = serde_json::to_vec_pretty(&history).map_or(before_bytes, |b| b.len());
        let mut meter = meter_before;
        let updated_meter = (meter.last_context_tokens > 0).then(|| {
            meter.last_context_tokens = ((meter.last_context_tokens as f64) * (after_bytes as f64 / before_bytes as f64).clamp(0.0, 1.0)).round().max(1.0) as u64;
            meter
        });
        let journal = RewindJournal { version: 1, history, control: st.clone(), meter: updated_meter, provenance_json: prov.to_json_value()? };
        let jp = paths.rewind_journal_path();
        write_json_durable(&jp, &journal, true)?;
        apply_rewind_journal(paths, &journal)?;
        fs::remove_file(&jp).with_context(|| format!("remove {}", jp.display()))?;
        sync_parent_dir(&jp)?;

        return Ok(json!({
            "applied": true, "mode": "epistemic_only", "session": paths.session_id, "cut_msg": cut, "dropped_msgs": dropped,
            "owner_floor": owner_floor, "residual_taint": branch_taint, "history_generation": st.history_generation,
            "file_conditions": file_conditions.len(), "world_reality_axiom": world_axiom, "nogood": marker,
        }));
    }

    Ok(json!({
        "applied": false, "dry_run": true, "mode": "epistemic_only", "session": paths.session_id, "cut_msg": cut,
        "would_drop_msgs": history.len().saturating_sub(cut), "owner_floor": owner_floor, "residual_taint": branch_taint,
        "world_reality_axiom": world_axiom, "nogood_preview": marker, "proposal": matched,
    }))
}

pub fn notify_external_history_rewrite(paths: &SessionPaths) {
    if paths.control_path().exists() {
        let mut st = ControlState::load_or_default(paths);
        if !st.corrupt { st.bump_generation(); let _ = st.save(paths); }
    }
}

pub fn audit_control_summary(paths: &SessionPaths) -> Value {
    if !paths.control_path().exists() { return json!({"enabled": false}); }
    let st = ControlState::load_or_default(paths);
    if st.corrupt { return json!({"enabled": true, "corrupt": true, "residual_taint": st.residual_taint}); }
    let history = paths.load_history().unwrap_or_default();
    let mut prov = ProvenanceLedger::load_readonly(paths);
    let proposal = st.propose_backjump(&mut prov, &history, st.last_ctw_sr_bits, st.last_ctw_stall, st.eff_alpha(), paths.load_meter().last_context_tokens, st.eff_h_rem()).filter(|p| p.net_gain > 0.0);
    json!({
        "enabled": true, "corrupt": false, "history_generation": st.history_generation, "rounds_tracked": st.rounds.len(),
        "active_nogoods": st.nogoods.len(), "residual_taint": st.residual_taint, "router_active_tier": st.router.active,
        "router_difficulty": (st.router.difficulty * 1000.0).round() / 1000.0, "router_switches": st.router.switches,
        "survival_expected_remaining": (st.horizon.expected_remaining(1000) * 10.0).round() / 10.0,
        "last_route_decision": st.router.last_decision, "proposed_cut_msg": proposal.as_ref().map(|p| p.msg_cut),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{model::build_profile_env_lines, test_util::{mock_provider, TempDir}};

    fn mk_round(round: u32, msg_start: usize, msg_end: usize, muts: Vec<FileDelta>, recs: Vec<Receipt>, taint: Taint) -> RoundEvidence {
        RoundEvidence {
            round, msg_start, msg_end, history_generation: 1, tokens_at_start: u64::from(round) * 4_000,
            taint, mutated_files: muts, referenced_files: vec![], receipts: recs, reversibility: Reversibility::LocalOnly, irrev_reasons: vec![],
        }
    }

    #[test]
    fn dixit_pindyck_puiseux_cheaper_frontier_and_extreme_m2() {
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
        let (m1, m2) = truncated_geom_moments(1e-18, 1_000_000_000_000_000_000);
        assert!((m1 - 6.3212055883e17).abs() / 6.3212055883e17 < 1e-8);
        assert!((m2 - 2.6424111766e35).abs() / 2.6424111766e35 < 1e-8);
    }

    #[test]
    fn receipts_strict_boundaries_and_cross_platform_entry_budget() {
        assert_eq!(classify_receipt(0, "rg needle src/", r#"{"exit_code":1,"output":""}"#).0.outcome, Outcome::BenignProbe);
        assert_eq!(classify_receipt(0, "false && grep a b", r#"{"exit_code":1,"output":""}"#).0.outcome, Outcome::Failed);
        assert_eq!(classify_receipt(0, "sleep 1 & grep a b", r#"{"exit_code":1,"output":""}"#).0.outcome, Outcome::Failed);
        assert!(classify_receipt(0, "cat big", r#"{"exit_code":0,"output":"x","truncated_log":"p"}"#).1);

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
        // Gate 9: absolute/home path writes (incl. quoted & braced ${HOME}) are PotentiallyIrreversible.
        let p_rev = SessionPaths::from_root(&TempDir::new("yh-rev"), "s");
        for cmd in ["echo hi > /tmp/outside.txt", r#"echo hi > "/tmp/outside.txt""#, r#"touch "${HOME}/out.txt""#] {
            assert_eq!(classify_reversibility(&p_rev, &[cmd], false, SnapshotCoverage::Complete).0, Reversibility::PotentiallyIrreversible, "missed {cmd}");
        }
        // Gate 10: strike-key canonicalization matches even for unsorted 9-path order (b..i, a).
        let unsorted_nine: Vec<String> = ["b","c","d","e","f","g","h","i","a"].into_iter().map(str::to_owned).collect();
        let r_nine = mk_round(1, 1, 3, unsorted_nine.iter().map(|p| FileDelta { path: p.clone(), kind: "modify".into(), pre_digest: None, post_digest: Some("d".into()) }).collect(), vec![], Taint::Clean);
        let (_, _, summarized, _, _, _) = summarize_aborted_slice(&[&r_nine], Taint::Clean);
        assert_eq!(conflict_key(&unsorted_nine, 42), conflict_key(&summarized, 42));

        let dir = TempDir::new("yh-ctrl-budget");
        fs::create_dir_all(&dir).unwrap();
        for d in 0..45usize {
            let sub = dir.join(format!("d{d:02}"));
            fs::create_dir_all(&sub).unwrap();
            for s in 0..48usize { fs::create_dir_all(sub.join(format!("s{s:02}"))).unwrap(); }
        }
        assert_eq!(capture_workspace_snapshot(&dir, false).coverage, SnapshotCoverage::Partial);
    }

    #[test]
    fn clean_trajectory_ctw_stall_gate_and_true_readonly_cone() {
        let dir = TempDir::new("yh-ctrl-cone");
        let paths = SessionPaths::from_root(&dir, "s1");
        paths.ensure_dirs().unwrap();
        let hist = vec![
            json!({"role": "user", "content": "Diagnose"}),
            json!({"role": "assistant", "content": "", "tool_calls": [{"id": "r1"}]}), json!({"role": "tool", "tool_call_id": "r1", "content": "{\"exit_code\":0}"}),
            json!({"role": "assistant", "content": "", "tool_calls": [{"id": "r2"}]}), json!({"role": "tool", "tool_call_id": "r2", "content": "{\"exit_code\":0}"}),
            json!({"role": "assistant", "content": "", "tool_calls": [{"id": "r3"}]}), json!({"role": "tool", "tool_call_id": "r3", "content": "{\"exit_code\":0}"}),
        ];
        paths.save_history(&hist).unwrap();

        let mut st_clean = ControlState::default();
        for r in 1..=3u32 {
            st_clean.rounds.push_back(mk_round(r, (r as usize) * 2 - 1, (r as usize) * 2 + 1, vec![], vec![Receipt { ordinal: 0, action_hash: u64::from(r), diagnostic_hash: 0, outcome: Outcome::Success, err_snippet: String::new() }], Taint::Clean));
        }
        let mut prov = ProvenanceLedger::new("cone");
        assert!(st_clean.propose_backjump(&mut prov, &hist, 15.0, false, 10.0, 20_000, 20).is_none());

        let err_sig = classify_receipt(0, "cargo test", r#"{"exit_code":1,"output":"E0502 borrow"}"#).0.diagnostic_hash;
        let mut st_ro = ControlState::default();
        st_ro.rounds.push_back(mk_round(1, 1, 3, vec![], vec![Receipt { ordinal: 0, action_hash: 1, diagnostic_hash: 0, outcome: Outcome::Success, err_snippet: String::new() }], Taint::Clean));
        st_ro.rounds.push_back(mk_round(2, 3, 5, vec![], vec![Receipt { ordinal: 0, action_hash: 2, diagnostic_hash: err_sig, outcome: Outcome::Failed, err_snippet: "E0502".into() }], Taint::Clean));
        st_ro.rounds.push_back(mk_round(3, 5, 7, vec![], vec![Receipt { ordinal: 0, action_hash: 2, diagnostic_hash: err_sig, outcome: Outcome::Failed, err_snippet: "E0502".into() }], Taint::Clean));
        let prop = st_ro.propose_backjump(&mut prov, &hist, 0.0, false, 10.0, 20_000, 20).unwrap();
        assert_eq!((prop.target_round, prop.msg_cut), (2, 3));
    }

    #[test]
    fn conditional_nogood_invalidates_on_file_change_delete_recreate_success_and_expiry() {
        let dir = TempDir::new("yh-ctrl-ng");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("a.rs"), "v1").unwrap();
        let snap1 = capture_workspace_snapshot(&dir, true);
        let a_dig = entry_digest(&snap1.entries["a.rs"]);

        let mut st = ControlState { total_rounds: 5, ..ControlState::default() };
        st.nogoods.push_back(ConditionalNogood {
            id: 1, anchor_round: 3, msg_cut: 1, action_hash: 99, diagnostic_hash: 77,
            file_conditions: BTreeMap::from([("a.rs".into(), Some(a_dig)), ("gone.rs".into(), None)]),
            strikes: 1, expires_at_round: 10, taint: Taint::Clean, summary: "keep".into(),
        });
        st.prune_nogoods(&dir, &snap1, true, &[]);
        assert_eq!(st.nogoods.len(), 1);
        assert!(st.active_nogood_transient_note().unwrap().contains("keep"));

        let mut st_recreate = st.clone();
        fs::write(dir.join("gone.rs"), "back").unwrap();
        st_recreate.prune_nogoods(&dir, &capture_workspace_snapshot(&dir, true), true, &[]);
        assert!(st_recreate.nogoods.is_empty() && st_recreate.active_nogood_transient_note().is_none());
        let _ = fs::remove_file(dir.join("gone.rs"));

        let mut st_mod = st.clone();
        fs::write(dir.join("a.rs"), "v2_changed").unwrap();
        st_mod.prune_nogoods(&dir, &capture_workspace_snapshot(&dir, true), true, &[]);
        assert!(st_mod.nogoods.is_empty());

        let mut st_ok = st.clone();
        st_ok.prune_nogoods(&dir, &snap1, true, &[99]);
        assert!(st_ok.nogoods.is_empty());

        let mut st_exp = st;
        st_exp.total_rounds = 11;
        st_exp.prune_nogoods(&dir, &snap1, true, &[]);
        assert!(st_exp.nogoods.is_empty());
    }

    #[test]
    fn rewind_locks_finalizing_recovers_journal_avoids_empty_drop_strikes_and_fails_closed_on_corrupt_control() {
        let dir = TempDir::new("yh-ctrl-dur");
        let paths = SessionPaths::from_root(&dir, "s1");
        paths.ensure_dirs().unwrap();
        let hist = vec![
            json!({"role": "user", "content": "Real prompt"}),
            json!({"role": "assistant", "content": "big step ".repeat(1200)}),
            json!({"role": "assistant", "content": "more text ".repeat(1200)}),
        ];
        paths.save_history(&hist).unwrap();

        write_json_durable(&paths.turn_state_path(), &json!({"state": "finalizing"}), true).unwrap();
        assert!(rewind_session(&paths, Some(1), None, true).is_err());
        let _ = fs::remove_file(paths.turn_state_path());
        // Cross-thread kernel flock + out-of-order nested guard drop retains lock until last guard drops!
        let p_lock = paths.clone();
        let (tx_locked, rx_locked) = std::sync::mpsc::channel();
        let (tx_rel, rx_rel) = std::sync::mpsc::channel();
        let holder = thread::spawn(move || {
            let g_outer = acquire_session_lock(&p_lock, 0).unwrap();
            let g_inner = acquire_session_lock(&p_lock, 0).unwrap();
            drop(g_outer); // Outer dropped while inner still held -> kernel lock must remain held!
            let _ = tx_locked.send(());
            let _ = rx_rel.recv();
            drop(g_inner);
        });
        rx_locked.recv().unwrap();
        assert!(rewind_session(&paths, Some(1), None, true).is_err());
        let _ = tx_rel.send(());
        holder.join().unwrap();

        // Gate 4: Corrupt provenance preserves Owner authority even after sync + save + reload!
        fs::write(paths.provenance_path(), "{corrupt prov").unwrap();
        let mut p_corrupt = ProvenanceLedger::load_or_new(&paths);
        assert!(p_corrupt.tampered);
        p_corrupt.sync_history(&hist);
        p_corrupt.save_out_of_band(&paths).unwrap();
        assert!(rewind_session(&paths, Some(0), None, false).is_err(), "G4: tampered-then-saved Owner must remain protected");
        let _ = fs::remove_file(paths.provenance_path());

        paths.save_meter(&Meter { last_context_tokens: 100_000, ..Default::default() }).unwrap();
        let rw = rewind_session(&paths, Some(1), None, true).unwrap();
        assert_eq!(rw["applied"], true);
        assert!(ControlState::load_or_default(&paths).strikes_by_key.is_empty());
        // M7: Dropping >98% of bytes scales meter below 5% (no artificial 0.05 floor!).
        assert!(paths.load_meter().last_context_tokens < 5_000);
        assert!(!paths.rewind_journal_path().exists());

        let j_hist = vec![json!({"role": "user", "content": "Real prompt"}), json!({"role": "user", "content": "[harness:rewind] recovered"})];
        let j_ctrl = ControlState { history_generation: 9, residual_taint: Taint::Tainted, ..ControlState::default() };
        let j_prov = ProvenanceLedger::load_or_new(&paths).to_json_value().unwrap();
        write_json_durable(&paths.rewind_journal_path(), &RewindJournal { version: 1, history: j_hist.clone(), control: j_ctrl, meter: Some(Meter { last_context_tokens: 1234, ..Default::default() }), provenance_json: j_prov }, true).unwrap();
        assert!(recover_pending_rewind(&paths).unwrap());
        assert_eq!((paths.load_history().unwrap(), ControlState::load_or_default(&paths).history_generation, paths.load_meter().last_context_tokens), (j_hist, 9, 1234));
        assert!(!paths.rewind_journal_path().exists());

        fs::write(paths.control_path(), "{corrupt").unwrap();
        assert_eq!(load_residual_taint(&paths), Taint::Tainted);
        let bad_st = ControlState::load_or_default(&paths);
        assert!(bad_st.corrupt && bad_st.residual_taint == Taint::Tainted);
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

        // Gate 14: Fresh shadow session (dwell=0) accumulates shadow_dwell and recommends Frontier by turn 3 without mutating auto dwell/active/switches!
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
    }

    #[test]
    fn credit_health_classification_scoped_keys_earliest_probe_and_corrupt_reset() {
        // B1 + B7: Table-driven error classification covering real Gemini, OpenAI & policy payloads.
        let mk = |status, body: &str| ModelApiError { status, body: body.into(), retry_after_s: None };
        let gem_rl = mk(429, "RESOURCE_EXHAUSTED: Quota exceeded for requests per minute");
        assert!(gem_rl.is_rate_limited() && !gem_rl.is_quota_exhausted() && gem_rl.is_failover_eligible());
        let oai_spend = mk(429, "project_spend_limit_exceeded");
        assert!(oai_spend.is_quota_exhausted() && !oai_spend.is_rate_limited() && oai_spend.is_failover_eligible());
        let tpm = mk(429, "too many tokens per minute");
        assert!(tpm.is_rate_limited() && !tpm.is_context_overflow() && tpm.is_failover_eligible());
        let ctx = mk(400, "context budget exhausted");
        assert!(ctx.is_context_overflow() && !ctx.is_quota_exhausted() && !ctx.is_failover_eligible());
        let pol_refuse = mk(403, "Blocked by content filter");
        assert!(pol_refuse.is_policy_rejection() && !pol_refuse.is_failover_eligible());
        assert!(!mk(400, "invalid image").is_failover_eligible());
        assert!(!mk(400, "missing thought signature").is_failover_eligible());

        let dir = TempDir::new("yh-ctrl-credit");
        let paths = SessionPaths::from_root(&dir, "c1");
        paths.ensure_dirs().unwrap();
        paths.save_history(&[json!({"role": "user", "content": "hi"})]).unwrap();
        let pdir = dir.join("providers");
        crate::model::save_provider_profile(&pdir, "cmd", &build_profile_env_lines("openai_compat", Some("ds-flash"), Some("sk-1"), Some("https://a.example/v1"), None).unwrap()).unwrap();
        crate::model::save_provider_profile(&pdir, "gemini", &build_profile_env_lines("gemini", Some("g-hydro"), Some("sk-2"), None, None).unwrap()).unwrap();
        crate::model::save_provider_profile(&pdir, "openai", &build_profile_env_lines("openai", Some("gpt-terra"), Some("sk-3"), None, None).unwrap()).unwrap();

        let pol = RoutePolicy::from_args(Some("cmd|openai,openai:gpt-6.3-astra|gemini:gemini-4-neon"), Some("auto"));
        assert_eq!(pol.to_wire_route().as_deref(), Some("cmd|openai,openai:gpt-6.3-astra|gemini:gemini-4-neon"));
        let base = mock_provider("http://127.0.0.1:1/v1/chat/completions", "base");

        // B4: Transient 429 on bare `openai` uses `spec:openai` and MUST NOT block `openai:gpt-6.3-astra`!
        let rl = ModelApiError { status: 429, body: "rate limit".into(), retry_after_s: Some(45) };
        assert_eq!(record_provider_failure(&paths.root, "openai", &rl).unwrap(), ("rate_limited".into(), 45));
        let h1 = load_provider_health(&paths.root);
        let now = now_ms();
        assert!(spec_cooldown_until(&h1, "openai", now).is_some() && spec_cooldown_until(&h1, "openai:gpt-6.3-astra", now).is_none());

        // Hard 402 on `cmd` uses `profile:cmd` (>=2h); hard 402 on `gemini:gemini-4-neon` cools base `gemini`.
        let q402 = mk(402, "insufficient credit balance");
        assert!(record_provider_failure(&paths.root, "cmd", &q402).unwrap().1 >= 7_200);
        let _ = record_provider_failure(&paths.root, "gemini:gemini-4-neon", &q402);

        // B5: Cool `openai:gpt-6.3-astra` for 15s (earlier than `openai` 45s & `cmd` 7200s): all-cooled probe MUST pick `openai:gpt-6.3-astra` across tiers!
        let rl15 = ModelApiError { status: 429, body: "rate limit".into(), retry_after_s: Some(15) };
        let _ = record_provider_failure(&paths.root, "openai:gpt-6.3-astra", &rl15);
        let sel_probe = select_turn_provider(&base, &paths, &pdir, None, &pol, 20);
        assert_eq!(sel_probe.active_spec.as_deref(), Some("openai:gpt-6.3-astra"), "B5: must probe globally earliest-expiring spec");

        // Wave 2 probe lease & generation fence: `openai:gpt-6.3-astra` is now leased, so a concurrent caller skips it
        // (picking the next unleased cooled spec `openai`), and a stale HTTP 200 cannot wipe a newer failure across scopes!
        assert!(try_admit_provider(&paths.root, "openai:gpt-6.3-astra", 30_000).is_none(), "active probe lease must block stampede");
        let sel_probe2 = select_turn_provider(&base, &paths, &pdir, None, &pol, 20);
        assert_eq!(sel_probe2.active_spec.as_deref(), Some("openai"), "second concurrent caller must skip leased candidate");
        // Cross-scope generation fence (P1 #4): spec gen < subsequent profile:openai 402 gen -> old success must NOT wipe profile failure!
        let lease_gen = sel_probe.admission_gen.unwrap();
        let _ = record_provider_failure(&paths.root, "openai:gpt-6.3-astra", &q402); // creates profile:openai with higher monotonic gen!
        record_provider_success(&paths.root, "openai:gpt-6.3-astra", Some(lease_gen)); // stale success -> must NOT wipe!
        assert!(spec_cooldown_until(&load_provider_health(&paths.root), "openai:gpt-6.3-astra", now_ms()).is_some());
        assert!(load_provider_health(&paths.root).contains_key("profile:openai"), "newer profile failure must survive stale spec success");

        // Targeted reset restores `cmd` (while frontier remains cooled, so router falls back to healthy `cmd`).
        assert!(clear_provider_health(&paths.root, Some("cmd")).unwrap() >= 1);
        assert_eq!(select_turn_provider(&base, &paths, &pdir, None, &pol, 20).active_spec.as_deref(), Some("cmd"));
        let fresh_gen = try_admit_provider(&paths.root, "openai:gpt-6.3-astra", 30_000).unwrap();
        // Regression: outstanding lease must still block admission even if cooldown timestamp already expired!
        {
            let mut m = load_raw_health_strict(&paths.root).unwrap();
            if let Some(c) = m.get_mut("spec:openai:gpt-6.3-astra") { c.until_ms = 1; }
            if let Some(c) = m.get_mut("profile:openai") { c.until_ms = 1; }
            write_json_durable(&provider_health_path(&paths.root), &m, true).unwrap();
        }
        assert!(try_admit_provider(&paths.root, "openai:gpt-6.3-astra", 30_000).is_none(), "active lease must block even after cooldown expiry");
        // Regression: delayed older failure must NOT clear another active probe's lease!
        let _ = record_provider_failure_fenced(&paths.root, "openai:gpt-6.3-astra", &rl15, Some(1));
        assert!(try_admit_provider(&paths.root, "openai:gpt-6.3-astra", 30_000).is_none(), "delayed failure must preserve live probe lease");
        record_provider_success(&paths.root, "openai:gpt-6.3-astra", None); // None must NOT clear
        assert!(!load_raw_health_strict(&paths.root).unwrap().is_empty());
        // The delayed failure bumped gen > fresh_gen; verify own probe failure releases lease so a new probe can be admitted.
        let cur_g = load_raw_health_strict(&paths.root).unwrap().values().map(|c| c.gen).max().unwrap_or(fresh_gen);
        let _ = record_provider_failure_fenced(&paths.root, "openai:gpt-6.3-astra", &rl15, Some(cur_g));
        let final_gen = try_admit_provider(&paths.root, "openai:gpt-6.3-astra", 30_000).unwrap();
        record_provider_success(&paths.root, "openai:gpt-6.3-astra", Some(final_gen));
        assert!(spec_cooldown_until(&load_provider_health(&paths.root), "openai:gpt-6.3-astra", now_ms()).is_none());
        fs::write(provider_health_path(&paths.root), "{corrupt").unwrap();
        assert!(try_admit_provider(&paths.root, "cmd", 30_000).is_none(), "corrupt health file must fail closed on admission");
        assert!(clear_provider_health(&paths.root, Some("cmd")).is_err());
        assert_eq!(clear_provider_health(&paths.root, None).unwrap(), 1);
    }
}
