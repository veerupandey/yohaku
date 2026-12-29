use crate::session::{read_json, write_json};
use anyhow::{ensure, Context, Result};
use base64::Engine;
use std::{borrow::Cow, collections::{BTreeMap, HashMap, VecDeque}, fs, io::Write, path::{Path, PathBuf}, process::{Command, Stdio}, sync::{Arc, Mutex, OnceLock}, time::{Duration, Instant, SystemTime}};

const KEYCHAIN_SERVICE: &str = "yohaku-secret";
const CACHE_TTL: Duration = Duration::from_secs(60);
const MAX_SECRET_BYTES: usize = 16_384;

struct CachedSecrets { backend: &'static str, mtime: Option<SystemTime>, loaded_at: Instant, values: BTreeMap<String, String>, redactor: Arc<Redactor> }
fn secret_cache() -> &'static Mutex<HashMap<PathBuf, CachedSecrets>> { static C: OnceLock<Mutex<HashMap<PathBuf, CachedSecrets>>> = OnceLock::new(); C.get_or_init(|| Mutex::new(HashMap::new())) }

pub fn normalize_name(raw: &str) -> Result<String> {
    let trimmed = raw.trim().chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_uppercase() } else { '_' }).collect::<String>().trim_matches('_').to_owned();
    ensure!(!trimmed.is_empty() && trimmed.len() <= 64, "secret name must contain 1–64 letters/digits");
    Ok(trimmed)
}

pub fn env_var_name(name: &str) -> String { format!("YOHAKU_SECRET_{name}") }

fn backend() -> &'static str {
    match std::env::var("YOHAKU_SECRET_BACKEND").ok().as_deref().map(str::to_ascii_lowercase).as_deref() {
        Some("file") => "file", Some("keychain") => "keychain", Some("dpapi") => "dpapi",
        _ if cfg!(target_os = "macos") => "keychain", _ if cfg!(target_os = "windows") => "dpapi", _ => "file",
    }
}

pub fn list_names(state_dir: &Path) -> Vec<String> {
    if backend() == "file" { load_file_vault(state_dir).into_keys().collect() }
    else { read_json(&state_dir.join("secrets-index.json")).unwrap_or_default() }
}

pub fn set(state_dir: &Path, raw_name: &str, value: &str) -> Result<String> {
    fs::create_dir_all(state_dir)?;
    let (name, value) = (normalize_name(raw_name)?, value.trim_end_matches(&['\r', '\n'][..]));
    ensure!(!value.is_empty() && value.len() <= MAX_SECRET_BYTES, "secret value must be 1–{MAX_SECRET_BYTES} bytes");
    match backend() {
        "keychain" => {
            let hex: String = value.as_bytes().iter().map(|b| format!("{b:02x}")).collect();
            let mut child = Command::new("security").arg("-i").stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().context("run macOS security CLI")?;
            if let Some(mut stdin) = child.stdin.take() { writeln!(stdin, "add-generic-password -U -s {KEYCHAIN_SERVICE} -a {name} -X {hex}")?; }
            let out = child.wait_with_output().context("wait macOS security CLI")?;
            ensure!(out.status.success() && !String::from_utf8_lossy(&out.stderr).contains("security:"), "Keychain save failed (unlock Keychain or set YOHAKU_SECRET_BACKEND=file)");
            update_index(state_dir, &name, true)?;
        }
        "dpapi" => {
            let dir = state_dir.join("secrets-dpapi");
            fs::create_dir_all(&dir)?;
            ensure!(Command::new("powershell.exe").args(["-NoProfile", "-NonInteractive", "-Command", "$s = ConvertTo-SecureString $env:YH_VAL -AsPlainText -Force; ConvertFrom-SecureString $s | Set-Content -LiteralPath $env:YH_OUT -NoNewline"]).env("YH_VAL", value).env("YH_OUT", dir.join(format!("{name}.enc"))).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().context("Windows DPAPI")?.success(), "DPAPI save failed");
            update_index(state_dir, &name, true)?;
        }
        _ => {
            let mut map = load_file_vault(state_dir);
            map.insert(name.clone(), value.to_owned());
            write_json(&state_dir.join("secrets.json"), &map, true)?;
        }
    }
    if let Ok(mut c) = secret_cache().lock() { c.remove(state_dir); }
    Ok(name)
}

