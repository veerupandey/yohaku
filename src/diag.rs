//! EC-SDM+: Exit-Conditioned Streaming Diagnostic Matching with 1 KiB Diagnostic Blocks.
//! Exact Gross-Substitutes simultaneous representation via super-increasing 9-bit lexicographic
//! perturbation w~(r,j) = 512*w(r,j) + 2^r inside a 1 KiB L1-resident [u32; 256] DP,
//! unpacked Max-Plus stdout/stderr subset convolution, explicit first-failure anchor,
//! and causal frozen structural novelty (4 KiB L1 sketch).

use crate::{epuc::strip_volatile, memory::fnv1a_64, secrets, session::floor_char_boundary};
use std::{collections::VecDeque, fs, path::{Path, PathBuf}, sync::Arc};

const K: usize = 8;
const N_MASKS: usize = 1 << K;
const ROW_BITS: u32 = (1 << (K + 1)) - 1;
const MAX_BLOCK_BYTES: usize = 1024;
const MAX_LINE_BYTES: usize = 512;
const NOVELTY_W: usize = 1024;

#[derive(Clone, Default)]
pub struct DiagBlock { pub offset: u64, pub sig: u64, pub norm: String, pub text: String }

struct OpenBlock { offset: u64, text: String, weights: [u16; K], quiet_gap: u8, has_failure: bool }

pub struct DiagBasis {
    dp: [u32; N_MASKS], rows: [DiagBlock; K + 1], first_failure: Option<DiagBlock>,
    sketch: [[u16; NOVELTY_W]; 2], total_lines: u32, byte_pos: u64, line_start: u64,
    cur_line: Vec<u8>, prev_line: String, open_block: Option<OpenBlock>,
}

impl Default for DiagBasis {
    fn default() -> Self {
        Self {
            dp: [0; N_MASKS], rows: std::array::from_fn(|_| DiagBlock::default()), first_failure: None,
            sketch: [[0; NOVELTY_W]; 2], total_lines: 0, byte_pos: 0, line_start: 0,
            cur_line: Vec::new(), prev_line: String::new(), open_block: None,
        }
    }
}

impl DiagBasis {
    pub fn push_bytes(&mut self, bytes: &[u8]) {
        for &b in bytes {
            if b == b'\n' {
                let line = std::mem::take(&mut self.cur_line);
                self.process_line(&line, self.line_start);
                self.byte_pos += 1; self.line_start = self.byte_pos;
            } else {
                if self.cur_line.len() < MAX_LINE_BYTES { self.cur_line.push(b); }
                self.byte_pos += 1;
            }
        }
    }

    pub fn finish(&mut self) {
        if !self.cur_line.is_empty() {
            let line = std::mem::take(&mut self.cur_line);
            self.process_line(&line, self.line_start);
        }
        self.flush_open_block();
    }

    fn frozen_novelty(&mut self, norm: &str) -> u16 {
        let h1 = fnv1a_64(norm.as_bytes());
        let h2 = h1.rotate_left(29).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let (i1, i2) = ((h1 as usize) & (NOVELTY_W - 1), (h2 as usize) & (NOVELTY_W - 1));
        let est = self.sketch[0][i1].min(self.sketch[1][i2]);
        self.total_lines = self.total_lines.saturating_add(1);
        let score = if self.total_lines <= 8 || norm.len() < 12 { 0 } else {
            let bits = (((self.total_lines as f64) + 1.0) / ((est as f64) + 1.0)).log2().clamp(0.0, 16.0);
            if est <= 2 && bits >= 4.0 { (bits * 2000.0).min(32_000.0) as u16 } else { 0 }
        };
        if self.sketch[0][i1] == est { self.sketch[0][i1] = est.saturating_add(1); }
        if self.sketch[1][i2] == est { self.sketch[1][i2] = est.saturating_add(1); }
        score
    }

    fn score_line(&mut self, line: &str) -> ([u16; K], bool) {
        let (mut w, trim) = ([0u16; K], line.trim());
        if trim.len() < 3 { return (w, false); }
        let lo = trim.to_ascii_lowercase();
        let has = |keys: &[&str]| keys.iter().any(|k| lo.contains(k));
        let (has_zero_fail, has_real_fail) = count_word_status(&lo, "failed");
        let (_, has_real_err_word) = count_word_status(&lo, "errors");
        let has_explicit_err = has(&["error[", "error:", "fatal:", "panic", "exception", "segfault", "segmentation fault", "sigabrt", "sigsegv"]) || has_real_err_word;
        if has_explicit_err {
            w[0] = if has(&["error[", "panic", "fatal:", "segfault", "sigsegv"]) { 50_000 } else { 36_000 };
        } else if has_real_fail || has(&["err:", "errno"]) { w[0] = 22_000; }
        if has_source_loc(trim) { w[1] = if trim.contains("--> ") || trim.contains("File \"") { 44_000 } else { 28_000 }; }
        if has(&["panicked at", "traceback (most recent", "stack backtrace", "caused by:", "uncaught ", "at line "]) { w[2] = 48_000; }
        if has(&["assertion", "assertionerror", "assert_eq!", "test result: failed", "... failed", "fail\t", "fail:"]) || (lo.contains("expected") && lo.contains("got")) { w[3] = 46_000; }
        if has(&["out of memory", "oom", "killed", "permission denied", "eacces", "econnrefused", "timed out", "no space left", "broken pipe", "http 5", "status=5", "status 5", "exit code"]) { w[4] = 42_000; }
        if has(&["warning:", "warning[", "warn:", "[warn]", "deprecated"]) { w[5] = 24_000; }
        let mut norm = String::new();
        strip_volatile(trim, 256, &mut norm);
        w[6] = self.frozen_novelty(&norm);
        let clean_zero_fail = has_zero_fail && !has_real_fail && !has_explicit_err;
        if clean_zero_fail || (!has_real_fail && !has_explicit_err && (has(&["test result: ok", "finished ", "successfully", "published", "passed", "all tests pass", "built "]) || trim.starts_with('✓') || trim.starts_with('✔'))) { w[7] = 36_000; }
        (w, w[0] > 0 || w[2] > 0 || w[3] > 0 || w[4] > 0)
    }

