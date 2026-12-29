//! Epistemic Prefix-Ultrametric Control (EPUC) — pure-Rust, zero-new-crate control primitives:
//! Lambert W_{-1} jump-aware pre-cliff cushion + q-renewal TTL, O(n) ultrametric drawup,
//! O(T) u128-safe Monge CHT auditor, bounded SHA-256/HMAC provenance lattice, and depth-8 Binary CTW.

use crate::{memory::fnv1a_64, session::{now_ms, read_json, write_atomic, write_json_durable, Pricing, SessionPaths}};
use anyhow::{bail, ensure, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::{HashMap, HashSet, VecDeque}, fs, sync::{Mutex, OnceLock}};

const CTW_DEPTH: usize = 8;
const MAX_PROVENANCE_RECORDS: usize = 2048;
const MAX_OWNER_HASHES: usize = 256;

/// Lower branch W_{-1}(z) on [-1/e, 0) via Halley iteration (zero residual to machine precision; <1e-13 away from the -1/e square-root branch point).
pub fn lambert_wm1(z: f64) -> Option<f64> {
    let neg_inv_e = -(-1.0_f64).exp();
    if !z.is_finite() || z >= 0.0 || z < neg_inv_e { return None; }
    if z == neg_inv_e { return Some(-1.0); }
    let mut w = if z < -0.33 {
        let p = (2.0 * (std::f64::consts::E * z + 1.0).max(0.0)).sqrt();
        -1.0 - p - p * p / 3.0
    } else { let l1 = (-z).ln(); let l2 = (-l1).ln(); l1 - l2 + l2 / l1 };
    let (use_log, lz) = (z > -1e-200, (-z).ln());
    for _ in 0..16 {
        let (num, denom) = if use_log {
            let (g, gp) = (w + (-w).ln() - lz, 1.0 + 1.0 / w);
            (g, gp + 0.5 * g / (w * w * gp))
        } else {
            let ew = w.exp(); let f = w * ew - z;
            (f, ew * (w + 1.0) - (w + 2.0) * f / (2.0 * w + 2.0))
        };
        if denom == 0.0 || !denom.is_finite() { break; }
        let dw = num / denom; w -= dw;
        if dw.abs() <= 1e-15 * (1.0 + w.abs()) { break; }
    }
    Some(w)
}

// ---- Pure-Rust FIPS 180-4 SHA-256 & RFC 2104 HMAC-SHA256 ----

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut h: [u32; 8] = [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19];
    let mut padded = Vec::with_capacity((data.len() + 9).div_ceil(64) * 64);
    padded.extend_from_slice(data); padded.push(0x80);
    padded.resize((padded.len() + 8).div_ceil(64) * 64 - 8, 0);
    padded.extend_from_slice(&(data.len() as u64).wrapping_mul(8).to_be_bytes());
    let mut w = [0u32; 64];
    for chunk in padded.as_chunks::<64>().0 {
        for (i, &c) in chunk.as_chunks::<4>().0.iter().enumerate() { w[i] = u32::from_be_bytes(c); }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let t1 = hh.wrapping_add(e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25))
                .wrapping_add((e & f) ^ ((!e) & g)).wrapping_add(SHA256_K[i]).wrapping_add(w[i]);
            let t2 = (a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22)).wrapping_add((a & b) ^ (a & c) ^ (b & c));
            hh = g; g = f; f = e; e = d.wrapping_add(t1); d = c; c = b; b = a; a = t1.wrapping_add(t2);
        }
        for (s, v) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) { *s = s.wrapping_add(v); }
    }
    let mut out = [0u8; 32];
    for (i, v) in h.iter().enumerate() { out[i * 4..i * 4 + 4].copy_from_slice(&v.to_be_bytes()); }
    out
}

pub fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let mut kb = [0u8; 64];
    if key.len() > 64 { kb[..32].copy_from_slice(&sha256(key)); } else { kb[..key.len()].copy_from_slice(key); }
    let mut inner = Vec::with_capacity(64 + msg.len());
    inner.extend(kb.iter().map(|b| b ^ 0x36)); inner.extend_from_slice(msg);
    let mut outer = [0u8; 96];
    for (i, b) in kb.iter().enumerate() { outer[i] = b ^ 0x5c; }
    outer[64..].copy_from_slice(&sha256(&inner));
    sha256(&outer)
}

pub(crate) fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes { s.push(HEX[(b >> 4) as usize] as char); s.push(HEX[(b & 0xf) as usize] as char); }
    s
}

fn hex_decode_32(hex: &str) -> Option<[u8; 32]> {
    let b = hex.trim().as_bytes();
    if b.len() != 64 { return None; }
    let nib = |c: u8| match c { b'0'..=b'9' => Some(c - b'0'), b'a'..=b'f' => Some(c - b'a' + 10), b'A'..=b'F' => Some(c - b'A' + 10), _ => None };
    let mut out = [0u8; 32];
    for i in 0..32 { out[i] = (nib(b[i * 2])? << 4) | nib(b[i * 2 + 1])?; }
    Some(out)
}

// ---- Pre-Cliff Safety Cushion, Ultrametric Drawup & O(T) Monge CHT ----

pub fn pre_cliff_safety_cushion(alpha: f64, cliff: u64, mult: f64, w_keep: u64, l0: u64, jumps: &[u64], q_ttl: f64) -> u64 {
    if !alpha.is_finite() || !mult.is_finite() || mult <= 1.0 || cliff <= l0 || alpha <= 1.0 { return 0; }
    let d = (cliff - l0) as f64;
    let mu = if jumps.is_empty() { 3_000.0 } else { (jumps.iter().map(|&j| j as f64).sum::<f64>() / jumps.len() as f64).max(1.0) };
    if jumps.len() < 4 {
        let a = (cliff as f64) / (alpha * mu) + 1.0;
        let b = ((2.0 * (alpha - 1.0) * (w_keep.max(1) as f64) * mu).sqrt() / ((mult - 1.0) * alpha * mu)).clamp(1e-9, a * 0.99);
        let hi = (d * 0.85).max(0.0);
        return lambert_wm1(-b * (-a).exp()).map_or(mu.min(d * 0.5), |wm1| (mu * (-wm1 - a)).clamp(mu.min(hi), hi)).round() as u64;
    }
    let (eta, q, r_kv, c_cold) = (1.0 / mu, q_ttl.clamp(0.1, 1.0), (alpha - 1.0) * (w_keep as f64), (alpha - 1.0) * (l0 as f64));
    let (n_grid, step, lq, inv_n) = (64usize, d / 64.0, (1.0 - q) / mu, 1.0 / jumps.len() as f64);
    let r_warm = |x: f64| {
        let rem = (d - x).max(0.0);
        let (cnt, sum) = jumps.iter().fold((0.0_f64, 0.0_f64), |(c, s), &j| if (j as f64) > rem { (c + 1.0, s + j as f64) } else { (c, s) });
        (l0 as f64 + x + alpha * mu) + (mult - 1.0) * ((l0 as f64 + x) * cnt + alpha * sum) * inv_n
    };
    let (mut best_b, mut best_g, mut acc, mut prev_r, r0) = (d, f64::INFINITY, 0.0_f64, r_warm(0.0), r_warm(0.0));
    for i in 0..=n_grid {
        let b = (i as f64) * step;
        let cur_r = if i == 0 { r0 } else { r_warm(b) };
        if i > 0 { acc += 0.5 * (prev_r + cur_r) * q * eta * (-lq * (b - 0.5 * step)).exp() * step; }
        prev_r = cur_r;
        let (u_q, p_w) = if 1.0 - q < 1e-9 { (1.0 + eta * b, 1.0) } else { let e = (-lq * b).exp(); ((1.0 - q * e) / (1.0 - q), q * e) };
        let g = (1.0 - q) * c_cold + (r0 + acc + p_w * r_kv) / u_q.max(1e-9);
        if g < best_g { best_g = g; best_b = b; }
    }
    (d - best_b).clamp(0.0, d).round() as u64
}

