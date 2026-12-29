//! EC-SDM+: Exit-Conditioned Streaming Diagnostic Matching with 2 KiB Diagnostic Blocks.
//! Exact Gross-Substitutes simultaneous representation via super-increasing 9-bit lexicographic
//! perturbation w~(r,j) = 512*w(r,j) + 2^r inside a 1 KiB L1-resident [u32; 256] DP,
//! middle-range-conditioned Max-Plus stdout/stderr subset convolution, explicit first-failure anchor,
//! and causal frozen structural novelty (4 KiB L1 sketch).

use crate::{bash::clean_terminal_preview, memory::fnv1a_64, session::floor_char_boundary};

const K: usize = 8;
const N_MASKS: usize = 1 << K;
const ROW_BITS: u32 = (1 << (K + 1)) - 1;
const MAX_BLOCK_BYTES: usize = 2048;
const MAX_LINE_BYTES: usize = 512;
const NOVELTY_W: usize = 1024;
const MAX_RESERVE: usize = 24;

/// Normalizes timestamps, UUIDs, hex pointers, and long numbers out of diagnostic text.
pub(crate) fn strip_volatile(input: &str, max_len: usize, out: &mut String) {
    let (bytes, n, start_len) = (input.as_bytes(), input.len(), out.len());
    let (mut i, mut last_ws) = (0usize, false);
    while i < n && out.len() - start_len < max_len {
        let b = bytes[i];
        if b.is_ascii_whitespace() { if !last_ws && out.len() > start_len { out.push(' '); } last_ws = true; i += 1; continue; }
        last_ws = false;
        if b == b'0' && i + 2 < n && matches!(bytes[i + 1], b'x' | b'X') && bytes[i + 2].is_ascii_hexdigit() {
            i += 2; while i < n && bytes[i].is_ascii_hexdigit() { i += 1; } out.push_str("#X"); continue;
        }
        if i + 36 <= n && [8, 13, 18, 23].iter().all(|&k| bytes[i + k] == b'-')
            && bytes[i..i + 36].iter().enumerate().all(|(k, &c)| matches!(k, 8 | 13 | 18 | 23) || c.is_ascii_hexdigit())
        { out.push_str("#U"); i += 36; continue; }
        if n - i >= 19 && bytes[i + 4] == b'-' && bytes[i + 7] == b'-' && matches!(bytes[i + 10], b'T' | b't' | b' ') && bytes[i + 13] == b':' && bytes[i + 16] == b':'
            && [0, 1, 2, 3, 5, 6, 8, 9, 11, 12, 14, 15, 17, 18].iter().all(|&k| bytes[i + k].is_ascii_digit())
        {
            i += 19;
            if i + 1 < n && bytes[i] == b'.' && bytes[i + 1].is_ascii_digit() { i += 1; while i < n && bytes[i].is_ascii_digit() { i += 1; } }
            if i < n && matches!(bytes[i], b'Z' | b'z') && !bytes.get(i + 1).is_some_and(u8::is_ascii_alphanumeric) { i += 1; }
            else if i + 3 <= n && matches!(bytes[i], b'+' | b'-') && bytes[i + 1].is_ascii_digit() && bytes[i + 2].is_ascii_digit() {
                i += 3;
                if i + 3 <= n && bytes[i] == b':' && bytes[i + 1].is_ascii_digit() && bytes[i + 2].is_ascii_digit() { i += 3; }
                else if i + 2 <= n && bytes[i].is_ascii_digit() && bytes[i + 1].is_ascii_digit() { i += 2; }
            }
            out.push_str("#T"); continue;
        }
        if b.is_ascii_hexdigit() {
            let (s, mut digits) = (i, true);
            while i < n && bytes[i].is_ascii_hexdigit() { if !bytes[i].is_ascii_digit() { digits = false; } i += 1; }
            let len = i - s;
            if len >= 12 { out.push_str("#X"); } else if digits && len >= 4 { out.push_str("#N"); }
            else { out.push_str(&input[s..s + len.min(max_len - (out.len() - start_len))]); }
            continue;
        }
        let ch = input[i..].chars().next().unwrap_or(' ');
        if (out.len() - start_len) + ch.len_utf8() > max_len { break; }
        out.push(ch); i += ch.len_utf8();
    }
}