    fn process_line(&mut self, raw: &[u8], offset: u64) {
        if raw.is_empty() { return; }
        let sample = &raw[..raw.len().min(64)];
        if raw.contains(&0) || sample.iter().filter(|&&b| b < 0x09 || (b > 0x0D && b < 0x20)).count() * 4 > sample.len() { return; }
        let text = String::from_utf8_lossy(raw);
        let trimmed = text.trim_end_matches('\r');
        let line = &trimmed[..floor_char_boundary(trimmed, MAX_LINE_BYTES)];
        let (w, is_fail) = self.score_line(line);
        let hits = w[0] > 0 || w[1] > 0 || w[2] > 0 || w[3] > 0 || w[4] > 0 || w[5] > 0 || w[7] > 0 || w[6] >= 12_000;
        if hits {
            if let Some(blk) = self.open_block.as_mut() {
                if blk.text.len() + 1 + line.len() <= MAX_BLOCK_BYTES {
                    blk.text.push('\n'); blk.text.push_str(line);
                    for (dst, &src) in blk.weights.iter_mut().zip(&w) { *dst = (*dst).max(src); }
                    blk.has_failure |= is_fail; blk.quiet_gap = 0;
                } else { self.flush_open_block(); self.start_block(offset, line, w, is_fail); }
            } else { self.start_block(offset, line, w, is_fail); }
        } else if let Some(blk) = self.open_block.as_mut() {
            if blk.quiet_gap < 2 && blk.text.len() + 1 + line.len() <= MAX_BLOCK_BYTES && !line.trim().is_empty() {
                blk.text.push('\n'); blk.text.push_str(line); blk.quiet_gap += 1;
            } else { self.flush_open_block(); }
        }
        if !line.trim().is_empty() { self.prev_line.clear(); self.prev_line.push_str(&line[..floor_char_boundary(line, 200)]); }
    }

    fn start_block(&mut self, offset: u64, line: &str, weights: [u16; K], has_failure: bool) {
        let mut text = String::with_capacity((line.len() + self.prev_line.len() + 1).min(MAX_BLOCK_BYTES));
        if !self.prev_line.is_empty() && self.prev_line.len() + 1 + line.len() <= MAX_BLOCK_BYTES { text.push_str(&self.prev_line); text.push('\n'); }
        text.push_str(&line[..floor_char_boundary(line, MAX_BLOCK_BYTES.saturating_sub(text.len()))]);
        self.open_block = Some(OpenBlock { offset, text, weights, quiet_gap: 0, has_failure });
    }

    fn flush_open_block(&mut self) {
        let Some(blk) = self.open_block.take() else { return };
        let mut norm = String::new();
        strip_volatile(&blk.text, MAX_BLOCK_BYTES, &mut norm);
        let item = DiagBlock { offset: blk.offset, sig: fnv1a_64(norm.as_bytes()), norm, text: blk.text };
        if blk.has_failure && self.first_failure.is_none() { self.first_failure = Some(item.clone()); }
        let live = self.dp[N_MASKS - 1] & ROW_BITS;
        if (0..=K).any(|r| (live & (1u32 << r)) != 0 && self.rows[r].sig == item.sig && self.rows[r].norm == item.norm) { return; }
        self.submit_item(item, blk.weights);
    }

    /// Exact Gross-Substitutes streaming update with super-increasing 9-bit perturbation.
    pub fn submit_item(&mut self, item: DiagBlock, w: [u16; K]) {
        let active_slots = w.iter().enumerate().fold(0usize, |m, (j, &wj)| if wj > 0 { m | (1 << j) } else { m });
        if active_slots == 0 { return; }
        let full_score = self.dp[N_MASKS - 1] >> (K + 1);
        let (mut improves, mut chk) = (false, active_slots);
        while chk != 0 {
            let j = chk.trailing_zeros() as usize; let bit = 1usize << j;
            if u32::from(w[j]) > full_score.saturating_sub(self.dp[(N_MASKS - 1) ^ bit] >> (K + 1)) { improves = true; break; }
            chk ^= bit;
        }
        if !improves { return; }
        let free = (!self.dp[N_MASKS - 1]) & ROW_BITS;
        if free == 0 { return; }
        let fresh_idx = free.trailing_zeros() as usize; let fresh_bit = 1u32 << fresh_idx;
        self.rows[fresh_idx] = item;
        for s in (1usize..N_MASKS).rev() {
            let (mut bits, mut best) = (s & active_slots, self.dp[s]);
            while bits != 0 {
                let j = bits.trailing_zeros() as usize; let bit = 1usize << j;
                best = best.max((self.dp[s ^ bit] + (u32::from(w[j]) << (K + 1))) | fresh_bit);
                bits ^= bit;
            }
            self.dp[s] = best;
        }
    }

    fn selected_blocks(&self, subset_mask: usize, include_first_fail: bool) -> Vec<&DiagBlock> {
        let row_mask = self.dp[subset_mask] & ROW_BITS;
        let mut out: Vec<&DiagBlock> = include_first_fail.then_some(self.first_failure.as_ref()).flatten().into_iter().collect();
        for (r, blk) in self.rows.iter().enumerate() {
            if (row_mask & (1u32 << r)) != 0 && !blk.text.is_empty() && !out.iter().any(|x| x.offset == blk.offset || (x.sig == blk.sig && x.norm == blk.norm)) { out.push(blk); }
        }
        out.sort_by_key(|b| b.offset);
        out
    }
}

/// Inspects every occurrence of `word` in `lo`: returns `(saw_exact_zero_count, saw_nonzero_or_uncounted)`.
fn count_word_status(lo: &str, word: &str) -> (bool, bool) {
    let (mut has_zero, mut has_real, mut start) = (false, false, 0usize);
    while let Some(rel) = lo[start..].find(word) {
        let pos = start + rel;
        let end = pos + word.len();
        let left_ok = pos == 0 || !lo.as_bytes()[pos - 1].is_ascii_alphanumeric();
        let right_ok = end == lo.len() || !lo.as_bytes()[end].is_ascii_alphanumeric();
        if left_ok && right_ok {
            let pre = lo[..pos].trim_end();
            let pb = pre.as_bytes();
            let num_start = pb.iter().rposition(|b| !(b.is_ascii_digit() || matches!(b, b',' | b'_'))).map_or(0, |i| i + 1);
            let digits: Vec<u8> = pb[num_start..].iter().copied().filter(u8::is_ascii_digit).collect();
            if !digits.is_empty() && digits.iter().all(|&b| b == b'0') { has_zero = true; } else { has_real = true; }
        }
        start = end;
    }
    (has_zero, has_real)
}