pub fn delete(state_dir: &Path, raw_name: &str) -> Result<bool> {
    let name = normalize_name(raw_name)?;
    let removed = match backend() {
        "keychain" => { let _ = Command::new("security").args(["delete-generic-password", "-s", KEYCHAIN_SERVICE, "-a", &name]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status(); update_index(state_dir, &name, false)? }
        "dpapi" => { let _ = fs::remove_file(state_dir.join("secrets-dpapi").join(format!("{name}.enc"))); update_index(state_dir, &name, false)? }
        _ => { let mut map = load_file_vault(state_dir); let had = map.remove(&name).is_some(); if had { write_json(&state_dir.join("secrets.json"), &map, true)?; } had }
    };
    if let Ok(mut c) = secret_cache().lock() { c.remove(state_dir); }
    Ok(removed)
}

pub fn resolve_all(state_dir: &Path) -> BTreeMap<String, String> { resolve_with_redactor(state_dir).0 }

pub fn resolve_with_redactor(state_dir: &Path) -> (BTreeMap<String, String>, Arc<Redactor>) {
    let kind = backend();
    let mtime = fs::metadata(state_dir.join(if kind == "file" { "secrets.json" } else { "secrets-index.json" })).and_then(|m| m.modified()).ok();
    if let Ok(cache) = secret_cache().lock() {
        if let Some(e) = cache.get(state_dir).filter(|e| e.backend == kind && e.mtime == mtime && e.loaded_at.elapsed() < CACHE_TTL) {
            return (e.values.clone(), e.redactor.clone());
        }
    }
    let raw: BTreeMap<String, String> = match kind {
        "keychain" => list_names(state_dir).into_iter().filter_map(|n| {
            let out = Command::new("security").args(["find-generic-password", "-s", KEYCHAIN_SERVICE, "-a", &n, "-w"]).stdin(Stdio::null()).output().ok()?;
            out.status.success().then(|| (n, String::from_utf8_lossy(&out.stdout).trim_end_matches(&['\r', '\n'][..]).to_owned()))
        }).collect(),
        "dpapi" => { let names = list_names(state_dir); if names.is_empty() { BTreeMap::new() } else { read_all_dpapi(state_dir, &names).unwrap_or_default() } }
        _ => load_file_vault(state_dir),
    };
    let resolved: BTreeMap<String, String> = raw.into_iter().filter_map(|(k, v)| {
        let val = if v.starts_with("op://") {
            match Command::new("op").args(["read", &v]).stdin(Stdio::null()).stderr(Stdio::null()).output() {
                Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim_end_matches(&['\r', '\n'][..]).to_owned(),
                _ => {
                    eprintln!("warning: failed to resolve 1Password secret {}", env_var_name(&k));
                    return None;
                }
            }
        } else { v };
        (!val.is_empty()).then_some((k, val))
    }).collect();
    let redactor = Arc::new(Redactor::from_map(&resolved));
    if let Ok(mut cache) = secret_cache().lock() {
        cache.insert(state_dir.to_path_buf(), CachedSecrets { backend: kind, mtime, loaded_at: Instant::now(), values: resolved.clone(), redactor: redactor.clone() });
    }
    (resolved, redactor)
}

pub fn redactor_for_map(secrets: &BTreeMap<String, String>) -> Arc<Redactor> { Arc::new(Redactor::from_map(secrets)) }

// ---- Compact Forward Aho-Corasick + BLM Finite-Offset All-Phase Stream Redactor ----

const B64_LUT: [u8; 256] = {
    let mut t = [0xFFu8; 256];
    let mut i = 0u8;
    while i < 26 { t[(b'A' + i) as usize] = i; t[(b'a' + i) as usize] = i + 26; i += 1; }
    let mut d = 0u8;
    while d < 10 { t[(b'0' + d) as usize] = d + 52; d += 1; }
    t[b'+' as usize] = 62; t[b'-' as usize] = 62;
    t[b'/' as usize] = 63; t[b'_' as usize] = 63;
    t
};

const HEX_LUT: [u8; 256] = {
    let mut t = [0xFFu8; 256];
    let mut d = 0u8;
    while d < 10 { t[(b'0' + d) as usize] = d; d += 1; }
    let mut i = 0u8;
    while i < 6 { t[(b'a' + i) as usize] = i + 10; t[(b'A' + i) as usize] = i + 10; i += 1; }
    t
};

#[derive(Clone, Default)]
struct AcNode { fail: u32, match_len: u32, depth: u32, edge_start: u32, edge_len: u16 }

#[derive(Clone)]
struct AcMatcher { root: [u32; 256], nodes: Vec<AcNode>, edge_bytes: Vec<u8>, edge_next: Vec<u32>, max_len: usize }

impl AcMatcher {
    fn build<'a>(patterns: impl IntoIterator<Item = &'a [u8]>) -> Self {
        let mut tmp_edges: Vec<Vec<(u8, u32)>> = vec![Vec::new()];
        let mut match_lens: Vec<u32> = vec![0];
        let mut depths: Vec<u32> = vec![0];
        let mut max_len = 0usize;
        for pat in patterns {
            if pat.is_empty() || pat.len() > u32::MAX as usize { continue; }
            max_len = max_len.max(pat.len());
            let mut cur = 0usize;
            for &b in pat {
                if let Some(&(_, nxt)) = tmp_edges[cur].iter().find(|&&(c, _)| c == b) { cur = nxt as usize; }
                else {
                    let nxt = tmp_edges.len() as u32;
                    let d = depths[cur] + 1;
                    tmp_edges[cur].push((b, nxt));
                    tmp_edges.push(Vec::new());
                    match_lens.push(0);
                    depths.push(d);
                    cur = nxt as usize;
                }
            }
            match_lens[cur] = match_lens[cur].max(pat.len() as u32);
        }
        let mut root = [0u32; 256];
        let mut fail = vec![0u32; tmp_edges.len()];
        let mut q = VecDeque::new();
        for &(b, nxt) in &tmp_edges[0] { root[b as usize] = nxt; q.push_back(nxt as usize); }
        while let Some(u) = q.pop_front() {
            let children = tmp_edges[u].clone();
            for (b, v) in children {
                let mut f = fail[u];
                while f != 0 && !tmp_edges[f as usize].iter().any(|&(c, _)| c == b) { f = fail[f as usize]; }
                let fv = if f == 0 { root[b as usize] } else { tmp_edges[f as usize].iter().find(|&&(c, _)| c == b).map_or(0, |&(_, x)| x) };
                fail[v as usize] = fv;
                match_lens[v as usize] = match_lens[v as usize].max(match_lens[fv as usize]);
                q.push_back(v as usize);
            }
        }
        let (mut nodes, mut edge_bytes, mut edge_next) = (Vec::with_capacity(tmp_edges.len()), Vec::new(), Vec::new());
        for (i, edges) in tmp_edges.into_iter().enumerate() {
            let start = edge_bytes.len() as u32;
            let len = edges.len() as u16;
            for (b, nxt) in edges { edge_bytes.push(b); edge_next.push(nxt); }
            nodes.push(AcNode { fail: fail[i], match_len: match_lens[i], depth: depths[i], edge_start: start, edge_len: len });
        }
        Self { root, nodes, edge_bytes, edge_next, max_len }
    }

    #[inline]
    fn step(&self, mut state: u32, b: u8) -> u32 {
        while state != 0 {
            let n = &self.nodes[state as usize];
            let (lo, hi) = (n.edge_start as usize, n.edge_start as usize + n.edge_len as usize);
            if let Some(pos) = self.edge_bytes[lo..hi].iter().position(|&c| c == b) { return self.edge_next[lo + pos]; }
            state = n.fail;
        }
        self.root[b as usize]
    }

    #[inline]
    fn match_len(&self, state: u32) -> u32 { self.nodes[state as usize].match_len }
    #[inline]
    fn depth(&self, state: u32) -> u32 { self.nodes[state as usize].depth }
    #[inline]
    fn can_start(&self, b: u8) -> bool { self.root[b as usize] != 0 }
}