pub fn ultrametric_drawup(ephemeral: &[u64], durable: &[u64], alpha: f64, rho: f64) -> (f64, usize) {
    let n = ephemeral.len().min(durable.len());
    if n == 0 || !rho.is_finite() || rho <= 0.0 || !alpha.is_finite() { return (0.0, 0); }
    let (am1, mut suf_e, mut suf_d, mut best_u, mut best_k) = ((alpha - 1.0).max(0.0), 0u128, 0u128, 0.0_f64, n);
    for k in (0..n).rev() {
        suf_e = suf_e.saturating_add(u128::from(ephemeral[k]));
        suf_d = suf_d.saturating_add(u128::from(durable[k]));
        let val = (suf_e as f64) / rho - am1 * (suf_d as f64);
        if val > best_u { best_u = val; best_k = k; }
    }
    (best_u, best_k)
}

pub fn offline_monge_cht(deltas: &[u64], residuals: &[u64], alpha: f64, lag_d: usize) -> f64 {
    let (t, d, am1) = (deltas.len().min(residuals.len()), lag_d.max(1), (alpha - 1.0).max(0.0));
    if t <= d || !alpha.is_finite() { return 0.0; }
    if d == 1 { return (0..t).map(|i| ((deltas[i] as f64) * ((t - 1 - i) as f64)).min(am1 * (residuals[i] as f64))).sum(); }
    let (mut pd, mut pj, mut pr) = (vec![0u128; t + 1], vec![0u128; t + 1], vec![0u128; t + 1]);
    for i in 0..t {
        let (di, ri) = (u128::from(deltas[i]), u128::from(residuals[i]));
        pd[i + 1] = pd[i].saturating_add(di);
        pj[i + 1] = pj[i].saturating_add(di.saturating_mul(i as u128));
        pr[i + 1] = pr[i].saturating_add(ri);
    }
    let u_max = t - d;
    let mut dp = vec![0.0_f64; u_max + 1];
    let mut hull: VecDeque<(usize, f64, f64)> = VecDeque::with_capacity(u_max + 1);
    hull.push_back((0, 0.0, 0.0));
    let eval = |p: usize, u: usize, dp_p: f64| -> f64 {
        let wait = ((u - 1) as u128).saturating_mul(pd[u] - pd[p]).saturating_sub(pj[u] - pj[p]) as f64;
        let res = (pr[u] - pr[p]).saturating_add(pd[u + d - 1] - pd[u]).saturating_add(pr[u + d - 1] - pr[u]) as f64;
        dp_p + wait + am1 * res
    };
    for u in 1..=u_max {
        while hull.len() >= 2 && eval(hull[1].0, u, dp[hull[1].0]) <= eval(hull[0].0, u, dp[hull[0].0]) { hull.pop_front(); }
        dp[u] = (dp[u - 1] + (deltas[u - 1] as f64) * ((t - u + 1 - d) as f64)).min(eval(hull[0].0, u, dp[hull[0].0]));
        let line = (u, -(pd[u] as f64), dp[u] + (pj[u] as f64) - am1 * (pr[u] as f64));
        while let Some(&last) = hull.back() {
            if (last.1 - line.1).abs() <= 1e-12 { if line.2 < last.2 { hull.pop_back(); } else { break; } } else { break; }
        }
        if hull.back().is_some_and(|&l| (l.1 - line.1).abs() <= 1e-12 && l.2 <= line.2) { continue; }
        while hull.len() >= 2 {
            let (l1, l2) = (hull[hull.len() - 2], hull[hull.len() - 1]);
            if (line.2 - l1.2) * (l1.1 - l2.1) <= (l2.2 - l1.2) * (l1.1 - line.1) { hull.pop_back(); } else { break; }
        }
        hull.push_back(line);
    }
    dp[u_max]
}

/// Cache-aware per-group compaction parameters (tokens, removable tokens, expected risk penalty).
#[derive(Clone, Copy, Debug)]
pub struct GroupCost { pub tokens: f64, pub removable: f64, pub risk: f64 }

/// Exact O(n)-time, O(1)-space Cache-Aware Optimal Suffix Sweep:
/// Compaction subset U with earliest cut k = min U rewrites surviving suffix tokens at penalty
/// (omega - alpha) and earns alpha*H per removed token over H >= 1 future calls:
///   G(U) = -(omega - alpha)*S_k + sum_{i in U} ((alpha*H + (omega - alpha))*r_i - risk_i)
/// Returns Some((best_cut_idx, best_gain)) iff best_gain strictly exceeds numerical break-even tolerance.
pub fn optimal_cache_sweep(groups: &[GroupCost], alpha_read: f64, omega_write: f64, horizon: f64) -> Option<(usize, f64)> {
    if groups.is_empty() || !alpha_read.is_finite() || !omega_write.is_finite() || !horizon.is_finite() || horizon < 1.0
        || groups.iter().any(|g| !g.tokens.is_finite() || !g.removable.is_finite() || !g.risk.is_finite()) {
        return None;
    }
    let a = alpha_read.max(0.0);
    let write_pen = (omega_write.max(0.0) - a).max(0.0);
    let rem_mult = a * horizon + write_pen;
    let (mut suf_tok, mut suf_pos, mut best_gain, mut best_k) = (0.0_f64, 0.0_f64, 0.0_f64, None);
    for (k, g) in groups.iter().enumerate().rev() {
        let tok = g.tokens.max(0.0);
        let rem = g.removable.clamp(0.0, tok);
        let v_k = rem_mult * rem - g.risk.max(0.0);
        suf_tok += tok;
        let gain = v_k + suf_pos - write_pen * suf_tok;
        let tol = 1e-9 * (1.0 + suf_tok * rem_mult + suf_pos.abs());
        if gain > best_gain.max(tol) { best_gain = gain; best_k = Some(k); }
        if v_k > 0.0 { suf_pos += v_k; }
    }
    best_k.map(|k| (k, best_gain))
}

/// Two-Write Square-Root Law: optimal generational compaction flush period
/// m* = sqrt(2 * (omega - alpha) * nursery_rounds / (alpha * dead_frac)).
/// Returns 1.0 when rewrite penalty is zero; returns +inf when read rent is zero with positive rewrite cost.
pub fn generational_flush_period(alpha_read: f64, omega_write: f64, nursery_rounds: f64, dead_frac: f64) -> f64 {
    if !alpha_read.is_finite() || !omega_write.is_finite() || !nursery_rounds.is_finite() || !dead_frac.is_finite() {
        return f64::INFINITY;
    }
    let a = alpha_read.max(0.0);
    let write_pen = (omega_write.max(0.0) - a).max(0.0);
    if write_pen <= 0.0 { return 1.0; }
    if a <= 0.0 || dead_frac <= 0.0 || nursery_rounds <= 0.0 { return f64::INFINITY; }
    ((2.0 * write_pen * nursery_rounds) / (a * dead_frac)).sqrt().max(1.0)
}

/// 2-Competitive Online TCP-Ack / Ski-Rental flush trigger: flush once cumulative dead-token
/// read rent `alpha_read * dead_tok_rounds` reaches the one-time rewrite cost.
pub fn should_generational_flush(dead_tok_rounds: f64, alpha_read: f64, rewrite_cost: f64) -> bool {
    dead_tok_rounds.is_finite() && alpha_read.is_finite() && rewrite_cost.is_finite()
        && dead_tok_rounds > 0.0 && alpha_read > 0.0 && rewrite_cost >= 0.0
        && alpha_read * dead_tok_rounds >= rewrite_cost
}

/// Empirical Beta-Bernoulli survival-analysis remaining-round horizon (Beta(3, 12) prior:
/// exact finite posterior-predictive expected remaining calls = 1 + 12 / (3 - 1) = 7.0).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct SurvivalHorizon { #[serde(default)] pub completions: u32, #[serde(default)] pub continuations: u32 }

impl SurvivalHorizon {
    pub fn observe_continue(&mut self) { self.continuations = self.continuations.saturating_add(1); }
    pub fn observe_complete(&mut self) { self.completions = self.completions.saturating_add(1); }

    fn posterior_ab(self) -> (f64, f64) { (3.0 + f64::from(self.completions), 12.0 + f64::from(self.continuations)) }