/// SWAR-accelerated check for `path:line` or compiler location markers (`-->`, `File "`).
fn has_source_loc(s: &str) -> bool {
    if s.contains("--> ") || s.contains("File \"") { return true; }
    let (bytes, mut i) = (s.as_bytes(), 0usize);
    while i + 8 <= bytes.len() {
        let y = u64::from_ne_bytes(bytes[i..i + 8].try_into().unwrap()) ^ 0x3a3a_3a3a_3a3a_3a3a;
        if (y.wrapping_sub(0x0101_0101_0101_0101) & !y & 0x8080_8080_8080_8080) != 0 { break; }
        i += 8;
    }
    (i..bytes.len().saturating_sub(1)).any(|j| {
        bytes[j] == b':' && bytes[j + 1].is_ascii_digit() && j >= 3
            && bytes[j.saturating_sub(24)..j].iter().any(|&c| matches!(c, b'.' | b'/' | b'\\'))
    })
}

/// Exact unpacked Max-Plus stdout/stderr subset convolution conditioned on exit status.
pub fn merge_diagnostics(out: &DiagBasis, err: &DiagBasis, exit_code: i32, timed_out: bool, cancelled: bool, budget_bytes: usize) -> String {
    let failed = exit_code != 0 || timed_out || cancelled;
    let target_mask: usize = if failed { 0b0111_1111 } else { 0b1110_0010 };
    let (mut best_t, mut best_score, mut sub) = (0usize, 0u32, target_mask);
    loop {
        let sc = (out.dp[sub] >> (K + 1)) + (err.dp[target_mask ^ sub] >> (K + 1));
        if sc > best_score { best_score = sc; best_t = sub; }
        if sub == 0 { break; }
        sub = (sub - 1) & target_mask;
    }
    let (mut rendered, mut seen) = (String::new(), Vec::<(u64, &str)>::new());
    for (stream, blk) in err.selected_blocks(target_mask ^ best_t, failed).into_iter().map(|b| ("stderr", b))
        .chain(out.selected_blocks(best_t, failed).into_iter().map(|b| ("stdout", b)))
    {
        if seen.iter().any(|&(s, n)| s == blk.sig && n == blk.norm.as_str()) { continue; }
        let piece = format!("[diag {stream} @+{}B]\n{}\n", blk.offset, blk.text);
        if rendered.len() + piece.len() > budget_bytes { break; }
        seen.push((blk.sig, blk.norm.as_str()));
        rendered.push_str(&piece);
    }
    rendered
}

// ---- Rhys-Picard Exact s-t Min-Cut Speculative Read-Prefetch Engine ----

const MAX_PREFETCH_SPAN_BYTES: usize = 2_048;
const MAX_PREFETCH_ROUND_BYTES: usize = 4_096;
const MAX_PREFETCH_FILE_BYTES: u64 = 256 * 1024;
const PREFETCH_RANKS: usize = 4;
const PREFETCH_HISTORY_CAP: usize = 64;

#[derive(Clone)]
struct FlowEdge { to: usize, rev: usize, cap: i64 }

struct Dinic { adj: Vec<Vec<FlowEdge>>, lvl: Vec<i32>, it: Vec<usize> }

impl Dinic {
    fn new(n: usize) -> Self { Self { adj: vec![Vec::new(); n], lvl: vec![-1; n], it: vec![0; n] } }

    fn add_edge(&mut self, u: usize, v: usize, cap: i64) {
        if cap <= 0 { return; }
        let (ru, rv) = (self.adj[v].len(), self.adj[u].len());
        self.adj[u].push(FlowEdge { to: v, rev: ru, cap });
        self.adj[v].push(FlowEdge { to: u, rev: rv, cap: 0 });
    }

    fn bfs(&mut self, src: usize, snk: usize) -> bool {
        self.lvl.fill(-1);
        self.lvl[src] = 0;
        let mut q = VecDeque::from([src]);
        while let Some(u) = q.pop_front() {
            for e in &self.adj[u] {
                if e.cap > 0 && self.lvl[e.to] < 0 { self.lvl[e.to] = self.lvl[u] + 1; q.push_back(e.to); }
            }
        }
        self.lvl[snk] >= 0
    }

    fn dfs(&mut self, u: usize, snk: usize, f: i64) -> i64 {
        if u == snk || f == 0 { return f; }
        while self.it[u] < self.adj[u].len() {
            let i = self.it[u];
            let (to, rev, cap) = (self.adj[u][i].to, self.adj[u][i].rev, self.adj[u][i].cap);
            if cap > 0 && self.lvl[to] == self.lvl[u] + 1 {
                let pushed = self.dfs(to, snk, f.min(cap));
                if pushed > 0 {
                    self.adj[u][i].cap -= pushed;
                    self.adj[to][rev].cap += pushed;
                    return pushed;
                }
            }
            self.it[u] += 1;
        }
        0
    }

    fn min_cut_source_side(&mut self, src: usize, snk: usize) -> Vec<bool> {
        while self.bfs(src, snk) {
            self.it.fill(0);
            while self.dfs(src, snk, i64::MAX / 4) > 0 {}
        }
        let mut reach = vec![false; self.adj.len()];
        reach[src] = true;
        let mut q = VecDeque::from([src]);
        while let Some(u) = q.pop_front() {
            for e in &self.adj[u] {
                if e.cap > 0 && !reach[e.to] { reach[e.to] = true; q.push_back(e.to); }
            }
        }
        reach
    }
}