#[derive(Clone)]
pub struct Redactor { raw_ac: AcMatcher, dec_ac: AcMatcher, max_b64_span: usize, max_hex_span: usize }

fn secret_variants(secrets: &BTreeMap<String, String>) -> Vec<String> {
    let mut out = Vec::new();
    for val in secrets.values().filter(|v| v.len() >= 4) {
        out.push(val.clone());
        if val.contains("\r\n") {
            let lf = val.replace("\r\n", "\n");
            if lf.len() >= 4 { out.push(lf); }
        }
    }
    out
}

impl Redactor {
    fn from_matchers(raw_ac: AcMatcher, dec_ac: AcMatcher) -> Self {
        let max_b64_span = if dec_ac.max_len > 0 { ((dec_ac.max_len * 4) / 3).saturating_mul(2).saturating_add(256) } else { 0 };
        let max_hex_span = if dec_ac.max_len > 0 { dec_ac.max_len.saturating_mul(4).saturating_add(256) } else { 0 };
        Self { raw_ac, dec_ac, max_b64_span, max_hex_span }
    }

    pub fn from_map(secrets: &BTreeMap<String, String>) -> Self {
        let (mut raw_pats, mut dec_pats): (Vec<Vec<u8>>, Vec<Vec<u8>>) = (Vec::new(), Vec::new());
        for val in secret_variants(secrets) {
            raw_pats.push(val.as_bytes().to_vec());
            dec_pats.push(val.as_bytes().to_vec());
            let enc: String = url::form_urlencoded::byte_serialize(val.as_bytes()).collect();
            if enc != val { raw_pats.push(enc.into_bytes()); }
            if let Ok(js) = serde_json::to_string(&val) {
                let inner = js.trim_matches('"');
                if inner != val && inner.len() >= 4 { raw_pats.push(inner.as_bytes().to_vec()); }
            }
        }
        Self::from_matchers(AcMatcher::build(raw_pats.iter().map(Vec::as_slice)), AcMatcher::build(dec_pats.iter().map(Vec::as_slice)))
    }