#[derive(Clone, Default)]
pub struct DiagBlock { pub offset: u64, pub end_offset: u64, pub sig: u64, pub norm: String, pub text: String }

struct OpenBlock { offset: u64, end_offset: u64, text: String, weights: [u16; K], quiet_gap: u8, has_failure: bool }

pub struct DiagBasis {
    dp: [u32; N_MASKS], rows: [DiagBlock; K + 1], first_failure: Option<DiagBlock>,
    reserve: Vec<(DiagBlock, [u16; K], bool)>,
    sketch: [[u16; NOVELTY_W]; 2], total_lines: u32, byte_pos: u64, line_start: u64,
    cur_line: Vec<u8>, prev_line: String, prev_line_start: u64, open_block: Option<OpenBlock>,
}

impl Default for DiagBasis {
    fn default() -> Self {
        Self {
            dp: [0; N_MASKS], rows: std::array::from_fn(|_| DiagBlock::default()), first_failure: None,
            reserve: Vec::new(),
            sketch: [[0; NOVELTY_W]; 2], total_lines: 0, byte_pos: 0, line_start: 0,
            cur_line: Vec::with_capacity(MAX_LINE_BYTES), prev_line: String::new(), prev_line_start: 0, open_block: None,
        }
    }
}

impl DiagBasis {
    pub fn push_bytes(&mut self, bytes: &[u8]) {
        for &b in bytes {
            if b == b'\n' {
                let mut line = std::mem::take(&mut self.cur_line);
                let end = self.byte_pos + 1;
                self.process_line(&line, self.line_start, end);
                line.clear();
                self.cur_line = line;
                self.byte_pos = end; self.line_start = self.byte_pos;
            } else {
                if self.cur_line.len() < MAX_LINE_BYTES * 2 { self.cur_line.push(b); }
                self.byte_pos += 1;
            }
        }
    }