/// Exact Rhys-Picard s-t Min-Cut solver for supermodular speculative read-prefetch:
/// Maximizes V(X) = round_cost_f * sum_{j: N_j <= X} p_j - sum_{i in X} span_miss_costs[i]
/// across all 2^m subsets in polynomial time via Dinic max-flow on <= 34 nodes.
/// Spans with non-finite or negative costs are rejected (along with any pattern referencing them).
pub fn rhys_picard_min_cut(pattern_probs: &[(Vec<usize>, f64)], span_miss_costs: &[f64], round_cost_f: f64) -> Vec<usize> {
    let m = span_miss_costs.len();
    if m == 0 || !round_cost_f.is_finite() || round_cost_f <= 0.0 { return Vec::new(); }
    let valid_span: Vec<bool> = span_miss_costs.iter().map(|&c| c.is_finite() && c >= 0.0).collect();
    let valid_pats: Vec<(&[usize], i64)> = pattern_probs.iter().filter_map(|(pat, p)| {
        if pat.is_empty() || !p.is_finite() || *p <= 0.0 || pat.iter().any(|&i| i >= m || !valid_span[i]) { return None; }
        let w = (round_cost_f * p * 1_000.0).round();
        (w >= 1.0 && w < (i64::MAX / 16) as f64).then_some((pat.as_slice(), w as i64))
    }).collect();
    if valid_pats.is_empty() { return Vec::new(); }
    let (r, src) = (valid_pats.len(), 0usize);
    let (span_base, snk) = (1 + r, 1 + r + m);
    let inf = i64::MAX / 8;
    let mut dinic = Dinic::new(snk + 1);
    for (j, &(pat, w)) in valid_pats.iter().enumerate() {
        dinic.add_edge(src, 1 + j, w);
        for &i in pat { dinic.add_edge(1 + j, span_base + i, inf); }
    }
    for (i, &c) in span_miss_costs.iter().enumerate() {
        let cap = if valid_span[i] { (c * 1_000.0).round().min((i64::MAX / 16) as f64) as i64 } else { inf };
        if cap > 0 { dinic.add_edge(span_base + i, snk, cap); }
    }
    let reach = dinic.min_cut_source_side(src, snk);
    (0..m).filter(|&i| valid_span[i] && reach[span_base + i]).collect()
}

fn is_sensitive_or_generated_path(path_str: &str) -> bool {
    let norm = path_str.replace('\\', "/").to_ascii_lowercase();
    for seg in norm.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." || seg.starts_with('.')
            || matches!(seg, "target" | "node_modules" | "dist" | "build" | "__pycache__" | "venv" | "secrets" | "credentials") { return true; }
        if ["secret", "credential", "token", "password", "id_rsa", "id_ed25519", "id_ecdsa", "id_dsa", "kubeconfig", "service-account", "tfstate"]
            .iter().any(|k| seg.contains(k))
            || [".pem", ".key", ".p8", ".p12", ".pfx", ".ppk", ".keystore", ".jks", ".kdbx", ".env", ".env.local", ".tfvars", ".sqlite", ".sqlite3", ".db"]
                .iter().any(|ext| seg.ends_with(ext))
            || seg.starts_with("env.") || seg.contains(".env.")
        { return true; }
    }
    false
}

fn has_unsafe_control_chars(s: &str) -> bool {
    s.chars().any(|c| {
        let u = c as u32;
        (u < 0x20 && c != '\n' && c != '\t') || (0x7f..=0x9f).contains(&u) || matches!(c, '\u{2028}' | '\u{2029}')
    })
}

/// Extracts safe workspace-only `(rel_path, canon_path, line_no)` locators from raw failing tool output.
pub fn extract_workspace_locators(output: &str, workspace: &Path) -> Vec<(String, PathBuf, usize)> {
    let Ok(ws_canon) = fs::canonicalize(workspace) else { return Vec::new(); };
    let sample = &output[..floor_char_boundary(output, 16_384)];
    let mut cands: Vec<(&str, usize)> = Vec::new();
    for line in sample.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("--> ").or_else(|| t.split_once("--> ").map(|(_, r)| r)) {
            if let Some((p, ln)) = parse_path_line(rest) { cands.push((p, ln)); }
        }
        if let Some(rest) = t.strip_prefix("File \"").or_else(|| t.split_once("File \"").map(|(_, r)| r)) {
            if let Some((p, after)) = rest.split_once("\", line ") {
                let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
                if let Ok(ln) = digits.parse::<usize>() { if ln >= 1 { cands.push((p, ln)); } }
            }
        }
        for tok in t.split(|c: char| c.is_whitespace() || matches!(c, '\'' | '"' | '`' | ',' | ';' | '(' | ')' | '[' | ']')) {
            if let Some((p, ln)) = parse_path_line(tok) { cands.push((p, ln)); }
        }
    }
    let (mut out, mut seen) = (Vec::new(), Vec::<(String, usize)>::new());
    for (raw_p, ln) in cands {
        if raw_p.is_empty() || has_unsafe_control_chars(raw_p) || raw_p.contains('\n') { continue; }
        let cand_path = Path::new(raw_p);
        let raw_rel_check = if cand_path.is_absolute() {
            cand_path.strip_prefix(&ws_canon).or_else(|_| cand_path.strip_prefix(workspace))
                .ok().map(|p| p.to_string_lossy().replace('\\', "/"))
        } else {
            Some(raw_p.trim_start_matches("./").to_owned())
        };
        if raw_rel_check.as_deref().is_none_or(is_sensitive_or_generated_path) { continue; }
        let full = if cand_path.is_absolute() { cand_path.to_path_buf() } else { workspace.join(cand_path) };
        let Ok(canon) = fs::canonicalize(&full) else { continue; };
        if !canon.starts_with(&ws_canon) { continue; }
        let Ok(rel_os) = canon.strip_prefix(&ws_canon) else { continue; };
        let rel = rel_os.to_string_lossy().replace('\\', "/");
        if rel.is_empty() || has_unsafe_control_chars(&rel) || rel.contains('\n') || is_sensitive_or_generated_path(&rel) { continue; }
        let Ok(meta) = fs::symlink_metadata(&canon) else { continue; };
        if !meta.file_type().is_file() || meta.len() == 0 || meta.len() > MAX_PREFETCH_FILE_BYTES { continue; }
        let bucket = ln / 20;
        if seen.iter().any(|(r, b)| r == &rel && *b == bucket) { continue; }
        seen.push((rel.clone(), bucket));
        out.push((rel, canon, ln));
        if out.len() >= PREFETCH_RANKS { break; }
    }
    out
}

fn parse_path_line(tok: &str) -> Option<(&str, usize)> {
    let clean = tok.trim_end_matches(&[':', '.', ','][..]);
    let mut parts = clean.split(':');
    let path = parts.next()?;
    if path.len() < 3 || (!path.contains('.') && !path.contains('/')) { return None; }
    let ln: usize = parts.next()?.parse().ok()?;
    (ln >= 1).then_some((path, ln))
}

fn read_regular_file_bounded(canon: &Path) -> Option<Vec<u8>> {
    use std::io::Read;
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        let f = fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(canon).ok()?;
        let m = f.metadata().ok()?;
        if !m.file_type().is_file() || m.len() == 0 || m.len() > MAX_PREFETCH_FILE_BYTES || m.nlink() != 1 { return None; }
        f
    };
    #[cfg(not(unix))]
    let file = {
        let f = fs::File::open(canon).ok()?;
        let m = f.metadata().ok()?;
        if !m.file_type().is_file() || m.len() == 0 || m.len() > MAX_PREFETCH_FILE_BYTES { return None; }
        f
    };
    let mut buf = Vec::new();
    file.take(MAX_PREFETCH_FILE_BYTES + 1).read_to_end(&mut buf).ok()?;
    if buf.is_empty() || buf.len() as u64 > MAX_PREFETCH_FILE_BYTES || buf.contains(&0) { return None; }
    Some(buf)
}