    pub fn from_needles(needles: &[String]) -> Self {
        let pats: Vec<&[u8]> = needles.iter().filter(|s| !s.is_empty()).map(String::as_bytes).collect();
        let raw_ac = AcMatcher::build(pats.iter().copied());
        let dec_ac = AcMatcher::build(pats.into_iter().filter(|p| p.len() >= 4));
        Self::from_matchers(raw_ac, dec_ac)
    }

    pub fn is_empty(&self) -> bool { self.raw_ac.max_len == 0 && self.dec_ac.max_len == 0 }

    pub fn redact_str<'a>(self: &Arc<Self>, input: &'a str) -> Cow<'a, str> {
        if input.is_empty() || self.is_empty() { return Cow::Borrowed(input); }
        let mut st = RedactorStream::new(Arc::clone(self));
        let mut out = Vec::new();
        st.push(input.as_bytes(), &mut |c| out.extend_from_slice(c));
        if !st.finish_collect(&mut out) { return Cow::Borrowed(input); }
        Cow::Owned(String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()))
    }
}

pub fn redact_with_redactor<'a>(input: &'a str, red: &Arc<Redactor>) -> Cow<'a, str> { red.redact_str(input) }

pub struct RedactorStream {
    red: Arc<Redactor>, pos: u64, held_base: u64, held: VecDeque<u8>, active_end: Option<u64>, pending: VecDeque<(u64, u64)>,
    q_raw: u32, q_b64: [u32; 4], acc24: u32, b64_n: u64, b64_base: u64, b64_pos: VecDeque<u64>, b64_pad_rem: u8,
    q_hex: [u32; 2], acc8: u8, hex_n: u64, hex_base: u64, hex_pos: VecDeque<u64>, csi: u8, pending_bs: bool, any_match: bool,
}

impl RedactorStream {
    pub fn new(red: Arc<Redactor>) -> Self {
        Self {
            red, pos: 0, held_base: 0, held: VecDeque::new(), active_end: None, pending: VecDeque::new(),
            q_raw: 0, q_b64: [0; 4], acc24: 0, b64_n: 0, b64_base: 0, b64_pos: VecDeque::new(), b64_pad_rem: 0,
            q_hex: [0; 2], acc8: 0, hex_n: 0, hex_base: 0, hex_pos: VecDeque::new(), csi: 0, pending_bs: false, any_match: false,
        }
    }
    pub fn is_noop(&self) -> bool { self.red.is_empty() }
    fn reset_b64(&mut self) { self.q_b64 = [0; 4]; self.acc24 = 0; self.b64_n = 0; self.b64_base = 0; self.b64_pos.clear(); }
    fn reset_hex(&mut self) { self.q_hex = [0; 2]; self.acc8 = 0; self.hex_n = 0; self.hex_base = 0; self.hex_pos.clear(); }
    fn reset_encoded(&mut self) { self.reset_b64(); self.reset_hex(); self.b64_pad_rem = 0; }

    fn safe_limit(&self) -> u64 {
        // Exact zero-latency holdback: no future raw_ac match can start before `pos - depth(q_raw)`.
        let mut safe = self.pos.saturating_sub(u64::from(self.red.raw_ac.depth(self.q_raw)));
        if !self.b64_pos.is_empty() {
            let max_d = self.q_b64.iter().map(|&q| self.red.dec_ac.depth(q) as usize).max().unwrap_or(0);
            let keep = if max_d > 0 {
                ((max_d * 8 + 12) / 6) + 3
            } else {
                // Only hold trailing partial base64 symbols if their unresolved bits can complete into a dec_ac start byte.
                let bits = self.b64_n * 6;
                let can_complete = (0..4usize).any(|p| {
                    let off = 2 * p as u64;
                    if bits <= off { return false; }
                    let rem = ((bits - off) & 7) as u32;
                    if rem == 0 { return false; }
                    let prefix = self.acc24 & ((1u32 << rem) - 1);
                    let shift = 8 - rem;
                    (0..(1u32 << shift)).any(|lo| self.red.dec_ac.can_start(((prefix << shift) | lo) as u8))
                });
                if can_complete { 3 } else { 0 }
            };
            if keep > 0 {
                let idx = self.b64_pos.len().saturating_sub(keep);
                if let Some(&p) = self.b64_pos.get(idx) { safe = safe.min(p); }
            }
        }
        if !self.hex_pos.is_empty() {
            let max_d = self.q_hex.iter().map(|&q| self.red.dec_ac.depth(q) as usize).max().unwrap_or(0);
            let keep = if max_d > 0 {
                max_d * 2 + 2
            } else {
                // Trailing hex digit is always the unresolved high nibble for the alternate hex phase regardless of hex_n parity.
                let hi = (self.acc8 & 0x0F) << 4;
                if (0..16u8).any(|lo| self.red.dec_ac.can_start(hi | lo)) { 1 } else { 0 }
            };
            if keep > 0 {
                let idx = self.hex_pos.len().saturating_sub(keep);
                if let Some(&p) = self.hex_pos.get(idx) { safe = safe.min(p); }
            }
        }
        safe
    }