    pub fn finish(&mut self) {
        if !self.cur_line.is_empty() {
            let mut line = std::mem::take(&mut self.cur_line);
            self.process_line(&line, self.line_start, self.byte_pos);
            line.clear();
            self.cur_line = line;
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
        let has_explicit_err = has(&["error[", "error:", "fatal:", "panic", "exception", "segfault", "segmentation fault", "sigabrt", "sigsegv"]) || has_real_err_word || lo.starts_with("failed ");
        if has_explicit_err {
            w[0] = if has(&["error[", "panic", "fatal:", "segfault", "sigsegv"]) { 50_000 } else { 36_000 };
        } else if has_real_fail || has(&["err:", "errno"]) { w[0] = 22_000; }
        if has_source_loc(trim) { w[1] = if trim.contains("--> ") || trim.contains("File \"") { 44_000 } else { 28_000 }; }
        if has(&["panicked at", "traceback (most recent", "stack backtrace", "caused by:", "uncaught ", "at line "]) { w[2] = 48_000; }
        let is_pytest_e = trim.starts_with("E   ") || trim.starts_with("E\t");
        if is_pytest_e
            || has(&["assertion", "assertionerror", "assert_eq!", "test result: failed", "... failed", "fail\t", "fail:"])
            || (lo.contains("expected") && (lo.contains("got") || lo.contains("found")))
        { w[3] = 46_000; }
        if has(&["out of memory", "oom", "killed", "permission denied", "eacces", "econnrefused", "timed out", "no space left", "broken pipe", "http 5", "status=5", "status 5", "exit code"]) { w[4] = 42_000; }
        if has(&["warning:", "warning[", "warn:", "[warn]", "deprecated"]) { w[5] = 24_000; }
        let mut norm = String::new();
        strip_volatile(trim, 256, &mut norm);
        w[6] = self.frozen_novelty(&norm);
        let clean_zero_fail = has_zero_fail && !has_real_fail && !has_explicit_err;
        if clean_zero_fail || (!has_real_fail && !has_explicit_err && (has(&["test result: ok", "finished ", "successfully", "published", "passed", "all tests pass", "built "]) || trim.starts_with('✓') || trim.starts_with('✔'))) { w[7] = 36_000; }
        (w, w[0] > 0 || w[2] > 0 || w[3] > 0 || w[4] > 0)
    }

    fn process_line(&mut self, raw: &[u8], offset: u64, line_end: u64) {
        if raw.is_empty() {
            if let Some(blk) = self.open_block.as_mut() {
                if blk.quiet_gap < 5 && blk.text.len() < MAX_BLOCK_BYTES {
                    blk.text.push('\n'); blk.quiet_gap += 1; blk.end_offset = line_end;
                } else { self.flush_open_block(); }
            }
            return;
        }
        if raw.contains(&0) { return; }
        // Clean ANSI CSI/OSC & bare-CR before binary detection and diagnostic scoring so colored output matches cleanly.
        let text = String::from_utf8_lossy(raw);
        let cleaned = clean_terminal_preview(&text);
        let sample = &cleaned.as_bytes()[..cleaned.len().min(64)];
        if !sample.is_empty() && sample.iter().filter(|&&b| b < 0x09 || (b > 0x0D && b < 0x20)).count() * 4 > sample.len() { return; }
        let trimmed = cleaned.trim_end_matches('\r');
        let line = &trimmed[..floor_char_boundary(trimmed, MAX_LINE_BYTES)];
        let (w, is_fail) = self.score_line(line);
        let hits = w[0] > 0 || w[1] > 0 || w[2] > 0 || w[3] > 0 || w[4] > 0 || w[5] > 0 || w[7] > 0 || w[6] >= 12_000;
        if hits {
            if let Some(blk) = self.open_block.as_mut() {
                if blk.text.len() + 1 + line.len() <= MAX_BLOCK_BYTES {
                    blk.text.push('\n'); blk.text.push_str(line); blk.end_offset = line_end;
                    for (dst, &src) in blk.weights.iter_mut().zip(&w) { *dst = (*dst).max(src); }
                    blk.has_failure |= is_fail; blk.quiet_gap = 0;
                } else { self.flush_open_block(); self.start_block(offset, line_end, line, w, is_fail); }
            } else { self.start_block(offset, line_end, line, w, is_fail); }
        } else if let Some(blk) = self.open_block.as_mut() {
            if blk.quiet_gap < 5 && blk.text.len() + 1 + line.len() <= MAX_BLOCK_BYTES {
                blk.text.push('\n'); blk.text.push_str(line); blk.quiet_gap += 1; blk.end_offset = line_end;
            } else { self.flush_open_block(); }
        }
        if !line.trim().is_empty() {
            self.prev_line.clear();
            self.prev_line.push_str(&line[..floor_char_boundary(line, 200)]);
            self.prev_line_start = offset;
        }
    }

    fn start_block(&mut self, offset: u64, line_end: u64, line: &str, weights: [u16; K], has_failure: bool) {
        let mut text = String::with_capacity((line.len() + self.prev_line.len() + 1).min(MAX_BLOCK_BYTES));
        let start_off = if !self.prev_line.is_empty() && self.prev_line.len() + 1 + line.len() <= MAX_BLOCK_BYTES {
            text.push_str(&self.prev_line); text.push('\n');
            self.prev_line_start
        } else { offset };
        text.push_str(&line[..floor_char_boundary(line, MAX_BLOCK_BYTES.saturating_sub(text.len()))]);
        self.open_block = Some(OpenBlock { offset: start_off, end_offset: line_end, text, weights, quiet_gap: 0, has_failure });
    }

    fn flush_open_block(&mut self) {
        let Some(blk) = self.open_block.take() else { return };
        let mut norm = String::new();
        strip_volatile(&blk.text, MAX_BLOCK_BYTES, &mut norm);
        let item = DiagBlock { offset: blk.offset, end_offset: blk.end_offset, sig: fnv1a_64(norm.as_bytes()), norm, text: blk.text };
        if blk.has_failure && self.first_failure.is_none() { self.first_failure = Some(item.clone()); }
        // Retain bounded high-signal reserve so middle-range filtering never loses to an already-visible head/tail block.
        let peak = blk.weights.iter().copied().max().unwrap_or(0);
        if peak > 0 && !self.reserve.iter().any(|(b, _, _)| b.sig == item.sig && b.norm == item.norm) {
            if self.reserve.len() < MAX_RESERVE {
                self.reserve.push((item.clone(), blk.weights, blk.has_failure));
            } else if let Some((min_i, min_p)) = self.reserve.iter().enumerate().map(|(i, (_, w, _))| (i, w.iter().copied().max().unwrap_or(0))).min_by_key(|&(_, p)| p) {
                if peak > min_p { self.reserve[min_i] = (item.clone(), blk.weights, blk.has_failure); }
            }
        }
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

    /// Re-runs exact Gross-Substitutes matching strictly over blocks overlapping the omitted middle `[lo, hi)`.
    fn filtered_basis(&self, mid: (u64, u64)) -> DiagBasis {
        let mut sub = DiagBasis::default();
        if mid.0 >= mid.1 { return sub; }
        for (blk, w, is_fail) in &self.reserve {
            if blk.end_offset <= mid.0 || blk.offset >= mid.1 { continue; }
            if *is_fail && sub.first_failure.is_none() { sub.first_failure = Some(blk.clone()); }
            sub.submit_item(blk.clone(), *w);
        }
        sub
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
        let (pos, end) = (start + rel, start + rel + word.len());
        let left_ok = pos == 0 || !lo.as_bytes()[pos - 1].is_ascii_alphanumeric();
        let right_ok = end == lo.len() || !lo.as_bytes()[end].is_ascii_alphanumeric();
        if left_ok && right_ok {
            let pb = lo[..pos].trim_end().as_bytes();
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
    merge_inner(out, err, exit_code, timed_out, cancelled, budget_bytes)
}

/// Middle-range-conditioned exact Max-Plus convolution: selects directly from blocks overlapping
/// omitted byte intervals `[lo, hi)` so visible head/tail blocks never evict hidden middle errors.
#[allow(clippy::too_many_arguments)]
pub fn merge_diagnostics_for_ranges(
    out: &DiagBasis, err: &DiagBasis, exit_code: i32, timed_out: bool, cancelled: bool, budget_bytes: usize,
    out_mid: (u64, u64), err_mid: (u64, u64),
) -> String {
    let out_f = out.filtered_basis(out_mid);
    let err_f = err.filtered_basis(err_mid);
    merge_inner(&out_f, &err_f, exit_code, timed_out, cancelled, budget_bytes)
}

fn merge_inner(out: &DiagBasis, err: &DiagBasis, exit_code: i32, timed_out: bool, cancelled: bool, budget_bytes: usize) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_matching_matches_exhaustive_oracle_and_unpacked_pipe_merge() {
        let mut basis = DiagBasis::default();
        let items: Vec<[u16; K]> = vec![
            [3, 0, 0, 0, 0, 0, 0, 0], [5, 0, 0, 0, 0, 0, 0, 0], [5, 8, 0, 0, 0, 0, 0, 0],
            [0, 8, 7, 0, 0, 0, 0, 0], [9, 1, 2, 6, 0, 0, 0, 0], [4, 9, 8, 6, 5, 0, 0, 0],
            [2, 2, 9, 9, 4, 7, 0, 0], [1, 1, 1, 1, 9, 9, 9, 9], [12, 0, 12, 0, 12, 0, 12, 0],
            [6, 11, 0, 11, 0, 11, 0, 11],
        ];
        let mut exact = [0u32; N_MASKS];
        for (idx, w) in items.iter().enumerate() {
            basis.submit_item(DiagBlock { offset: idx as u64, end_offset: idx as u64 + 1, sig: idx as u64 + 1, norm: format!("n{idx}"), text: format!("t{idx}") }, *w);
            for s in (1..N_MASKS).rev() {
                let mut best = exact[s];
                for (j, &wj) in w.iter().enumerate() {
                    if wj > 0 && (s & (1 << j)) != 0 { best = best.max(exact[s ^ (1 << j)] + u32::from(wj)); }
                }
                exact[s] = best;
            }
            let full_rows = basis.dp[N_MASKS - 1] & ROW_BITS;
            for (s, &ex) in exact.iter().enumerate() {
                assert_eq!(basis.dp[s] >> (K + 1), ex, "primary score mismatch at step {idx}, mask {s}");
                assert_eq!((basis.dp[s] & ROW_BITS) & !full_rows, 0, "subset {s} referenced evicted row at step {idx}");
            }
        }
        let mut zero_chk = DiagBasis::default();
        zero_chk.submit_item(DiagBlock { offset: 1, end_offset: 2, sig: 1, norm: "a".into(), text: "a".into() }, [3, 0, 0, 0, 0, 0, 0, 0]);
        zero_chk.submit_item(DiagBlock { offset: 2, end_offset: 3, sig: 2, norm: "b".into(), text: "b".into() }, [5, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!((zero_chk.dp[N_MASKS - 1] & ROW_BITS).count_ones(), 1);

        // Late diagnostic in a 12 MiB stream is retained past head+tail & 10 MiB cap!
        let mut out = DiagBasis::default();
        let err = DiagBasis::default();
        let filler = "   Compiling crate-progress v0.1.0\n".as_bytes();
        for _ in 0..320_000 { out.push_bytes(filler); }
        out.push_bytes(b"error[E0308]: mismatched types\n  --> src/parser.rs:184:12\n   | expected u64, found &str\n");
        for _ in 0..30_000 { out.push_bytes(filler); }
        out.finish();
        let merged = merge_diagnostics(&out, &err, 1, false, false, 12_288);
        assert!(merged.contains("error[E0308]") && merged.contains("src/parser.rs:184:12"));

        // ANSI-colored failures, pytest E-assert diffs, and middle-first selection (head error must NOT evict middle error):
        let mut d_mid = DiagBasis::default();
        d_mid.push_bytes(b"\x1b[31mfatal: early head error\x1b[0m\n");
        for _ in 0..100 { d_mid.push_bytes(b"ok progress line padding 0123456789\n"); }
        let mid_start = d_mid.byte_pos;
        d_mid.push_bytes(b"\x1b[31mFAILED tests/test_core.py::test_calc\x1b[0m\nE       assert 41 == 42\n");
        let mid_end = d_mid.byte_pos;
        for _ in 0..100 { d_mid.push_bytes(b"ok trailing line padding 0123456789\n"); }
        d_mid.finish();
        let only_mid = merge_diagnostics_for_ranges(&d_mid, &DiagBasis::default(), 1, false, false, 4096, (mid_start, mid_end), (0, 0));
        assert!(only_mid.contains("FAILED tests/test_core.py") && only_mid.contains("assert 41 == 42") && !only_mid.contains("early head error"), "middle-first selection must keep hidden error: {only_mid}");

        let mut d2 = DiagBasis::default();
        let mut mixed = vec![0x00u8; 40];
        mixed.extend_from_slice(b"\ntest result: ok. 5 passed; 0 failed\nerror[E0425]: real failure\n");
        d2.push_bytes(&mixed);
        d2.finish();
        assert!(d2.first_failure.as_ref().is_some_and(|b| b.text.contains("E0425")));
        let mut d3 = DiagBasis::default();
        for bad in ["10 failed", "100 failed", "1,000 failed", "1 failed, 0 errors", "✗ failed", "编译 errors", "E       assert x == y", "expected u32, found &str"] {
            let (w, is_fail) = d3.score_line(bad);
            assert!(is_fail && (w[0] > 0 || w[3] > 0) && w[7] == 0, "'{bad}' must classify as failure, got w={w:?}");
        }
        let (w_ok, is_fail_ok) = d3.score_line("test result: ok. 12 passed; 0 failed");
        assert!(!is_fail_ok && w_ok[0] == 0 && w_ok[7] > 0);
        let mut d4 = DiagBasis::default();
        d4.push_bytes(b"Traceback (most recent call last):\n\n  File \"app.py\", line 9, in run\nAssertionError: mismatch\n");
        d4.finish();
        let m_all = merge_diagnostics(&d4, &DiagBasis::default(), 1, false, false, 4096);
        assert!(m_all.contains("Traceback (most recent call last):\n\n  File \"app.py\"") && m_all.contains("AssertionError: mismatch"));
        let m_none = merge_diagnostics_for_ranges(&d4, &DiagBasis::default(), 1, false, false, 4096, (500, 1000), (0, 0));
        assert!(m_none.is_empty(), "range filter must exclude blocks outside omitted middle");
    }
}