fn read_scrubbed_span(rel: &str, canon: &Path, line: usize, redactor: &Arc<secrets::Redactor>) -> Option<String> {
    if line == 0 || has_unsafe_control_chars(rel) || rel.contains('\n') { return None; }
    let bytes = read_regular_file_bounded(canon)?;
    let raw_orig = String::from_utf8_lossy(&bytes);
    let raw_lines_n = raw_orig.replace("\r\n", "\n").lines().count();
    if raw_lines_n == 0 || line > raw_lines_n { return None; }
    // Redact original CRLF/LF bytes BEFORE normalizing, then normalize & re-redact so both CRLF and LF multiline secrets match.
    let pass1 = redactor.redact_str(&raw_orig).replace("\r\n", "\n");
    let scrubbed_full = redactor.redact_str(&pass1);
    let lines: Vec<&str> = scrubbed_full.lines().collect();
    if lines.len() != raw_lines_n || line > lines.len() { return None; }
    let safe_rel = redactor.redact_str(rel);
    let target = line - 1;
    let min_idx = target.saturating_sub(10);
    let max_idx = target.saturating_add(10).min(lines.len() - 1);
    let header_reserve = format!("[prefetch {safe_rel}:L{}-L{} (unrequested read-only context)]\n", lines.len(), lines.len()).len();
    let body_budget = MAX_PREFETCH_SPAN_BYTES.saturating_sub(header_reserve);
    let fmt_row = |idx: usize| -> Option<String> {
        let l = lines[idx];
        if has_unsafe_control_chars(l) { return None; }
        Some(format!("  {:>4}| {l}\n", idx + 1))
    };
    // Expand outward from the target line so the failing line is always included and header matches emitted bounds.
    let first_row = fmt_row(target)?;
    if first_row.len() > body_budget { return None; }
    let (mut lo, mut hi, mut used) = (target, target, first_row.len());
    let mut rows: VecDeque<String> = VecDeque::from([first_row]);
    loop {
        let mut grew = false;
        if lo > min_idx {
            if let Some(r) = fmt_row(lo - 1) {
                if used + r.len() <= body_budget { used += r.len(); lo -= 1; rows.push_front(r); grew = true; }
            }
        }
        if hi < max_idx {
            if let Some(r) = fmt_row(hi + 1) {
                if used + r.len() <= body_budget { used += r.len(); hi += 1; rows.push_back(r); grew = true; }
            }
        }
        if !grew { break; }
    }
    let body: String = rows.into_iter().collect();
    let out = format!("[prefetch {safe_rel}:L{}-L{} (unrequested read-only context)]\n{body}", lo + 1, hi + 1);
    (out.len() <= MAX_PREFETCH_SPAN_BYTES).then_some(out)
}

fn is_pure_read_cmd(cmd: &str) -> bool {
    let t = cmd.trim();
    if t.is_empty() { return false; }
    let cleaned = t.replace("2>/dev/null", "").replace("2> /dev/null", "");
    if cleaned.contains('>') { return false; }
    cleaned.split("&&").flat_map(|s| s.split(';')).flat_map(|s| s.split('|')).all(|seg| {
        let toks: Vec<&str> = seg.split_whitespace().collect();
        if toks.is_empty() { return true; }
        let mut verb_idx = None;
        for (i, w) in toks.iter().enumerate() {
            if w.contains('=') && !w.starts_with('-') { continue; }
            verb_idx = Some((i, w.rsplit('/').next().unwrap_or(w)));
            break;
        }
        let Some((vi, verb)) = verb_idx else { return false };
        if verb == "sed" && toks[vi + 1..].iter().any(|a| *a == "-i" || a.starts_with("-i") || a.starts_with("--in-place")) { return false; }
        matches!(verb, "cat" | "sed" | "head" | "tail" | "nl" | "awk" | "rg" | "grep" | "bat" | "less" | "wc" | "cut" | "sort" | "uniq")
    })
}

pub struct PrefetchEngine {
    workspace: PathBuf,
    alpha_read: f64, omega_write: f64, beta_out: f64,
    pending_cands: Option<(Vec<String>, bool)>,
    history_masks: VecDeque<u8>,
}

impl PrefetchEngine {
    pub fn new(workspace: PathBuf, alpha_read: f64, omega_write: f64, beta_out: f64, persisted_masks: &[u8]) -> Self {
        let mut history_masks = VecDeque::with_capacity(PREFETCH_HISTORY_CAP);
        if persisted_masks.is_empty() {
            // Conservative empirical prior: 2 pseudo-hits on rank-0, 4 pseudo-misses (P({0}) = 1/3).
            history_masks.extend([0b0001u8, 0b0001, 0, 0, 0, 0]);
        } else {
            let start = persisted_masks.len().saturating_sub(PREFETCH_HISTORY_CAP);
            history_masks.extend(persisted_masks[start..].iter().copied().filter(|&m| m < (1u8 << PREFETCH_RANKS)));
            if history_masks.is_empty() { history_masks.extend([0b0001u8, 0b0001, 0, 0, 0, 0]); }
        }
        Self { workspace, alpha_read, omega_write, beta_out, pending_cands: None, history_masks }
    }

    pub fn history_masks(&self) -> Vec<u8> { self.history_masks.iter().copied().collect() }

    pub fn set_rates(&mut self, alpha_read: f64, omega_write: f64, beta_out: f64) {
        self.alpha_read = alpha_read; self.omega_write = omega_write; self.beta_out = beta_out;
    }

    pub fn observe_next_round(&mut self, cmds: &[&str]) {
        let Some((cands, uncensored)) = self.pending_cands.take() else { return; };
        // Strictly record ONLY uncensored rounds (10% randomized holdout OR rounds where min-cut emitted nothing)
        // so both hits AND misses enter at identical sampling weight (zero censoring bias).
        if !uncensored { return; }
        let read_cmds: Vec<&str> = cmds.iter().copied().filter(|c| is_pure_read_cmd(c)).collect();
        let mut mask = 0u8;
        for (i, rel) in cands.iter().take(PREFETCH_RANKS).enumerate() {
            if read_cmds.iter().any(|c| c.contains(rel.as_str())) { mask |= 1u8 << i; }
        }
        self.history_masks.push_back(mask);
        while self.history_masks.len() > PREFETCH_HISTORY_CAP { self.history_masks.pop_front(); }
    }