    fn discard_held_to(&mut self, target: u64) {
        let take = (target.saturating_sub(self.held_base) as usize).min(self.held.len());
        self.held.drain(..take);
        self.held_base += take as u64;
    }

    fn add_interval(&mut self, start: u64, end: u64) {
        if start >= end { return; }
        self.any_match = true;
        if let Some(mut ae) = self.active_end {
            if start <= ae {
                ae = ae.max(end);
                while let Some(&(ps, pe)) = self.pending.front() { if ps > ae { break; } self.pending.pop_front(); ae = ae.max(pe); }
                self.discard_held_to(ae);
                self.active_end = Some(ae);
                return;
            }
        }
        debug_assert!(start >= self.held_base, "interval start {start} < held_base {}", self.held_base);
        let (mut s, mut e) = (start.max(self.held_base), end);
        while let Some(&(ps, pe)) = self.pending.back() {
            if pe < s { break; }
            self.pending.pop_back(); s = s.min(ps); e = e.max(pe);
        }
        self.pending.push_back((s, e));
    }

    fn step_encoded(&mut self, b: u8, pos: u64) {
        if self.red.dec_ac.max_len == 0 { return; }
        let (bs, hs) = (self.red.max_b64_span as u64, self.red.max_hex_span as u64);
        while self.b64_pos.front().is_some_and(|&p| pos.saturating_sub(p) > bs) { self.b64_pos.pop_front(); self.b64_base += 1; }
        while self.hex_pos.front().is_some_and(|&p| pos.saturating_sub(p) > hs) { self.hex_pos.pop_front(); self.hex_base += 1; }
        if b == b'=' && self.b64_pad_rem > 0 {
            if self.active_end == Some(pos) || self.pending.back().is_some_and(|&(_, e)| e == pos) { self.add_interval(pos, pos + 1); }
            self.b64_pad_rem -= 1; self.reset_b64(); self.reset_hex(); return;
        }
        self.b64_pad_rem = 0;
        if self.csi > 0 {
            if self.csi == 1 && b == b'[' { self.csi = 2; return; }
            if self.csi >= 2 && (0x20..=0x3F).contains(&b) && self.csi < 34 { self.csi += 1; return; }
            let fin = self.csi >= 2 && (0x40..=0x7E).contains(&b);
            self.csi = 0;
            if fin { return; }
            self.reset_encoded();
        }
        if b == 0x1B { self.csi = 1; return; }
        if self.pending_bs { self.pending_bs = false; if b == b'n' || b == b'r' { return; } self.reset_encoded(); }
        if b == b'\\' { self.pending_bs = true; return; }
        if b == b'\r' || b == b'\n' { return; }

        let d64 = B64_LUT[b as usize];
        if d64 < 64 {
            self.acc24 = ((self.acc24 << 6) | u32::from(d64)) & 0x00FF_FFFF;
            self.b64_n += 1; self.b64_pos.push_back(pos);
            let cap = (self.red.dec_ac.max_len * 4) / 3 + 8;
            while self.b64_pos.len() > cap { self.b64_pos.pop_front(); self.b64_base += 1; }
            let (bits, mut pad_need) = (self.b64_n * 6, 0u8);
            for p in 0..4usize {
                let o = (bits + 8 - (2 * p as u64)) & 7;
                if o < 6 && bits >= (2 * p as u64) + 8 + o {
                    let ns = self.red.dec_ac.step(self.q_b64[p], ((self.acc24 >> o) & 0xFF) as u8);
                    self.q_b64[p] = ns;
                    let ml = self.red.dec_ac.match_len(ns);
                    if ml > 0 {
                        if let Some(rs) = ((bits - o - u64::from(ml) * 8) / 6).checked_sub(self.b64_base).and_then(|i| self.b64_pos.get(i as usize).copied()).or_else(|| self.b64_pos.front().copied()) {
                            self.add_interval(rs, pos + 1);
                            pad_need = pad_need.max(match o { 4 if (self.acc24 & 0x0F) == 0 => 2, 2 if (self.acc24 & 0x03) == 0 => 1, _ => 0 });
                        }
                    }
                }
            }
            self.b64_pad_rem = pad_need;
        } else { self.reset_b64(); }

        let d16 = HEX_LUT[b as usize];
        if d16 < 16 {
            self.acc8 = (self.acc8 << 4) | d16;
            self.hex_n += 1; self.hex_pos.push_back(pos);
            let cap = self.red.dec_ac.max_len * 2 + 4;
            while self.hex_pos.len() > cap { self.hex_pos.pop_front(); self.hex_base += 1; }
            if self.hex_n >= 2 {
                let p = (self.hex_n & 1) as usize;
                let ns = self.red.dec_ac.step(self.q_hex[p], self.acc8);
                self.q_hex[p] = ns;
                let ml = self.red.dec_ac.match_len(ns);
                if ml > 0 {
                    if let Some(rs) = (self.hex_n - u64::from(ml) * 2).checked_sub(self.hex_base).and_then(|i| self.hex_pos.get(i as usize).copied()).or_else(|| self.hex_pos.front().copied()) {
                        self.add_interval(rs, pos + 1);
                    }
                }
            }
        } else { self.reset_hex(); }
    }