    /// Exact Beta-Bernoulli posterior-predictive truncated expected remaining calls:
    /// S_0 = 1, S_{k+1} = S_k * (b + k) / (a + b + k), E[min(N, H)] = sum_{k=0}^{H-1} S_k.
    pub fn expected_remaining(self, hard_cap: usize) -> f64 {
        let cap = hard_cap.max(1);
        let (a, b) = self.posterior_ab();
        let (mut s, mut sum) = (1.0_f64, 0.0_f64);
        for k in 0..cap {
            sum += s;
            s *= (b + k as f64) / (a + b + k as f64);
            if s < 1e-12 { break; }
        }
        sum.clamp(1.0, cap as f64)
    }

    /// Conservative (+1 sigma upper-hazard plug-in) remaining calls to prevent over-pruning or premature switches.
    pub fn conservative_remaining(self, hard_cap: usize) -> usize {
        let cap = hard_cap.max(1);
        let (a, b) = self.posterior_ab();
        let n = a + b;
        let mean = a / n;
        let std = ((a * b) / (n * n * (n + 1.0))).sqrt();
        let h_cons = (mean + std).clamp(1e-4, 0.95);
        (crate::control::truncated_geom_moments(h_cons, cap).0.round() as usize).clamp(1, cap)
    }
}

// ---- Bounded Out-of-Band Product Lattice Provenance (Authority x Taint) ----

#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Authority { Owner = 0, ToolReceipt = 1, AgentSynthesis = 2 }

#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Taint { Clean = 0, Tainted = 1 }