    /// Evaluates Rhys-Picard s-t min-cut (plus exact byte-bounded fallback) on raw failing tool outputs
    /// and returns per-call read-only prefetch blocks.
    pub fn prefetch_for_round(
        &mut self, turn_id: &str, round_no: usize, failed_outputs: &[(usize, &str)], cur_tokens: u64, horizon: f64, redactor: &Arc<secrets::Redactor>,
    ) -> Vec<(usize, String)> {
        if failed_outputs.is_empty() { return Vec::new(); }
        let mut all_locs: Vec<(usize, String, PathBuf, usize)> = Vec::new();
        for &(call_idx, out) in failed_outputs {
            for (rel, canon, ln) in extract_workspace_locators(out, &self.workspace) {
                if !all_locs.iter().any(|(_, r, _, l)| r == &rel && (*l / 20) == (ln / 20)) {
                    all_locs.push((call_idx, rel, canon, ln));
                }
                if all_locs.len() >= PREFETCH_RANKS { break; }
            }
            if all_locs.len() >= PREFETCH_RANKS { break; }
        }
        if all_locs.is_empty() { return Vec::new(); }

        let cand_rels: Vec<String> = all_locs.iter().map(|(_, r, _, _)| r.clone()).collect();
        let holdout = fnv1a_64(format!("{turn_id}:{round_no}").as_bytes()).is_multiple_of(10);
        if holdout {
            self.pending_cands = Some((cand_rels, true));
            return Vec::new();
        }

        // Preserve original rank index through rendering so unreadable spans never shift learned rank probabilities.
        let mut spans: Vec<(usize, usize, String, f64)> = Vec::new(); // (orig_rank, call_idx, block, cost)
        let (a, write_pen, h) = (self.alpha_read.max(0.01), (self.omega_write.max(0.0) - self.alpha_read.max(0.0)).max(0.0), horizon.clamp(1.0, 30.0));
        let unit_cost = a * h + write_pen;
        for (rank, (call_idx, rel, canon, ln)) in all_locs.iter().enumerate() {
            if let Some(block) = read_scrubbed_span(rel, canon, *ln, redactor) {
                let tok = crate::memory::estimate_str_tokens(&block).max(1) as f64;
                spans.push((rank, *call_idx, block, unit_cost * tok));
            }
        }
        if spans.is_empty() {
            self.pending_cands = Some((cand_rels, true));
            return Vec::new();
        }

        let total_obs = self.history_masks.len().max(1) as f64;
        let mut counts = [0u32; 1 << PREFETCH_RANKS];
        for &m in &self.history_masks { if m > 0 && (m as usize) < counts.len() { counts[m as usize] += 1; } }
        let mut patterns: Vec<(Vec<usize>, f64)> = Vec::new();
        for (m, &cnt) in counts.iter().enumerate().skip(1) {
            if cnt == 0 { continue; }
            let idxs: Vec<usize> = spans.iter().enumerate().filter_map(|(si, (orig_r, _, _, _))| ((m & (1usize << orig_r)) != 0).then_some(si)).collect();
            if idxs.len() == m.count_ones() as usize {
                patterns.push((idxs, f64::from(cnt) / total_obs));
            }
        }
        let costs: Vec<f64> = spans.iter().map(|(_, _, _, c)| *c).collect();
        let round_cost_f = (a * (cur_tokens.max(1024) as f64) + self.beta_out.max(1.0) * 250.0).max(800.0);
        let mut chosen = rhys_picard_min_cut(&patterns, &costs, round_cost_f);
        // If unconstrained min-cut exceeds round byte budget, maximize exact supermodular value over all feasible subsets (<= 16).
        let chosen_bytes: usize = chosen.iter().map(|&i| spans[i].2.len()).sum();
        if chosen_bytes > MAX_PREFETCH_ROUND_BYTES {
            let (mut best_val, mut best_mask) = (0.0_f64, 0usize);
            for mask in 1usize..(1usize << spans.len()) {
                let bytes: usize = (0..spans.len()).filter(|&i| (mask & (1usize << i)) != 0).map(|i| spans[i].2.len()).sum();
                if bytes > MAX_PREFETCH_ROUND_BYTES { continue; }
                let gain: f64 = patterns.iter().filter(|(pat, _)| pat.iter().all(|&i| (mask & (1usize << i)) != 0)).map(|(_, p)| round_cost_f * p).sum();
                let cost: f64 = (0..spans.len()).filter(|&i| (mask & (1usize << i)) != 0).map(|i| costs[i]).sum();
                if gain - cost > best_val { best_val = gain - cost; best_mask = mask; }
            }
            chosen = (0..spans.len()).filter(|&i| (best_mask & (1usize << i)) != 0).collect();
        }
        let mut per_call: Vec<(usize, String)> = Vec::new();
        for i in chosen {
            let (_, call_idx, ref block, _) = spans[i];
            if let Some((_, existing)) = per_call.iter_mut().find(|(idx, _)| *idx == call_idx) {
                existing.push_str(block);
            } else {
                per_call.push((call_idx, block.clone()));
            }
        }
        self.pending_cands = Some((cand_rels, per_call.is_empty()));
        per_call
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_matching_matches_exhaustive_oracle_and_unpacked_pipe_merge() {
        // Test zero-weight exclusion (Opus fix #1) + ties + physical row reuse against exact brute-force DP
        let mut basis = DiagBasis::default();
        let items: Vec<[u16; K]> = vec![
            [3, 0, 0, 0, 0, 0, 0, 0],
            [5, 0, 0, 0, 0, 0, 0, 0],
            [5, 8, 0, 0, 0, 0, 0, 0],
            [0, 8, 7, 0, 0, 0, 0, 0],
            [9, 1, 2, 6, 0, 0, 0, 0],
            [4, 9, 8, 6, 5, 0, 0, 0],
            [2, 2, 9, 9, 4, 7, 0, 0],
            [1, 1, 1, 1, 9, 9, 9, 9],
            [12, 0, 12, 0, 12, 0, 12, 0],
            [6, 11, 0, 11, 0, 11, 0, 11],
        ];
        let mut exact = [0u32; N_MASKS];
        for (idx, w) in items.iter().enumerate() {
            basis.submit_item(DiagBlock { offset: idx as u64, sig: idx as u64 + 1, norm: format!("n{idx}"), text: format!("t{idx}") }, *w);
            for s in (1..N_MASKS).rev() {
                let mut best = exact[s];
                for (j, &wj) in w.iter().enumerate() {
                    if wj > 0 && (s & (1 << j)) != 0 { best = best.max(exact[s ^ (1 << j)] + u32::from(wj)); }
                }
                exact[s] = best;
            }
            // Verify subset row containment & exact primary score across ALL 256 subsets!
            let full_rows = basis.dp[N_MASKS - 1] & ROW_BITS;
            for (s, &ex) in exact.iter().enumerate() {
                assert_eq!(basis.dp[s] >> (K + 1), ex, "primary score mismatch at step {idx}, mask {s}");
                assert_eq!((basis.dp[s] & ROW_BITS) & !full_rows, 0, "subset {s} referenced evicted row at step {idx}");
            }
        }
        // Verify 0-weight slots never leaked spurious rows on first 2 steps
        let mut zero_chk = DiagBasis::default();
        zero_chk.submit_item(DiagBlock { offset: 1, sig: 1, norm: "a".into(), text: "a".into() }, [3, 0, 0, 0, 0, 0, 0, 0]);
        zero_chk.submit_item(DiagBlock { offset: 2, sig: 2, norm: "b".into(), text: "b".into() }, [5, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!((zero_chk.dp[N_MASKS - 1] & ROW_BITS).count_ones(), 1, "displaced 0-weight row must not occupy slot");

        // Verify late diagnostic in a 12 MiB stream is retained past head+tail & 10 MiB cap!
        let mut out = DiagBasis::default();
        let err = DiagBasis::default();
        let filler = "   Compiling crate-progress v0.1.0\n".as_bytes();
        for _ in 0..320_000 { out.push_bytes(filler); } // ~11.2 MiB
        out.push_bytes(b"error[E0308]: mismatched types\n  --> src/parser.rs:184:12\n   | expected u64, found &str\n");
        for _ in 0..30_000 { out.push_bytes(filler); } // ~1 MiB trailing noise
        out.finish();
        let merged = merge_diagnostics(&out, &err, 1, false, false, 12_288);
        assert!(merged.contains("error[E0308]") && merged.contains("src/parser.rs:184:12"), "late 11.2 MiB diagnostic must be retained: {merged}");

        // Regression P2: "0 failed" must not consume first_failure; "10 failed", "100 failed", and "1 failed, 0 errors" MUST score as failures!
        let mut d2 = DiagBasis::default();
        let mut mixed = vec![0x00u8; 40];
        mixed.extend_from_slice(b"\ntest result: ok. 5 passed; 0 failed\nerror[E0425]: real failure\n");
        d2.push_bytes(&mixed);
        d2.finish();
        assert!(d2.first_failure.as_ref().is_some_and(|b| b.text.contains("E0425")), "first_failure must anchor real failure, not '0 failed'");
        let mut d3 = DiagBasis::default();
        for bad in ["10 failed", "100 failed", "1,000 failed", "1 failed, 0 errors", "✗ failed", "编译 errors"] {
            let (w, is_fail) = d3.score_line(bad);
            assert!(is_fail && w[0] > 0 && w[7] == 0, "'{bad}' must classify as failure, got w={w:?}");
        }
        let (w_ok, is_fail_ok) = d3.score_line("test result: ok. 12 passed; 0 failed");
        assert!(!is_fail_ok && w_ok[0] == 0 && w_ok[7] > 0);
    }

    #[test]
    fn rhys_picard_min_cut_matches_exhaustive_2n_oracle_and_enforces_workspace_safety() {
        // 1. Canonical joint-dependency case where greedy returns empty, while Rhys-Picard finds {0, 1}!
        let joint = rhys_picard_min_cut(&[(vec![0, 1], 1.0)], &[30.0, 30.0], 100.0);
        assert_eq!(joint, vec![0, 1]);
        assert!(rhys_picard_min_cut(&[(vec![0, 1], 1.0)], &[60.0, 60.0], 100.0).is_empty());

        // 2. Exhaustive 2^n oracle across 40 randomized supermodular instances (m <= 7):
        let mut rng = 0xDEAD_BEEF_4242_1337u64;
        let mut next = || { rng ^= rng << 13; rng ^= rng >> 7; rng ^= rng << 17; rng };
        for case in 0..40usize {
            let m = 2 + (case % 6);
            let r = 1 + (case % 8);
            let round_f = 200.0 + (next() % 2000) as f64;
            let costs: Vec<f64> = (0..m).map(|_| 10.0 + (next() % 400) as f64).collect();
            let mut pats = Vec::new();
            for _ in 0..r {
                let mask = 1usize + (next() as usize % ((1usize << m) - 1));
                let set: Vec<usize> = (0..m).filter(|&i| (mask & (1usize << i)) != 0).collect();
                let p = (1 + (next() % 25)) as f64 / 100.0;
                pats.push((set, p));
            }
            let eval = |sel: &[usize]| -> f64 {
                let gain: f64 = pats.iter().filter(|(pat, _)| pat.iter().all(|i| sel.contains(i))).map(|(_, p)| round_f * p).sum();
                let cost: f64 = sel.iter().map(|&i| costs[i]).sum();
                gain - cost
            };
            let mut best_bf = 0.0_f64;
            for mask in 0usize..(1usize << m) {
                let sel: Vec<usize> = (0..m).filter(|&i| (mask & (1usize << i)) != 0).collect();
                best_bf = best_bf.max(eval(&sel));
            }
            let got = rhys_picard_min_cut(&pats, &costs, round_f);
            assert!((eval(&got) - best_bf).abs() <= 1e-2, "case {case}: mincut={} bf={best_bf}", eval(&got));
        }

        // 3. Workspace safety: rejects traversal, symlink escape, .env/secret/pem/dirs, binary NUL, overflow line, and multi-line secrets!
        let base = crate::test_util::TempDir::new("yh-pf-safe");
        let ws = base.join("ws");
        let outside = base.join("outside.rs");
        fs::create_dir_all(ws.join("src")).unwrap();
        fs::create_dir_all(ws.join("secrets")).unwrap();
        fs::write(&outside, "secret outside\n").unwrap();
        fs::write(ws.join(".env"), "API_KEY=123\n").unwrap();
        fs::write(ws.join("secrets/prod.yaml"), "k: v\n").unwrap();
        fs::write(ws.join("src/id_ecdsa"), "priv\n").unwrap();
        fs::write(ws.join("src/prod.env.local"), "A=1\n").unwrap();
        fs::write(ws.join("src/my_secret.rs"), "token\n").unwrap();
        fs::write(ws.join("src/cert.pem"), "pem\n").unwrap();
        fs::write(ws.join("src/bin.dat"), b"\x00\x01binary\n").unwrap();
        fs::write(ws.join("src/lib.rs"), "fn ok() {\n    let tok = \"SUPER_SECRET_XYZ\";\n}\n").unwrap();
        fs::write(ws.join("src/long.rs"), (1..=25).map(|i| format!("let line_{i:02} = \"{}\";\n", "x".repeat(190))).collect::<String>()).unwrap();
        #[cfg(unix)]
        { let _ = std::os::unix::fs::symlink(&outside, ws.join("src/escape.rs")); }

        let err_out = "--> ../outside.rs:1:1\n--> .env:1:1\n--> secrets/prod.yaml:1:1\n--> src/id_ecdsa:1:1\n--> src/prod.env.local:1:1\n--> src/my_secret.rs:1:1\n--> src/cert.pem:1:1\n--> src/escape.rs:1:1\n--> src/bin.dat:1:1\n--> src/lib.rs:2:5\n";
        let locs = extract_workspace_locators(err_out, &ws);
        assert_eq!(locs.len(), 2); // src/bin.dat passes locator metadata, then rejected by NUL check in read_scrubbed_span
        assert_eq!(locs[0].0, "src/bin.dat");
        assert_eq!(locs[1].0, "src/lib.rs");
        let red = secrets::redactor_for_map(&std::collections::BTreeMap::from([("T".into(), "SUPER_SECRET_XYZ".into()), ("ML".into(), "LINE_A\nLINE_B".into())]));
        assert!(read_scrubbed_span(&locs[0].0, &locs[0].1, locs[0].2, &red).is_none());
        assert!(read_scrubbed_span(&locs[1].0, &locs[1].1, usize::MAX, &red).is_none(), "huge line number must not panic");
        let span = read_scrubbed_span(&locs[1].0, &locs[1].1, locs[1].2, &red).unwrap();
        assert!(span.contains("[prefetch src/lib.rs:") && span.contains("[REDACTED]") && !span.contains("SUPER_SECRET_XYZ"));
        // Outward window around line 11 of long file always includes line 11 and reports exact emitted bounds:
        let long_span = read_scrubbed_span("src/long.rs", &ws.join("src/long.rs"), 11, &red).unwrap();
        assert!(long_span.contains("  11| let line_11") && !long_span.contains("L1-L21") && long_span.len() <= MAX_PREFETCH_SPAN_BYTES);
        // Multi-line CRLF secret redaction catches cross-line secrets in BOTH CRLF and LF-normalized files, and headers redact secrets too!
        let red_crlf = secrets::redactor_for_map(&std::collections::BTreeMap::from([("ML".into(), "LINE_A\r\nLINE_B".into()), ("FN".into(), "SECRET_FILE_TAG".into())]));
        fs::write(ws.join("src/ml.rs"), "a\r\nLINE_A\r\nLINE_B\r\nc\r\n").unwrap();
        assert!(read_scrubbed_span("src/ml.rs", &ws.join("src/ml.rs"), 2, &red_crlf).is_none());
        fs::write(ws.join("src/ml_lf.rs"), "a\nLINE_A\nLINE_B\nc\n").unwrap();
        assert!(read_scrubbed_span("src/ml_lf.rs", &ws.join("src/ml_lf.rs"), 2, &red_crlf).is_none());
        let h_span = read_scrubbed_span("src/SECRET_FILE_TAG.rs", &ws.join("src/lib.rs"), 2, &red_crlf).unwrap();
        assert!(!h_span.contains("SECRET_FILE_TAG") && h_span.contains("[prefetch src/[REDACTED].rs:"));
        // Absolute path inside workspace works cleanly (Python tracebacks) while outside absolute path is blocked:
        let abs_lib = fs::canonicalize(ws.join("src/lib.rs")).unwrap();
        let abs_locs = extract_workspace_locators(&format!("File \"{}\", line 2, in ok\n", abs_lib.display()), &ws);
        assert_eq!(abs_locs.len(), 1);
        assert_eq!(abs_locs[0].0, "src/lib.rs");
        // NaN/negative costs rejected in rhys_picard_min_cut:
        assert!(rhys_picard_min_cut(&[(vec![0], 1.0)], &[f64::NAN], 500.0).is_empty());
        assert!(rhys_picard_min_cut(&[(vec![0], 1.0)], &[-10.0], 500.0).is_empty());
        // Rank preservation when rank 0 (bin.dat) is unreadable: rank 1 (lib.rs) must NOT inherit rank 0's prior (non-holdout turn)!
        let mut pf = PrefetchEngine::new(ws.clone(), 0.1, 1.0, 5.0, &[1, 1, 1, 1, 1, 1]);
        let non_holdout = (1..20).find(|&r| !fnv1a_64(format!("t-rank:{r}").as_bytes()).is_multiple_of(10)).unwrap();
        assert!(!pf.prefetch_for_round("t-rank", non_holdout, &[(0, "--> src/lib.rs:2:5\n")], 10_000, 7.0, &red).is_empty());
        assert!(pf.prefetch_for_round("t-rank", non_holdout, &[(0, "--> src/bin.dat:1:1\n--> src/lib.rs:2:5\n")], 10_000, 7.0, &red).is_empty());
        // Uncensored holdout records misses cleanly:
        let holdout_r = (1..50).find(|&r| fnv1a_64(format!("t-ho:{r}").as_bytes()).is_multiple_of(10)).unwrap();
        let before_n = pf.history_masks().len();
        assert!(pf.prefetch_for_round("t-ho", holdout_r, &[(0, "--> src/lib.rs:2:5\n")], 10_000, 7.0, &red).is_empty());
        pf.observe_next_round(&[]);
        assert_eq!(pf.history_masks().len(), before_n + 1);
        assert_eq!(*pf.history_masks().last().unwrap(), 0);
        // Pure-read command filter rejects sed -i:
        assert!(!is_pure_read_cmd("sed -i 's/a/b/' src/lib.rs") && is_pure_read_cmd("cat src/lib.rs 2>/dev/null"));
    }
}