    fn drain_raw(&mut self, n: usize, emit: &mut impl FnMut(&[u8])) {
        if n == 0 { return; }
        let (a, b) = self.held.as_slices();
        let take_a = n.min(a.len());
        if take_a > 0 { emit(&a[..take_a]); }
        if n > take_a { emit(&b[..n - take_a]); }
        self.held.drain(..n); self.held_base += n as u64;
    }

    fn flush_to(&mut self, safe: u64, flush_all: bool, emit: &mut impl FnMut(&[u8])) {
        if let Some(ae) = self.active_end {
            if flush_all || ae < safe { self.active_end = None; } else { return; }
        }
        while let Some(&(s, e)) = self.pending.front() {
            if !flush_all && s > safe { break; }
            self.pending.pop_front();
            self.drain_raw(s.saturating_sub(self.held_base) as usize, emit);
            emit(b"[REDACTED]");
            self.discard_held_to(e);
            if !flush_all && e >= safe { self.active_end = Some(e); return; }
        }
        let safe_end = if flush_all { self.pos } else { self.pending.front().map_or(safe, |&(s, _)| safe.min(s)) };
        let take = (safe_end.saturating_sub(self.held_base) as usize).min(self.held.len());
        self.drain_raw(take, emit);
    }

    pub fn push(&mut self, bytes: &[u8], emit: &mut impl FnMut(&[u8])) {
        if self.red.is_empty() { emit(bytes); return; }
        let flush_stride = self.red.raw_ac.max_len.max(self.red.max_b64_span).max(self.red.max_hex_span).saturating_add(4096);
        for &b in bytes {
            let pos = self.pos;
            self.held.push_back(b);
            if self.red.raw_ac.max_len > 0 {
                self.q_raw = self.red.raw_ac.step(self.q_raw, b);
                let ml = self.red.raw_ac.match_len(self.q_raw);
                if ml > 0 { self.add_interval(pos + 1 - u64::from(ml), pos + 1); }
            }
            self.step_encoded(b, pos);
            self.pos += 1;
            if self.held.len() >= flush_stride { let lim = self.safe_limit(); self.flush_to(lim, false, emit); }
        }
        let lim = self.safe_limit();
        if lim > self.held_base || self.active_end.is_some() { self.flush_to(lim, false, emit); }
    }

    pub fn finish(&mut self, emit: &mut impl FnMut(&[u8])) -> bool { if self.red.is_empty() { return false; } self.flush_to(self.pos, true, emit); self.any_match }
    fn finish_collect(&mut self, out: &mut Vec<u8>) -> bool { if !self.any_match { return false; } self.flush_to(self.pos, true, &mut |c| out.extend_from_slice(c)); true }
}

pub fn needles(secrets: &BTreeMap<String, String>) -> Vec<String> {
    let mut list = Vec::new();
    for val in secret_variants(secrets) {
        let enc: String = url::form_urlencoded::byte_serialize(val.as_bytes()).collect();
        if enc != val { list.push(enc); }
        let b64 = base64::engine::general_purpose::STANDARD.encode(val.as_bytes());
        if b64.len() >= 6 { list.push(b64); }
        let b64u = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(val.as_bytes());
        if b64u.len() >= 6 { list.push(b64u); }
        if let Ok(js) = serde_json::to_string(&val) {
            let inner = js.trim_matches('"');
            if inner != val && inner.len() >= 4 { list.push(inner.to_owned()); }
        }
        list.push(val);
    }
    list.sort_by_key(|b| std::cmp::Reverse(b.len()));
    list.dedup();
    list
}

pub fn redact_cow<'a>(input: &'a str, needles: &[String]) -> Cow<'a, str> {
    if input.is_empty() || needles.is_empty() { return Cow::Borrowed(input); }
    Arc::new(Redactor::from_needles(needles)).redact_str(input)
}
pub fn redact_with_needles(input: &str, needles: &[String]) -> String { redact_cow(input, needles).into_owned() }
pub fn redact(input: &str, secrets: &BTreeMap<String, String>) -> String {
    if input.is_empty() || secrets.is_empty() { input.to_owned() } else { Arc::new(Redactor::from_map(secrets)).redact_str(input).into_owned() }
}