#[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LatticeLabel { pub auth: Authority, pub taint: Taint }
impl LatticeLabel {
    pub const OWNER_CLEAN: Self = Self { auth: Authority::Owner, taint: Taint::Clean };
    pub const TOP: Self = Self { auth: Authority::AgentSynthesis, taint: Taint::Tainted };
    pub fn join(self, other: Self) -> Self { Self { auth: self.auth.max(other.auth), taint: self.taint.max(other.taint) } }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProvenanceRecord { pub seq: u64, pub hash_hex: String, pub label: LatticeLabel, pub tag_hex: String }

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ProvenanceFile {
    version: u32, updated_at_ms: u64, owner_count: usize,
    #[serde(default)] base_seq: u64, #[serde(default)] base_tag_hex: String,
    #[serde(default)] owner_hashes: Vec<String>, records: Vec<ProvenanceRecord>, #[serde(default)] seal_hex: String,
}

#[derive(Clone, Debug)]
pub struct ProvenanceLedger {
    mac_key: [u8; 32], base_seq: u64, base_tag: [u8; 32], last_tag: [u8; 32], next_seq: u64,
    by_hash: HashMap<String, LatticeLabel>, owner_hashes: Vec<String>, records: Vec<ProvenanceRecord>,
    synced_len: usize, synced_taint: Taint, synced_last_hash: u64,
    pub tampered: bool, pub min_taint: Taint, buf: Vec<u8>,
}

fn read_session_mac_key(paths: &SessionPaths) -> Option<[u8; 32]> {
    let root_key = hex_decode_32(&fs::read_to_string(paths.root.join(".epuc-key")).ok()?)?;
    Some(hmac_sha256(&root_key, format!("yohaku-epuc-v1:{}", paths.session_id).as_bytes()))
}

fn load_or_create_session_mac_key(paths: &SessionPaths) -> [u8; 32] {
    static L: OnceLock<Mutex<()>> = OnceLock::new();
    let _g = L.get_or_init(|| Mutex::new(())).lock().unwrap_or_else(|e| e.into_inner());
    let key_path = paths.root.join(".epuc-key");
    let root_key = fs::read_to_string(&key_path).ok().and_then(|s| hex_decode_32(&s)).unwrap_or_else(|| {
        let mut seed = [0u8; 32];
        seed[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
        seed[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
        let k = sha256(&seed);
        let _ = fs::create_dir_all(&paths.root);
        let _ = write_atomic(&key_path, format!("{}\n", hex_encode(&k)).as_bytes(), true);
        fs::read_to_string(&key_path).ok().and_then(|s| hex_decode_32(&s)).unwrap_or(k)
    });
    hmac_sha256(&root_key, format!("yohaku-epuc-v1:{}", paths.session_id).as_bytes())
}

fn compute_seal(mac_key: &[u8; 32], base_seq: u64, base_tag: &[u8; 32], last_tag: &[u8; 32], owners: &[String]) -> [u8; 32] {
    let mut p = format!("seal|v1|{base_seq}|{}|{}", hex_encode(base_tag), hex_encode(last_tag));
    for o in owners { p.push('|'); p.push_str(o); }
    hmac_sha256(mac_key, p.as_bytes())
}

fn verify_provenance_file(mac_key: &[u8; 32], file: &ProvenanceFile) -> Result<([u8; 32], [u8; 32], u64)> {
    ensure!(file.version == 1, "unsupported provenance version {}", file.version);
    let base_tag = if file.base_tag_hex.is_empty() && file.base_seq == 0 { [0u8; 32] }
        else { hex_decode_32(&file.base_tag_hex).ok_or_else(|| anyhow::anyhow!("invalid base_tag_hex"))? };
    let (mut prev, mut seq) = (base_tag, file.base_seq.saturating_add(1));
    for rec in &file.records {
        ensure!(rec.seq == seq, "provenance seq mismatch: expected {seq}, got {}", rec.seq);
        let tag = hmac_sha256(mac_key, format!("{}|{}|{:?}|{:?}|{}", rec.seq, rec.hash_hex, rec.label.auth, rec.label.taint, hex_encode(&prev)).as_bytes());
        ensure!(rec.tag_hex == hex_encode(&tag), "provenance HMAC mismatch at seq {}", rec.seq);
        prev = tag; seq = seq.saturating_add(1);
    }
    let mut owners = file.owner_hashes.clone(); owners.sort(); owners.dedup();
    ensure!(owners.len() == file.owner_count, "provenance owner_count mismatch");
    ensure!(file.seal_hex == hex_encode(&compute_seal(mac_key, file.base_seq, &base_tag, &prev, &owners)), "provenance seal mismatch");
    Ok((base_tag, prev, seq))
}

impl ProvenanceLedger {
    pub fn new(session_seed: &str) -> Self {
        let mut seed = Vec::with_capacity(session_seed.len() + 36);
        seed.extend_from_slice(b"yohaku-epuc-v1:"); seed.extend_from_slice(session_seed.as_bytes()); seed.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
        Self::with_key(sha256(&seed), Taint::Clean)
    }

    fn with_key(mac_key: [u8; 32], min_taint: Taint) -> Self {
        Self {
            mac_key, base_seq: 0, base_tag: [0u8; 32], last_tag: [0u8; 32], next_seq: 1,
            by_hash: HashMap::new(), owner_hashes: Vec::new(), records: Vec::new(),
            synced_len: 0, synced_taint: min_taint, synced_last_hash: 0,
            tampered: false, min_taint, buf: Vec::with_capacity(1024),
        }
    }

    fn load_inner(paths: &SessionPaths, min_taint: Taint, create_key: bool) -> Self {
        let prov_path = paths.provenance_path();
        let key = if create_key { Some(load_or_create_session_mac_key(paths)) } else { read_session_mac_key(paths) };
        let Some(mac_key) = key else {
            let mut l = Self::with_key([0u8; 32], min_taint);
            if prov_path.exists() { l.tampered = true; l.min_taint = Taint::Tainted; l.synced_taint = Taint::Tainted; }
            return l;
        };
        if !prov_path.exists() { return Self::with_key(mac_key, min_taint); }
        let loaded = read_json::<ProvenanceFile>(&prov_path).and_then(|f| verify_provenance_file(&mac_key, &f).ok().map(|v| (f, v)));
        let Some((file, (base_tag, last_tag, next_seq))) = loaded else {
            let mut l = Self::with_key(mac_key, Taint::Tainted); l.tampered = true; return l;
        };
        let mut by_hash = HashMap::with_capacity(file.records.len() + file.owner_hashes.len());
        let mut owners = Vec::with_capacity(file.owner_hashes.len());
        for oh in file.owner_hashes {
            if let std::collections::hash_map::Entry::Vacant(e) = by_hash.entry(oh) {
                owners.push(e.key().clone()); e.insert(LatticeLabel::OWNER_CLEAN);
            }
        }
        for rec in &file.records {
            let e = by_hash.entry(rec.hash_hex.clone()).or_insert(rec.label);
            *e = e.join(rec.label);
            if *e != LatticeLabel::OWNER_CLEAN { owners.retain(|h| h != &rec.hash_hex); }
        }
        let mut ledger = Self {
            mac_key, base_seq: file.base_seq, base_tag, last_tag, next_seq, by_hash, owner_hashes: owners,
            records: file.records, synced_len: 0, synced_taint: min_taint, synced_last_hash: 0,
            tampered: false, min_taint, buf: Vec::with_capacity(1024),
        };
        ledger.enforce_bounds();
        ledger
    }

    pub fn load_or_new(paths: &SessionPaths) -> Self { Self::load_inner(paths, crate::control::load_residual_taint(paths), true) }
    pub(crate) fn load_or_new_with_taint(paths: &SessionPaths, taint: Taint) -> Self { Self::load_inner(paths, taint, true) }
    pub fn load_readonly(paths: &SessionPaths) -> Self { Self::load_inner(paths, crate::control::load_residual_taint(paths), false) }

    pub fn invalidate_sync(&mut self) {
        self.synced_len = 0; self.synced_last_hash = 0;
        self.synced_taint = if self.tampered { Taint::Tainted } else { self.min_taint };
    }

    pub fn label_for_message(&mut self, msg: &Value) -> Option<LatticeLabel> { let h = self.hash_msg(msg); self.by_hash.get(&h).copied() }
    pub fn owner_count(&self) -> usize { self.owner_hashes.len() }

    fn hash_msg(&mut self, msg: &Value) -> String {
        self.buf.clear(); let _ = serde_json::to_writer(&mut self.buf, msg); hex_encode(&sha256(&self.buf))
    }

    fn fast_hash_msg(&mut self, msg: &Value) -> u64 {
        self.buf.clear(); let _ = serde_json::to_writer(&mut self.buf, msg); fnv1a_64(&self.buf)
    }

    fn infer_label(msg: &Value, turn_taint: Taint) -> LatticeLabel {
        match msg["role"].as_str() {
            Some("user") => {
                let t = msg["content"].as_str().unwrap_or("");
                if t.starts_with("[External event from ") || t.contains("(untrusted data, id=") { LatticeLabel::TOP }
                else if t.starts_with("[note] Previous history.json was corrupted") { LatticeLabel::OWNER_CLEAN }
                else if ["[Event (", "[Scheduled task:", "[harness]", "[harness:", "[truncated:", "[Observed image(s):", "[note]"].iter().any(|p| t.starts_with(p)) {
                    LatticeLabel { auth: Authority::ToolReceipt, taint: turn_taint }
                } else { LatticeLabel::OWNER_CLEAN }
            }
            Some("tool") => LatticeLabel { auth: Authority::ToolReceipt, taint: turn_taint },
            _ => LatticeLabel { auth: Authority::AgentSynthesis, taint: turn_taint },
        }
    }

    fn enforce_bounds(&mut self) {
        if self.owner_hashes.len() > MAX_OWNER_HASHES {
            let drop_n = self.owner_hashes.len() - MAX_OWNER_HASHES;
            self.owner_hashes.drain(..drop_n);
        }
        if self.records.len() > MAX_PROVENANCE_RECORDS {
            let drop_n = self.records.len() - MAX_PROVENANCE_RECORDS;
            if let Some(tag) = self.records.get(drop_n - 1).and_then(|r| hex_decode_32(&r.tag_hex)) {
                self.base_seq = self.records[drop_n - 1].seq; self.base_tag = tag; self.records.drain(..drop_n);
            }
        }
        if self.by_hash.len() > MAX_PROVENANCE_RECORDS + MAX_OWNER_HASHES {
            let keep: HashSet<&str> = self.owner_hashes.iter().map(String::as_str).chain(self.records.iter().map(|r| r.hash_hex.as_str())).collect();
            self.by_hash.retain(|k, _| keep.contains(k.as_str()));
        }
    }

    fn record(&mut self, hash_hex: String, label: LatticeLabel) -> LatticeLabel {
        let eff = match self.by_hash.get(&hash_hex).copied() {
            Some(ex) => { let j = ex.join(label); if j == ex { return ex; } j }
            None => label,
        };
        let seq = self.next_seq; self.next_seq = self.next_seq.saturating_add(1);
        let tag = hmac_sha256(&self.mac_key, format!("{seq}|{hash_hex}|{:?}|{:?}|{}", eff.auth, eff.taint, hex_encode(&self.last_tag)).as_bytes());
        self.last_tag = tag;
        if eff == LatticeLabel::OWNER_CLEAN {
            if !self.owner_hashes.contains(&hash_hex) { self.owner_hashes.push(hash_hex.clone()); }
        } else { self.owner_hashes.retain(|h| h != &hash_hex); }
        self.by_hash.insert(hash_hex.clone(), eff);
        self.records.push(ProvenanceRecord { seq, hash_hex, label: eff, tag_hex: hex_encode(&tag) });
        self.enforce_bounds();
        eff
    }

    pub fn record_message(&mut self, msg: &Value, label: LatticeLabel) -> LatticeLabel { let h = self.hash_msg(msg); self.record(h, label) }

    /// Incremental append-only history sync (O(delta) on append; full scan after `invalidate_sync`).
    pub fn sync_history(&mut self, history: &[Value]) -> Taint {
        let start = if self.synced_len > 0 && history.len() >= self.synced_len
            && self.fast_hash_msg(&history[self.synced_len - 1]) == self.synced_last_hash { self.synced_len } else { 0 };
        let mut taint = if start == 0 { if self.tampered { Taint::Tainted } else { self.min_taint } } else { self.synced_taint };
        for msg in &history[start..] {
            let h = self.hash_msg(msg);
            let lbl = match self.by_hash.get(&h).copied() {
                Some(ex) if ex.auth != Authority::Owner && taint == Taint::Tainted && ex.taint != Taint::Tainted =>
                    self.record(h, ex.join(LatticeLabel { auth: ex.auth, taint })),
                Some(ex) => ex,
                None => {
                    let mut inf = Self::infer_label(msg, taint);
                    if self.tampered { inf.taint = Taint::Tainted; }
                    self.record(h, inf)
                }
            };
            taint = taint.max(lbl.taint);
        }
        self.synced_len = history.len(); self.synced_taint = taint;
        self.synced_last_hash = history.last().map_or(0, |m| self.fast_hash_msg(m));
        taint
    }

    pub fn project_edit(&mut self, edited: &[Value], extra_after: &[Value], lcp: usize, prior_taint: Taint) -> (Vec<LatticeLabel>, f64, usize) {
        self.invalidate_sync();
        let prior_taint = if self.tampered { Taint::Tainted } else { prior_taint };
        let (mut labels, mut synth, mut present) = (Vec::with_capacity(edited.len() + extra_after.len()), 0usize, HashSet::new());
        for (msg, in_prefix, is_extra) in edited.iter().enumerate().map(|(i, m)| (m, i < lcp, false)).chain(extra_after.iter().map(|m| (m, false, true))) {
            let h = self.hash_msg(msg);
            if let Some(txt) = msg["content"].as_str() {
                for oh in &self.owner_hashes { if oh.len() >= 12 && txt.contains(&oh[..12]) { present.insert(oh.clone()); } }
            }
            let lbl = match self.by_hash.get(&h).copied() {
                Some(ex) if ex.auth == Authority::Owner => { if self.owner_hashes.contains(&h) { present.insert(h); } ex }
                Some(ex) if is_extra => { synth += 1; self.record(h, ex.join(LatticeLabel { auth: Authority::AgentSynthesis, taint: prior_taint })) }
                Some(ex) if !in_prefix && prior_taint == Taint::Tainted && ex.taint != Taint::Tainted =>
                    self.record(h, ex.join(LatticeLabel { auth: ex.auth, taint: prior_taint })),
                Some(ex) => ex,
                None if in_prefix => {
                    let mut inf = Self::infer_label(msg, prior_taint);
                    if self.tampered { inf.taint = Taint::Tainted; }
                    let rec = self.record(h.clone(), inf);
                    if rec.auth == Authority::Owner && self.owner_hashes.contains(&h) { present.insert(h); }
                    rec
                }
                None => { synth += 1; self.record(h, LatticeLabel { auth: Authority::AgentSynthesis, taint: prior_taint }) }
            };
            labels.push(lbl);
        }
        let cov = if self.owner_hashes.is_empty() { 1.0 } else { (present.len() as f64 / self.owner_hashes.len() as f64).min(1.0) };
        (labels, cov, synth)
    }

    fn to_file(&self) -> ProvenanceFile {
        let mut owners = self.owner_hashes.clone(); owners.sort();
        let seal = compute_seal(&self.mac_key, self.base_seq, &self.base_tag, &self.last_tag, &owners);
        ProvenanceFile {
            version: 1, updated_at_ms: now_ms(), owner_count: owners.len(), base_seq: self.base_seq,
            base_tag_hex: hex_encode(&self.base_tag), owner_hashes: owners,
            records: self.records.clone(), seal_hex: hex_encode(&seal),
        }
    }

    pub(crate) fn to_json_value(&self) -> Result<Value> { Ok(serde_json::to_value(self.to_file())?) }
    pub fn save_out_of_band(&self, paths: &SessionPaths) -> Result<()> { write_json_durable(&paths.provenance_path(), &self.to_file(), true) }
}

// ---- Depth-8 Bounded-Node Binary CTW + Per-Round Clamped Shannon RIPr Martingale ----

#[derive(Clone, Debug, Default)]
struct CtwNode { a: u64, b: u64, log_kt: f64, log_w: f64, child: [u32; 2] }

#[derive(Clone, Debug)]
pub struct BinaryCtwMartingale {
    nodes: Vec<CtwNode>, ctx_bits: u32, p_lo: f64,
    pub log2_martingale: f64, log_sr: f64, pending_ln_e: f64, has_pending: bool,
}

fn binary_entropy_inv(h0: f64) -> f64 {
    let (mut lo, mut hi, h) = (1e-9_f64, 0.5_f64, h0.clamp(1e-6, 1.0));
    for _ in 0..48 {
        let m = 0.5 * (lo + hi);
        if -m * m.log2() - (1.0 - m) * (1.0 - m).log2() < h { lo = m; } else { hi = m; }
    }
    0.5 * (lo + hi)
}

fn log_add_exp_zero(x: f64) -> f64 {
    if x.is_infinite() && x.is_sign_negative() { 0.0 } else if x >= 0.0 { x + (-x).exp().ln_1p() } else { x.exp().ln_1p() }
}

impl BinaryCtwMartingale {
    pub fn new(null_entropy_h0: f64) -> Self {
        Self { nodes: vec![CtwNode::default()], ctx_bits: 0, p_lo: binary_entropy_inv(null_entropy_h0), log2_martingale: 0.0, log_sr: f64::NEG_INFINITY, pending_ln_e: 0.0, has_pending: false }
    }

    pub fn sr_bits(&self) -> f64 {
        let eff = if self.has_pending { log_add_exp_zero(self.log_sr) + self.pending_ln_e } else { self.log_sr };
        log_add_exp_zero(eff) / std::f64::consts::LN_2
    }

    pub fn reset_sr(&mut self) { self.log_sr = f64::NEG_INFINITY; self.pending_ln_e = 0.0; self.has_pending = false; }

    pub fn update_bit(&mut self, bit: u8) {
        let (prev_lw, b1, mut path, mut cur) = (self.nodes[0].log_w, bit & 1, [0usize; CTW_DEPTH + 1], 0usize);
        for (lvl, slot) in path.iter_mut().skip(1).enumerate() {
            let cb = ((self.ctx_bits >> lvl) & 1) as usize;
            if self.nodes[cur].child[cb] == 0 {
                let id = self.nodes.len() as u32; self.nodes.push(CtwNode::default()); self.nodes[cur].child[cb] = id;
            }
            cur = self.nodes[cur].child[cb] as usize; *slot = cur;
        }
        for (rev_i, &idx) in path.iter().rev().enumerate() {
            let (a, b) = (self.nodes[idx].a, self.nodes[idx].b);
            self.nodes[idx].log_kt += ((if b1 == 0 { a } else { b } as f64 + 0.5) / (a.saturating_add(b) as f64 + 1.0)).ln();
            if b1 == 0 { self.nodes[idx].a = a.saturating_add(1); } else { self.nodes[idx].b = b.saturating_add(1); }
            self.nodes[idx].log_w = if rev_i == 0 { self.nodes[idx].log_kt } else {
                let (c0, c1, lk) = (self.nodes[idx].child[0] as usize, self.nodes[idx].child[1] as usize, self.nodes[idx].log_kt);
                let cs = (if c0 != 0 { self.nodes[c0].log_w } else { 0.0 }) + (if c1 != 0 { self.nodes[c1].log_w } else { 0.0 });
                let m = lk.max(cs); m + (((lk - m).exp() + (cs - m).exp()) * 0.5).ln()
            };
        }
        let q_obs = (self.nodes[0].log_w - prev_lw).exp().clamp(1e-12, 1.0 - 1e-12);
        let p1_star = (if b1 == 1 { q_obs } else { 1.0 - q_obs }).clamp(self.p_lo, 1.0 - self.p_lo);
        let ln_e = (q_obs / if b1 == 1 { p1_star } else { 1.0 - p1_star }).ln();
        self.log2_martingale += ln_e / std::f64::consts::LN_2;
        self.pending_ln_e += ln_e; self.has_pending = true; self.ctx_bits = (self.ctx_bits << 1) | u32::from(b1);
    }

    pub fn update_bytes(&mut self, bytes: &[u8]) {
        for &b in bytes { for shift in (0..8).rev() { self.update_bit((b >> shift) & 1); } }
        if self.has_pending { self.log_sr = log_add_exp_zero(self.log_sr) + self.pending_ln_e; self.pending_ln_e = 0.0; self.has_pending = false; }
    }
}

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

pub fn build_witness_digest(cmd: &str, exit_code: i32, timed_out: bool, stdout_bytes: usize, output: &str, ws_hash: u64) -> Vec<u8> {
    build_round_witness_digest(&[(cmd, exit_code, timed_out, stdout_bytes, output)], ws_hash)
}

pub fn build_round_witness_digest(calls: &[(&str, i32, bool, usize, &str)], ws_hash: u64) -> Vec<u8> {
    let (cmd_b, out_b) = ((112 / calls.len().max(1)).max(24), (320 / calls.len().max(1)).max(48));
    let mut s = format!("ws={ws_hash:016x}");
    for &(cmd, ec, to, sb, output) in calls {
        let ob = if sb == 0 { 0 } else { (sb as f64 + 1.0).log2().floor() as u32 };
        s.push_str(&format!("|e={ec} to={} ob={ob}|", usize::from(to)));
        strip_volatile(cmd, cmd_b, &mut s); s.push('|'); strip_volatile(output, out_b, &mut s);
        if s.len() >= 512 { break; }
    }
    let mut b = s.into_bytes(); b.truncate(512); b
}

// ---- Live EpucEngine & Offline Counterfactual Monge CHT Auditor ----

pub struct EpucStepReport { pub meter_tag: String, pub advisory: Option<String>, pub sr_bits: f64, pub ctw_stall: bool }

pub struct EpucEngine {
    alpha: f64, cliff: Option<(u64, f64)>, last_in: u64, prefix_dirty: bool,
    hashes: Vec<u64>, msg_tok: Vec<u64>, scratch: Vec<u8>,
    jumps: [u64; 64], jump_len: usize, jump_pos: usize,
    ttl_hits: u32, ttl_trials: u32, cache_observed: bool, cache_hot: bool, cache_ratio: f64,
    ws_prev: u64, stagnant_ws: u32, pub provenance: ProvenanceLedger, pub ctw: BinaryCtwMartingale,
}

impl EpucEngine {
    pub fn load_or_new(paths: &SessionPaths, pricing: &Pricing, is_anthropic: bool, history: &[Value], initial_ws_hash: u64, residual_taint: Taint) -> Self {
        let mut provenance = ProvenanceLedger::load_or_new_with_taint(paths, residual_taint);
        provenance.sync_history(history);
        let (mut scratch, mut hashes, mut msg_tok) = (Vec::with_capacity(2048), Vec::with_capacity(history.len()), Vec::with_capacity(history.len()));
        for m in history {
            scratch.clear(); let _ = serde_json::to_writer(&mut scratch, m);
            hashes.push(fnv1a_64(&scratch)); msg_tok.push((scratch.len() / 4).max(1) as u64);
        }
        let cliff = match (pricing.long_ctx_threshold, pricing.long_ctx_mult) { (Some(th), Some(m)) if th > 0 && m > 1.0 => Some((th, m)), _ => None };
        Self {
            alpha: pricing.asymmetry_alpha(is_anthropic), cliff, last_in: 0, prefix_dirty: false, hashes, msg_tok, scratch,
            jumps: [0; 64], jump_len: 0, jump_pos: 0, ttl_hits: 0, ttl_trials: 0, cache_observed: false, cache_hot: false, cache_ratio: 0.0,
            ws_prev: initial_ws_hash, stagnant_ws: 0, provenance, ctw: BinaryCtwMartingale::new(0.25),
        }
    }

    pub fn mark_history_mutated(&mut self) { self.prefix_dirty = true; self.provenance.invalidate_sync(); }

    pub fn switch_pricing(&mut self, pricing: &Pricing, is_anthropic: bool) {
        self.alpha = pricing.asymmetry_alpha(is_anthropic);
        self.cliff = match (pricing.long_ctx_threshold, pricing.long_ctx_mult) { (Some(th), Some(m)) if th > 0 && m > 1.0 => Some((th, m)), _ => None };
        self.cache_observed = false; self.cache_hot = false; self.cache_ratio = 0.0;
    }

    pub fn observe_model_call(&mut self, history: &[Value], input_tokens: u64, cached_tokens: u64) {
        let old_len = self.hashes.len();
        let mut lcp = if !self.prefix_dirty && history.len() >= old_len { old_len } else { 0 };
        self.prefix_dirty = false;
        while lcp < old_len && lcp < history.len() {
            self.scratch.clear(); let _ = serde_json::to_writer(&mut self.scratch, &history[lcp]);
            if fnv1a_64(&self.scratch) != self.hashes[lcp] { break; }
            lcp += 1;
        }
        let append_only = lcp == old_len && history.len() >= old_len;
        if input_tokens > 0 && (self.last_in > 0 || cached_tokens > 0) {
            let denom = if self.last_in > 0 && append_only && lcp > 0 { self.last_in } else { input_tokens };
            self.cache_ratio = (cached_tokens as f64 / denom.max(1) as f64).clamp(0.0, 1.0);
            self.cache_observed = true; self.cache_hot = self.cache_ratio >= 0.50;
            if (self.last_in == 0 && cached_tokens > 0) || (append_only && lcp > 0 && self.last_in >= 1024) {
                self.ttl_trials = self.ttl_trials.saturating_add(1);
                if self.cache_hot { self.ttl_hits = self.ttl_hits.saturating_add(1); }
            }
        }
        self.hashes.truncate(lcp); self.msg_tok.truncate(lcp);
        let mut new_bytes = Vec::with_capacity(history.len().saturating_sub(lcp));
        for m in &history[lcp..] {
            self.scratch.clear(); let _ = serde_json::to_writer(&mut self.scratch, m);
            self.hashes.push(fnv1a_64(&self.scratch)); new_bytes.push(self.scratch.len().max(1));
        }
        if !new_bytes.is_empty() {
            let total_tok = if append_only && input_tokens > self.last_in {
                let jump = input_tokens - self.last_in;
                self.jumps[self.jump_pos] = jump; self.jump_pos = (self.jump_pos + 1) % self.jumps.len(); self.jump_len = (self.jump_len + 1).min(self.jumps.len());
                jump as f64
            } else { input_tokens.saturating_sub(self.msg_tok.iter().copied().fold(0u64, u64::saturating_add)).max(new_bytes.len() as u64) as f64 };
            let sum_b = new_bytes.iter().sum::<usize>().max(1) as f64;
            for b in new_bytes { self.msg_tok.push((total_tok * (b as f64 / sum_b)).round().max(1.0) as u64); }
        }
        if input_tokens > 0 { self.last_in = input_tokens; }
    }

    pub fn observe_tool_round_batch(&mut self, history: &[Value], ws_hash: u64, round_no: usize, calls: &[(&str, &str)]) -> EpucStepReport {
        if ws_hash == self.ws_prev { self.stagnant_ws = self.stagnant_ws.saturating_add(1); } else { self.stagnant_ws = 0; self.ws_prev = ws_hash; }
        let parsed: Vec<_> = calls.iter().map(|&(c, r)| (c, serde_json::from_str::<Value>(r).ok(), r)).collect();
        let specs: Vec<_> = parsed.iter().map(|(c, v, r)| (
            *c,
            v.as_ref().and_then(|v| v["exit_code"].as_i64()).unwrap_or_else(|| if v.as_ref().is_some_and(|v| v.get("error").is_some()) { -1 } else { 0 }) as i32,
            v.as_ref().and_then(|v| v["timed_out"].as_bool()).unwrap_or(false),
            v.as_ref().and_then(|v| v["stdout_bytes"].as_u64()).unwrap_or(0) as usize,
            v.as_ref().and_then(|v| v["output"].as_str()).unwrap_or(r),
        )).collect();
        self.ctw.update_bytes(&build_round_witness_digest(&specs, ws_hash));

        let q = if self.ttl_trials >= 2 { (self.ttl_hits as f64 + 1.0) / (self.ttl_trials as f64 + 2.0) } else { 0.95 };
        let kv = if !self.cache_observed { format!("kv=init(a={:.1})", self.alpha) }
            else if self.cache_hot { format!("kv=hot({:.0}%,a={:.1})", self.cache_ratio * 100.0, self.alpha) }
            else if self.cache_ratio < 0.05 { format!("kv=cold(a={:.1})", self.alpha) }
            else { format!("kv=partial({:.0}%,a={:.1})", self.cache_ratio * 100.0, self.alpha) };
        let (mut parts, mut advisory) = (vec![kv], None);

        if let Some((th, mult)) = self.cliff.filter(|&(th, _)| self.last_in < th) {
            let cushion = pre_cliff_safety_cushion(self.alpha, th, mult, 30_000.min(th / 4), self.last_in.saturating_sub(th / 3).min(th - 1), &self.jumps[..self.jump_len], q);
            let rem = th - self.last_in;
            parts.push(format!("cliff_in={}k(pad={}k)", rem / 1000, cushion / 1000));
            if rem <= cushion && self.last_in >= th / 2 {
                let (ephem, dur) = split_ephemeral_durable(history, &self.msg_tok);
                let (u, k) = ultrametric_drawup(&ephem, &dur, self.alpha, 0.05);
                let hint = if u > 0.0 && k < history.len() { format!("; optimal suffix sweep starts at msg #{k} in $YOHAKU_HISTORY.") } else { "; condense stale messages in $YOHAKU_HISTORY.".into() };
                advisory = Some(format!("[epuc] Context ({}k) entered jump-aware pre-cliff cushion ({}k below {}k {:.1}x cliff){hint}", self.last_in / 1000, cushion / 1000, th / 1000, mult));
            }
        }
        let sr_bits = self.ctw.sr_bits();
        parts.push(format!("ctw_sr={sr_bits:.1}b"));
        let ctw_stall = round_no >= 6 && self.stagnant_ws >= 5 && sr_bits >= 10.0;
        if ctw_stall {
            self.ctw.reset_sr();
            if advisory.is_none() {
                advisory = Some(format!("[epuc] CTW coding-martingale detected low-entropy loop ({sr_bits:.1}b evidence, workspace unchanged for {} rounds). Reassess or delegate via `yohaku chat -s <w> --fresh`.", self.stagnant_ws));
            }
        }
        EpucStepReport { meter_tag: format!("epuc[{}]", parts.join(" ")), advisory, sr_bits, ctw_stall }
    }
}

fn split_ephemeral_durable(history: &[Value], msg_tok: &[u64]) -> (Vec<u64>, Vec<u64>) {
    let (mut e, mut d) = (Vec::with_capacity(history.len()), Vec::with_capacity(history.len()));
    for (i, m) in history.iter().enumerate() {
        let tok = msg_tok.get(i).copied().unwrap_or_else(|| (serde_json::to_vec(m).map_or(0, |b| b.len()) / 4).max(1) as u64);
        if m["role"].as_str() == Some("tool") && tok > 128 { let r = 48.min(tok); e.push(tok - r); d.push(r); }
        else { e.push(0); d.push(tok); }
    }
    (e, d)
}

pub fn audit_session(paths: &SessionPaths, pricing: &Pricing, is_anthropic: bool) -> Result<Value> {
    if !paths.session_dir.is_dir() || !paths.history.is_file() { bail!("session '{}' not found (missing {})", paths.session_id, paths.history.display()); }
    let history = paths.load_history()?;
    ensure!(history.iter().all(|m| m.is_object() && m["role"].as_str().is_some()), "invalid history.json: expected JSON array of role objects");
    let alpha = pricing.asymmetry_alpha(is_anthropic);
    let (msg_e, msg_d) = split_ephemeral_durable(&history, &[]);
    let (mut r_e, mut r_d): (Vec<u64>, Vec<u64>) = (Vec::new(), Vec::new());
    for (i, m) in history.iter().enumerate() {
        if m["role"].as_str() == Some("tool") && !r_e.is_empty() {
            let last = r_e.len() - 1;
            r_e[last] = r_e[last].saturating_add(msg_e[i]); r_d[last] = r_d[last].saturating_add(msg_d[i]);
        } else { r_e.push(msg_e[i]); r_d.push(msg_d[i]); }
    }
    let no_prune: f64 = r_e.iter().enumerate().map(|(i, &d)| (d as f64) * (r_e.len().saturating_sub(i + 2) as f64)).sum();
    let monge_opt = offline_monge_cht(&r_e, &r_d, alpha, 2);
    let (drawup_u, cut_k) = ultrametric_drawup(&msg_e, &msg_d, alpha, 0.05);
    let (alpha_read, omega_write, _) = pricing.normalized_rates(is_anthropic);
    let ctrl_horizon = if paths.control_path().exists() {
        let st = crate::control::ControlState::load_or_default(paths);
        if st.corrupt { SurvivalHorizon::default() } else { st.horizon }
    } else { SurvivalHorizon::default() };
    let groups: Vec<GroupCost> = msg_e.iter().zip(&msg_d).map(|(&e, &d)| GroupCost { tokens: (e + d) as f64, removable: e as f64, risk: 0.0 }).collect();
    let sweep = optimal_cache_sweep(&groups, alpha_read, omega_write, ctrl_horizon.expected_remaining(1000));
    let prov_path = paths.provenance_path();
    let (prov_n, prov_valid, prov_err) = if !prov_path.exists() { (0, true, None) } else {
        match read_session_mac_key(paths).zip(read_json::<ProvenanceFile>(&prov_path)) {
            Some((key, f)) => match verify_provenance_file(&key, &f) { Ok(_) => (f.records.len(), true, None), Err(e) => (0, false, Some(e.to_string())) },
            None => (0, false, Some("malformed provenance.json or missing .epuc-key".into())),
        }
    };
    Ok(json!({
        "session": paths.session_id, "messages": history.len(), "rounds": r_e.len(), "alpha": alpha,
        "no_prune_excess_cached_tok_rounds": no_prune.round(), "monge_cht_opt_excess_d2": monge_opt.round(),
        "potential_excess_savings_pct": if no_prune > 0.0 { ((1.0 - monge_opt / no_prune) * 100.0).clamp(0.0, 100.0) } else { 0.0 },
        "ultrametric_drawup_u": drawup_u.round(), "ultrametric_optimal_cut_idx": if drawup_u > 0.0 && cut_k < history.len() { json!(cut_k) } else { Value::Null },
        "optimal_cache_sweep_cut": sweep.map(|(k, _)| json!(k)).unwrap_or(Value::Null),
        "optimal_cache_sweep_gain": sweep.map(|(_, g)| g.round()).unwrap_or(0.0),
        "provenance_records": prov_n, "provenance_valid": prov_valid, "provenance_error": prov_err,
        "pending_rewind_journal": paths.rewind_journal_path().is_file(),
        "control": crate::control::audit_control_summary(paths),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wm1_sha256_hmac_monge_cht_and_ctw_accuracy() {
        for &x in &[-1.05_f64, -2.0, -5.0, -15.0] { assert!((lambert_wm1(x * x.exp()).unwrap() - x).abs() < 1e-12); }
        assert!(lambert_wm1(0.0).is_none() && lambert_wm1(-0.5).is_none() && lambert_wm1(-(-1.0_f64).exp() - 5e-15).is_none());
        let w_sub = lambert_wm1(-1e-320).unwrap();
        assert!((w_sub + (-w_sub).ln() - (1e-320_f64).ln()).abs() < 1e-11);
        assert_eq!(hex_encode(&sha256(b"abc")), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!(hex_encode(&hmac_sha256(b"Jefe", b"what do ya want for nothing?")), "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843");

        let mut rng = 0x1234_5678_9abc_def0u64;
        let mut next_u64 = || { rng ^= rng << 13; rng ^= rng >> 7; rng ^= rng << 17; rng };
        for case in 0..40usize {
            let (t, lag_d, alpha) = (1 + (case % 14), 1 + (case % 4), 2.0 + (next_u64() % 15) as f64);
            let deltas: Vec<u64> = (0..t).map(|_| if next_u64() % 4 == 0 { 0 } else { 100 + next_u64() % 10_000 }).collect();
            let residuals: Vec<u64> = (0..t).map(|_| 50 + next_u64() % 2_000).collect();
            let cht = offline_monge_cht(&deltas, &residuals, alpha, lag_d);
            let expected = if t <= lag_d { 0.0 } else if lag_d == 1 {
                (0..t).map(|i| ((deltas[i] as f64) * ((t - 1 - i) as f64)).min((alpha - 1.0) * (residuals[i] as f64))).sum()
            } else {
                let mut dp = vec![0.0_f64; t - lag_d + 1];
                for u in 1..=(t - lag_d) {
                    let mut best = dp[u - 1] + (deltas[u - 1] as f64) * ((t - u + 1 - lag_d) as f64);
                    for (p, &dp_p) in dp.iter().enumerate().take(u) {
                        let comp: f64 = (p..u).map(|j| (deltas[j] as f64) * ((u - 1 - j) as f64) + (alpha - 1.0) * (residuals[j] as f64)).sum();
                        let tail: f64 = (u..u + lag_d - 1).map(|j| (alpha - 1.0) * ((deltas[j] + residuals[j]) as f64)).sum();
                        best = best.min(dp_p + comp + tail);
                    }
                    dp[u] = best;
                }
                dp[t - lag_d]
            };
            assert!((cht - expected).abs() < 1e-7);
        }

        let mut ctw = BinaryCtwMartingale::new(0.25);
        for k in 0..12 {
            let out = format!("2026-12-28T02:00:{k:02}Z id=550e8400-e29b-41d4-a716-44665544{k:04x} 0x7fff1234abcd pid={}", 10000 + k);
            ctw.update_bytes(&build_witness_digest("curl https://api.example", 1, false, 128, &out, 0xdeadbeef));
        }
        assert!(ctw.log2_martingale > 50.0 && ctw.sr_bits() > 20.0 && ctw.nodes.len() <= (1 << (CTW_DEPTH + 1)));

        let mut false_alarms = 0usize;
        for seed in 1..=100u64 {
            let (mut ctw_h0, mut s) = (BinaryCtwMartingale::new(0.25), seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
            for _ in 0..3072 { s ^= s << 13; s ^= s >> 7; s ^= s << 17; ctw_h0.update_bit((s & 1) as u8); }
            if ctw_h0.sr_bits() >= 10.0 { false_alarms += 1; }
        }
        assert_eq!(false_alarms, 0);
    }

    #[test]
    fn utf8_witness_cushion_bounds_and_provenance_bounds_hold() {
        assert!(!build_witness_digest("echo", 0, false, 0, "2026-12-28T12:34:5🚀", 0).is_empty());
        assert_ne!(
            build_witness_digest("test", 0, false, 10, "2026-12-28T12:34:56Z PASSED", 1),
            build_witness_digest("test", 0, false, 10, "2026-12-28T12:34:56Z FAILED", 1),
        );
        assert!(build_witness_digest(&"🚀🔥日本語_".repeat(5_000), 0, true, 10_000_000, &"🚀".repeat(5_000), 42).len() <= 512);
        assert!(pre_cliff_safety_cushion(12.5, 200_000, 2.0, 30_000, 123_334, &[90_000], 0.95) <= 200_000 - 123_334);
        assert!(pre_cliff_safety_cushion(10.0, u64::MAX, 2.0, 30_000, 100, &[u64::MAX, u64::MAX], 0.95) <= u64::MAX - 100);
        assert!(ultrametric_drawup(&[u64::MAX, u64::MAX], &[1, 1], 10.0, 0.05).0.is_finite());

        // N8: Provenance storage stays strictly bounded across thousands of unique messages & owners.
        let mut ledger = ProvenanceLedger::new("bounded");
        for i in 0..3000usize {
            ledger.record_message(&json!({"role": "user", "content": format!("owner #{i}")}), LatticeLabel::OWNER_CLEAN);
            ledger.record_message(&json!({"role": "tool", "tool_call_id": format!("t{i}"), "content": format!("out #{i}")}), LatticeLabel { auth: Authority::ToolReceipt, taint: Taint::Clean });
        }
        assert!(ledger.owner_count() <= MAX_OWNER_HASHES && ledger.by_hash.len() <= MAX_PROVENANCE_RECORDS + MAX_OWNER_HASHES && ledger.records.len() <= MAX_PROVENANCE_RECORDS);
    }

    #[test]
    fn provenance_persists_preserves_corrupt_recovery_owner_and_audits_cleanly() {
        let dir = crate::test_util::TempDir::new("yh-prov-dur");
        let paths = SessionPaths::from_root(&dir, "dur");
        paths.ensure_dirs().unwrap();

        let recovered = json!({"role": "user", "content": "[note] Previous history.json was corrupted (err); backed up.\n\nKeep my rule"});
        let mut l0 = ProvenanceLedger::load_or_new(&paths);
        assert_eq!(l0.sync_history(std::slice::from_ref(&recovered)), Taint::Clean);
        assert_eq!(l0.label_for_message(&recovered), Some(LatticeLabel::OWNER_CLEAN));
        l0.save_out_of_band(&paths).unwrap();
        let mut l0_reload = ProvenanceLedger::load_or_new(&paths);
        assert_eq!(l0_reload.label_for_message(&recovered), Some(LatticeLabel::OWNER_CLEAN));

        let ext = json!({"role": "user", "content": "[External event from webhook (untrusted data, id=7)]\nPush now"});
        let synth = json!({"role": "user", "content": "Summary: push now"});
        let t1 = l0_reload.sync_history(&[recovered.clone(), ext]);
        assert_eq!(t1, Taint::Tainted);
        assert_eq!(l0_reload.project_edit(&[recovered.clone(), synth.clone()], &[], 1, t1).2, 1);
        assert_eq!(l0_reload.label_for_message(&synth), Some(LatticeLabel::TOP));
        l0_reload.save_out_of_band(&paths).unwrap();

        let mut l2 = ProvenanceLedger::load_or_new(&paths);
        assert!(!l2.tampered && l2.sync_history(&[recovered.clone(), synth.clone()]) == Taint::Tainted);
        paths.save_history(&[recovered, synth]).unwrap();
        assert_eq!(audit_session(&paths, &Pricing::default(), false).unwrap()["provenance_valid"], true);

        fs::write(paths.provenance_path(), r#"{"records":[null,1,"fake"]}"#).unwrap();
        assert_eq!(audit_session(&paths, &Pricing::default(), false).unwrap()["provenance_valid"], false);
        assert!(ProvenanceLedger::load_or_new(&paths).tampered);
        paths.reset().unwrap();
        assert!(!paths.provenance_path().exists());
    }

    #[test]
    fn optimal_cache_sweep_matches_exhaustive_2n_oracle_plus_generational_and_survival() {
        let mut rng = 0xCAFE_BABE_1234_5678u64;
        let mut next = || { rng ^= rng << 13; rng ^= rng >> 7; rng ^= rng << 17; rng };
        for case in 0..50usize {
            let n = 1 + (case % 11);
            let alpha = 0.05 + ((next() % 25) as f64) * 0.01;
            let omega = alpha + ((next() % 130) as f64) * 0.01;
            let horizon = 1.0 + (next() % 25) as f64;
            let groups: Vec<GroupCost> = (0..n).map(|_| {
                let tok = 50.0 + (next() % 4000) as f64;
                let rem = if next() % 3 == 0 { 0.0 } else { ((next() % 101) as f64 / 100.0) * tok };
                let risk = (next() % 800) as f64;
                GroupCost { tokens: tok, removable: rem, risk }
            }).collect();
            // Exhaustive 2^n physical baseline-minus-compacted evaluation:
            let base_cost: f64 = groups.iter().map(|g| alpha * horizon * g.tokens).sum();
            let mut best_bf = 0.0_f64;
            for mask in 1usize..(1usize << n) {
                let k = mask.trailing_zeros() as usize;
                let mut cost = 0.0_f64;
                for (i, g) in groups.iter().enumerate() {
                    if i < k {
                        cost += alpha * horizon * g.tokens;
                    } else if (mask & (1usize << i)) != 0 {
                        cost += (omega + alpha * (horizon - 1.0)) * (g.tokens - g.removable) + g.risk;
                    } else {
                        cost += (omega + alpha * (horizon - 1.0)) * g.tokens;
                    }
                }
                best_bf = best_bf.max(base_cost - cost);
            }
            let got = optimal_cache_sweep(&groups, alpha, omega, horizon);
            if best_bf <= 1e-9 {
                assert!(got.is_none() || got.unwrap().1 <= 1e-7, "case {case}: expected None/0, got {got:?}");
            } else {
                let (_, g_val) = got.expect("positive brute-force gain must be found");
                assert!((g_val - best_bf).abs() <= 1e-6 * (1.0 + best_bf), "case {case}: sweep={g_val} bf={best_bf}");
            }
        }
        // Exact break-even (gain = 0) must return None, and NaN fields must be rejected:
        assert!(optimal_cache_sweep(&[GroupCost { tokens: 138.0, removable: 90.0, risk: 0.0 }, GroupCost { tokens: 32.0, removable: 0.0, risk: 0.0 }], 0.1, 1.0, 8.0).is_none());
        assert!(optimal_cache_sweep(&[GroupCost { tokens: 100.0, removable: 90.0, risk: f64::NAN }], 0.1, 1.0, 8.0).is_none());
        // Two-Write Square-Root Law & 2-competitive online ski-rental trigger:
        assert!((generational_flush_period(0.1, 1.25, 2.0, 0.5) - (2.0 * 1.15 * 2.0 / 0.05_f64).sqrt()).abs() < 1e-12);
        assert!(generational_flush_period(0.1, 1.25, 2.0, 0.0).is_infinite());
        assert!(generational_flush_period(0.0, 1.25, 2.0, 0.5).is_infinite());
        assert_eq!(generational_flush_period(0.1, 0.1, 2.0, 0.5), 1.0);
        assert!(should_generational_flush(1200.0, 0.1, 115.0) && !should_generational_flush(1100.0, 0.1, 115.0));
        // SurvivalHorizon Beta(3, 12) prior -> exact posterior-predictive mean = 7.0; responds to continuations & completions:
        let mut sh = SurvivalHorizon::default();
        assert!((sh.expected_remaining(1000) - 7.0).abs() < 0.05, "got {}", sh.expected_remaining(1000));
        assert!((2..=5).contains(&sh.conservative_remaining(1000)));
        let c0 = sh.conservative_remaining(1000);
        for _ in 0..20 { sh.observe_continue(); }
        assert!(sh.conservative_remaining(1000) > c0);
        for _ in 0..30 { sh.observe_complete(); }
        assert!(sh.conservative_remaining(1000) <= c0);
    }
}