fn update_index(state_dir: &Path, name: &str, insert: bool) -> Result<bool> {
    let mut names = list_names(state_dir);
    let changed = if insert { let add = !names.iter().any(|n| n == name); if add { names.push(name.to_owned()); names.sort(); } add }
    else { let b = names.len(); names.retain(|n| n != name); names.len() != b };
    if changed { write_json(&state_dir.join("secrets-index.json"), &names, true)?; }
    Ok(changed)
}

fn read_all_dpapi(state_dir: &Path, names: &[String]) -> Result<BTreeMap<String, String>> {
    let out = Command::new("powershell.exe").args(["-NoProfile", "-NonInteractive", "-Command", "$res = @{}; foreach ($n in (ConvertFrom-Json $env:YH_NAMES)) { $f = Join-Path $env:YH_DIR \"$n.enc\"; if (Test-Path -LiteralPath $f) { $enc = Get-Content -LiteralPath $f -Raw; $s = ConvertTo-SecureString $enc; $res[$n] = [Runtime.InteropServices.Marshal]::PtrToStringAuto([Runtime.InteropServices.Marshal]::SecureStringToBSTR($s)) } }; $res | ConvertTo-Json -Compress"]).env("YH_DIR", state_dir.join("secrets-dpapi")).env("YH_NAMES", serde_json::to_string(names)?).output()?;
    ensure!(out.status.success(), "batch DPAPI decrypt failed");
    Ok(serde_json::from_slice(&out.stdout)?)
}

fn load_file_vault(state_dir: &Path) -> BTreeMap<String, String> { read_json(&state_dir.join("secrets.json")).unwrap_or_default() }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_and_redacts_secrets() {
        assert_eq!(normalize_name("gmail-app pass").unwrap(), "GMAIL_APP_PASS");
        let mut map = BTreeMap::new();
        map.insert("STORE_API_KEY".into(), "S3cr3t!Pass#9".into());
        let b64 = base64::engine::general_purpose::STANDARD.encode("S3cr3t!Pass#9");
        let scrubbed = redact(&format!("logged in with S3cr3t!Pass#9 and encoded {b64} and S3cr3t%21Pass%239"), &map);
        assert!(!scrubbed.contains("S3cr3t!Pass#9") && !scrubbed.contains(&b64) && !scrubbed.contains("S3cr3t%21Pass%239"));
        assert_eq!(scrubbed.matches("[REDACTED]").count(), 3);

        // BLM all-phase Base64 (Basic auth phase 2, wrapped, ANSI CSI, JSON \n), Hex, non-reentrant REDACT, 1-byte chunk invariance, binary fidelity
        let mut m2 = BTreeMap::new();
        m2.insert("K1".into(), "S3cr3t!Pass#9".into());
        m2.insert("K2".into(), "REDACT".into());
        let red = redactor_for_map(&m2);
        let basic = base64::engine::general_purpose::STANDARD.encode("user:S3cr3t!Pass#9");
        let wrapped = format!("{}\r\n\x1b[31m{}\\n{}", &basic[..8], &basic[8..16], &basic[16..]);
        let hex: String = "S3cr3t!Pass#9".bytes().map(|b| format!("{b:02x}")).collect();
        let mut payload = Vec::new();
        payload.extend_from_slice(&[0xFF, 0xFE, 0x00]); // raw binary prefix must survive verbatim
        payload.extend_from_slice(format!(" Basic {wrapped} hex={hex} sub=REDACT ").as_bytes());
        payload.extend_from_slice(&[0x80, 0xC0]); // invalid UTF-8 tail preserved verbatim
        let run_stream = |chunk_sz: usize| {
            let mut st = RedactorStream::new(red.clone());
            let mut out = Vec::new();
            for ch in payload.chunks(chunk_sz) { st.push(ch, &mut |b| out.extend_from_slice(b)); }
            st.finish(&mut |b| out.extend_from_slice(b));
            out
        };
        let one_shot = run_stream(payload.len());
        assert_eq!(one_shot, run_stream(1), "1-byte chunk partition invariance");
        assert_eq!(one_shot, run_stream(3), "3-byte chunk partition invariance");
        assert_eq!(&one_shot[..3], &[0xFF, 0xFE, 0x00], "binary prefix preserved");
        assert_eq!(&one_shot[one_shot.len() - 2..], &[0x80, 0xC0], "binary suffix preserved");
        let txt = String::from_utf8_lossy(&one_shot);
        assert!(!txt.contains(&hex) && !txt.contains("[[REDACTED]"), "hex redacted & zero reentrant expansion: {txt}");
        assert_eq!(txt.matches("[REDACTED]").count(), 3);

        // Regression P0 #1: 12,289B secret delivered in 4096B chunks must match one-shot identically (no partial leak!)
        let long_pat = "Z".repeat(12_289);
        let long_red = Arc::new(Redactor::from_needles(std::slice::from_ref(&long_pat)));
        let mut st_long = RedactorStream::new(long_red);
        let mut out_long = Vec::new();
        for ch in long_pat.as_bytes().chunks(4096) { st_long.push(ch, &mut |b| out_long.extend_from_slice(b)); }
        st_long.finish(&mut |b| out_long.extend_from_slice(b));
        assert_eq!(out_long, b"[REDACTED]", "12,289B secret must be fully redacted across 4KiB chunks");

        // Regression P1 #1: Repeating 4-byte pattern stays strictly bounded in held memory & emits one [REDACTED]
        let rep_red = Arc::new(Redactor::from_needles(&["AAAA".into()]));
        let mut st_rep = RedactorStream::new(rep_red);
        let mut out_rep = Vec::new();
        let mut max_held = 0usize;
        for _ in 0..200 {
            st_rep.push(&[b'A'; 1024], &mut |b| out_rep.extend_from_slice(b));
            max_held = max_held.max(st_rep.held.len());
        }
        st_rep.finish(&mut |b| out_rep.extend_from_slice(b));
        assert_eq!(out_rep, b"[REDACTED]");
        assert!(max_held <= 512, "repeating match held buffer must stay O(holdback), got {max_held}");

        // Regression P2 #1: Exact Base64 padding preserves literal adjacent `=`
        let pad_red = Arc::new(Redactor::from_needles(&["abcdef".into()])); // 6 bytes -> 8 b64 chars, 0 padding!
        let b64_6 = base64::engine::general_purpose::STANDARD.encode("abcdef");
        assert_eq!(pad_red.redact_str(&format!("k={b64_6}=tail")), "k=[REDACTED]=tail");

        // Regression P0 #1: Long normalized-gap partition invariance (bounded holdback + identical output across chunk splits)
        let gap_payload = format!("pre {}{}{} post", &b64_6[..2], "\n".repeat(400), &b64_6[2..]);
        let run_gap = |cs: usize| {
            let mut st = RedactorStream::new(pad_red.clone());
            let mut out = Vec::new();
            let mut max_h = 0usize;
            for c in gap_payload.as_bytes().chunks(cs) { st.push(c, &mut |b| out.extend_from_slice(b)); max_h = max_h.max(st.held.len()); }
            st.finish(&mut |b| out.extend_from_slice(b));
            (out, max_h)
        };
        let (g_full, _) = run_gap(gap_payload.len());
        let (g_1, mh_1) = run_gap(1);
        let (g_7, _) = run_gap(7);
        assert_eq!(g_full, g_1);
        assert_eq!(g_full, g_7);
        assert!(mh_1 <= 400, "normalized gap must keep held buffer bounded, got {mh_1}");

        // Regression Opus 5.6 P1: stale leading alphabet byte before transparent gap must NEVER wipe AC state mid-secret (Base64 & Hex)!
        let hex_6: String = "abcdef".bytes().map(|b| format!("{b:02x}")).collect();
        for n in 200..400 {
            let sb = format!("x{}{b64_6}", "\n".repeat(n));
            assert!(!pad_red.redact_str(&sb).contains(&b64_6), "b64 leak at gap {n}");
            let sh = format!("a{}{hex_6}", "\n".repeat(n));
            assert!(!pad_red.redact_str(&sh).contains(&hex_6), "hex leak at gap {n}");
        }

        // Regression Astra Pass-3 P1-1: even hex_n parity must still hold unresolved trailing high nibble for alternate phase.
        let mut hm_even = BTreeMap::new();
        hm_even.insert("K".into(), "ABCD".into());
        let hex_red = Arc::new(Redactor::from_map(&hm_even));
        let mut st_even = RedactorStream::new(hex_red.clone());
        let mut out_even = Vec::new();
        st_even.push(b"04", &mut |b| out_even.extend_from_slice(b));
        st_even.push(b"1424344", &mut |b| out_even.extend_from_slice(b));
        st_even.finish(&mut |b| out_even.extend_from_slice(b));
        assert_eq!(String::from_utf8(out_even).unwrap(), hex_red.redact_str("041424344"));
        assert_eq!(hex_red.redact_str("041424344"), "0[REDACTED]");
    }

    #[test]
    fn file_vault_roundtrip() {
        std::env::set_var("YOHAKU_SECRET_BACKEND", "file");
        let dir = crate::test_util::TempDir::new("yh-sec");
        assert_eq!(set(&dir, "store-token", "topsecret123").unwrap(), "STORE_TOKEN");
        assert_eq!(list_names(&dir), vec!["STORE_TOKEN"]);
        assert_eq!(resolve_all(&dir).get("STORE_TOKEN").map(String::as_str), Some("topsecret123"));
        assert!(delete(&dir, "store-token").unwrap() && list_names(&dir).is_empty());
    }
}
