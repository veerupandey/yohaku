use crate::{agent::{self, AgentOptions}, daemon::Shared, model::{ModelClient, ProviderConfig}, secrets, session::{ceil_char_boundary, env_parse, env_str, floor_char_boundary, list_sessions, now_ms, sanitize_session_id, write_atomic, write_json, Meter, SessionPaths}};
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::{BTreeMap, HashSet}, fs, path::{Path, PathBuf}, sync::{atomic::AtomicBool, Arc, Mutex, OnceLock}, thread, time::{Duration, UNIX_EPOCH}};

pub const MEMORY_MAX_BYTES: usize = 4096;
pub const CONSOLIDATOR_SESSION: &str = "_memory_consolidator";

pub fn fnv1a_64(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3))
}

pub fn context_window_for_model(model: &str) -> u64 { context_window_for_model_with_override(model, env_str("YOHAKU_CONTEXT_WINDOW").as_deref()) }
pub fn context_window_for_model_with_override(_model: &str, env_override: Option<&str>) -> u64 { env_override.and_then(|s| s.parse::<u64>().ok()).filter(|&n| n >= 4_000).unwrap_or(200_000) }

pub fn list_memory_files(state_dir: &Path, max_entries: usize) -> (Vec<String>, usize) {
    fn walk(base: &Path, dir: &Path, depth: usize, out: &mut Vec<String>) {
        let Ok(rd) = fs::read_dir(dir) else { return };
        for e in rd.filter_map(Result::ok) {
            if e.file_name().to_string_lossy().starts_with('.') { continue; }
            let p = e.path();
            if p.is_file() {
                if let Ok(rel) = p.strip_prefix(base) { out.push(rel.to_string_lossy().replace('\\', "/")); }
            } else if p.is_dir() && depth < 2 { walk(base, &p, depth + 1, out); }
        }
    }
    let root = state_dir.join("memory");
    let mut all = Vec::new();
    if root.is_dir() { walk(&root, &root, 0, &mut all); }
    all.sort();
    let omitted = all.len().saturating_sub(max_entries);
    all.truncate(max_entries);
    (all, omitted)
}

pub fn load_bounded_memory(path: &Path, max_bytes: usize, secret_map: &BTreeMap<String, String>) -> String {
    load_bounded_memory_with_redactor(path, max_bytes, &secrets::redactor_for_map(secret_map))
}

pub fn load_bounded_memory_with_redactor(path: &Path, max_bytes: usize, redactor: &Arc<secrets::Redactor>) -> String {
    let Ok(raw) = fs::read_to_string(path) else { return String::new() };
    let scrubbed = redactor.redact_str(&raw);
    let t = scrubbed.trim();
    if t.is_empty() || t.len() <= max_bytes { return t.to_owned(); }
    let cut = floor_char_boundary(t, max_bytes);
    let cut = t[..cut].rfind('\n').filter(|&p| p >= cut / 2).unwrap_or(cut);
    format!("{}\n\n[truncated: {}B over {max_bytes}B budget; move details into $YOHAKU_MEMORY_DIR]", t[..cut].trim_end(), t.len() - cut)
}

fn is_valid_data_image_uri(s: &str) -> bool {
    let Some((mime_sub, b64)) = s.strip_prefix("data:image/").and_then(|r| r.split_once(";base64,")) else { return false };
    let norm = match mime_sub.to_ascii_lowercase().as_str() { "jpg" => "jpeg".into(), o if !o.is_empty() => o.to_owned(), _ => return false };
    if b64.len() < 16 { return false; }
    let clean: String = b64.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    base64::Engine::decode(&base64::engine::general_purpose::STANDARD, clean.as_bytes()).ok()
        .is_some_and(|d| crate::model::detect_image_mime_ext(&d, "", "").is_some_and(|(m, _)| m == format!("image/{norm}")))
}

pub fn redact_history_value(messages: &mut [Value], secret_map: &BTreeMap<String, String>) {
    if !secret_map.is_empty() { redact_history_with_redactor(messages, &secrets::redactor_for_map(secret_map)); }
}
pub fn redact_history_with_needles(messages: &mut [Value], needles: &[String]) {
    if !needles.is_empty() { redact_history_with_redactor(messages, &Arc::new(secrets::Redactor::from_needles(needles))); }
}

pub fn redact_history_with_redactor(messages: &mut [Value], redactor: &Arc<secrets::Redactor>) {
    if redactor.is_empty() { return; }
    fn walk_payload(v: &mut Value, red: &Arc<secrets::Redactor>) {
        match v {
            Value::String(t) => if let std::borrow::Cow::Owned(r) = secrets::redact_with_redactor(t, red) { *t = r; },
            Value::Array(a) => a.iter_mut().for_each(|x| walk_payload(x, red)),
            Value::Object(m) => m.values_mut().for_each(|x| walk_payload(x, red)),
            _ => {}
        }
    }
    for msg in messages.iter_mut() {
        let Some(obj) = msg.as_object_mut() else { walk_payload(msg, redactor); continue };
        if !obj.contains_key("role") { walk_payload(msg, redactor); continue; }
        // Schema-aware redaction: scrub textual payloads & tool arguments while preserving protocol IDs (role, tool_call_id, tool_calls[*].id/name).
        if let Some(c) = obj.get_mut("content") { walk_payload(c, redactor); }
        if let Some(calls) = obj.get_mut("tool_calls").and_then(Value::as_array_mut) {
            for c in calls { if let Some(a) = c.as_object_mut().and_then(|o| o.get_mut("arguments")) { walk_payload(a, redactor); } }
        }
        if let Some(imgs) = obj.get_mut("images").and_then(Value::as_array_mut) {
            for img in imgs { if let Value::String(s) = img { if !is_valid_data_image_uri(s) { if let std::borrow::Cow::Owned(r) = secrets::redact_with_redactor(s, redactor) { *s = r; } } } }
        }
        if let Some(r) = obj.get_mut("reasoning") { walk_payload(r, redactor); }
    }
}

/// 8-class single-pass BPE-free token estimator (zero tokenizer crates, deterministic linear-time approximation).
pub fn estimate_str_tokens(s: &str) -> u64 {
    let bytes = s.as_bytes();
    let mut c = [0u64; 8];
    let (mut i, mut prev_kind) = (0usize, 0u8); // 1=lower, 2=upper, 3=digit
    while i < bytes.len() {
        let b = bytes[i];
        if b < 0x80 {
            match b {
                b'a'..=b'z' => { c[usize::from(prev_kind == 3)] += 1; prev_kind = 1; }
                b'A'..=b'Z' => { c[usize::from(prev_kind == 1 || prev_kind == 3)] += 1; prev_kind = 2; }
                b'0'..=b'9' => { c[2] += 1; prev_kind = 3; }
                b' ' | b'\t' | b'\n' | b'\r' => { c[3] += 1; prev_kind = 0; }
                _ => { c[4] += 1; prev_kind = 0; }
            }
            i += 1;
        } else {
            let w = if b & 0xE0 == 0xC0 { 2 } else if b & 0xF0 == 0xE0 { 3 } else if b & 0xF8 == 0xF0 { 4 } else { 1 };
            let adv = w.min(bytes.len() - i);
            c[match adv { 2 => 5, 3 => 6, 4 => 7, _ => 4 }] += adv as u64;
            prev_kind = 0;
            i += adv;
        }
    }
    // Weighted integer sum in hundredths of a token (prose 0.25, high-entropy 0.55, digits 0.45, ws 0.20, punct 0.60, utf8 2/3/4B 0.45/0.55/0.65).
    let hundredths = c[0] * 25 + c[1] * 55 + c[2] * 45 + c[3] * 20 + c[4] * 60 + c[5] * 45 + c[6] * 55 + c[7] * 65;
    hundredths.div_ceil(100)
}

pub fn estimate_msg_tokens(msg: &Value) -> u64 {
    let mut tok = 12u64;
    if let Some(s) = msg["content"].as_str() { tok += estimate_str_tokens(s); }
    if let Some(calls) = msg["tool_calls"].as_array() {
        for c in calls {
            tok += 24 + estimate_str_tokens(c["name"].as_str().unwrap_or("")) + estimate_str_tokens(&c["arguments"].to_string());
        }
    }
    if let Some(imgs) = msg["images"].as_array() { tok += imgs.len() as u64 * 1024; }
    tok
}

pub fn estimate_history_tokens(history: &[Value]) -> u64 { history.iter().map(estimate_msg_tokens).sum() }

fn is_trusted_owner_prompt(msg: &Value) -> bool {
    if msg["role"].as_str() != Some("user") { return false; }
    if msg.get("observation").and_then(Value::as_bool) == Some(true) { return false; }
    if msg.get("event_ids").and_then(Value::as_array).is_some_and(|a| !a.is_empty()) { return false; }
    let Some(t) = msg["content"].as_str().map(str::trim_start) else { return false };
    !t.is_empty() && ![
        "[harness", "[Observed image(s):", "[Event (", "[External event",
        "[Scheduled task:", "[Decision answered", "[Handoff completed]", "[Subagent worker:", "[truncated:", "[note]",
    ].iter().any(|p| t.starts_with(p))
}

fn atomic_groups(history: &[Value]) -> Vec<(usize, usize)> {
    let (mut out, mut i) = (Vec::new(), 0usize);
    while i < history.len() {
        let start = i;
        i += 1;
        if history[start]["role"].as_str() == Some("assistant") && history[start]["tool_calls"].as_array().is_some_and(|a| !a.is_empty()) {
            while i < history.len() && history[i]["role"].as_str() == Some("tool") { i += 1; }
        }
        out.push((start, i));
    }
    out
}

fn compact_tool_content(raw: &str, max_bytes: usize, archive: &Path) -> String {
    if raw.len() <= max_bytes { return raw.to_owned(); }
    if max_bytes <= 256 {
        let exit_hint: Option<i64> = raw.strip_prefix("exit=").and_then(|s| s.split_whitespace().next()).and_then(|s| s.parse::<i64>().ok())
            .or_else(|| raw.lines().next().and_then(|l| serde_json::from_str::<Value>(l).ok()).and_then(|v| v.get("exit_code").and_then(Value::as_i64)))
            .or_else(|| raw.split("\"exit_code\":").nth(1).and_then(|s| s.split([',', '}']).next()).and_then(|s| s.trim().parse::<i64>().ok()));
        return json!({"exit_code": exit_hint, "output_archived": true, "archive": archive.display().to_string()}).to_string();
    }
    let half = (max_bytes.saturating_sub(140)) / 2;
    if half < 64 { return compact_tool_content(raw, 256, archive); }
    let head = &raw[..floor_char_boundary(raw, half)];
    let tail = &raw[ceil_char_boundary(raw, raw.len().saturating_sub(half))..];
    format!("{head}\n...[truncated {}B; archive: {}]...\n{tail}", raw.len().saturating_sub(head.len() + tail.len()), archive.display())
}

fn bound_message_content(msg: &mut Value, max_bytes: usize, archive: &Path) -> bool {
    let Some(s) = msg["content"].as_str() else { return false };
    let before = estimate_str_tokens(s);
    let cand = compact_tool_content(s, max_bytes, archive);
    if estimate_str_tokens(&cand) < before && cand.len() < s.len() {
        msg["content"] = json!(cand);
        return true;
    }
    false
}

fn score_bounded_msg(msg: &Value, orig_tok: u64, max_bytes: usize, archive: &Path) -> (u64, bool) {
    let Some(s) = msg["content"].as_str() else { return (orig_tok, false) };
    if s.len() <= max_bytes { return (orig_tok, false); }
    let before = estimate_str_tokens(s);
    let cand = compact_tool_content(s, max_bytes, archive);
    let after = estimate_str_tokens(&cand);
    if after < before && cand.len() < s.len() { (orig_tok.saturating_sub(before).saturating_add(after), true) } else { (orig_tok, false) }
}

/// MTR Core: coherent aggregate-aware transcript recovery with pinned owner objective,
/// bounded H_0 baseline, strict token-progress invariant, and lightweight plan-scoring minimax selector.
pub fn archive_and_trim_history(paths: &SessionPaths, history: &mut Vec<Value>, meter: &mut Meter, secret_map: &BTreeMap<String, String>) -> Result<bool> {
    archive_and_trim_history_mtr(paths, history, meter, secret_map, false, None)
}

pub fn archive_and_trim_history_mtr(
    paths: &SessionPaths, history: &mut Vec<Value>, meter: &mut Meter, secret_map: &BTreeMap<String, String>,
    force_baseline: bool, rejected_tok: Option<u64>,
) -> Result<bool> {
    archive_and_trim_history_mtr_with_redactor(paths, history, meter, &secrets::redactor_for_map(secret_map), force_baseline, rejected_tok)
}

pub fn archive_and_trim_history_mtr_with_redactor(
    paths: &SessionPaths, history: &mut Vec<Value>, meter: &mut Meter, redactor: &Arc<secrets::Redactor>,
    force_baseline: bool, rejected_tok: Option<u64>,
) -> Result<bool> {
    archive_and_trim_history_mtr_with_map(paths, history, meter, redactor, force_baseline, rejected_tok).map(|m| m.is_some())
}

pub fn archive_and_trim_history_mtr_with_map(
    paths: &SessionPaths, history: &mut Vec<Value>, meter: &mut Meter, redactor: &Arc<secrets::Redactor>,
    force_baseline: bool, rejected_tok: Option<u64>,
) -> Result<Option<Vec<Option<usize>>>> {
    redact_history_with_redactor(history, redactor);
    let msg_toks: Vec<u64> = history.iter().map(estimate_msg_tokens).collect();
    let cur_tok: u64 = msg_toks.iter().sum();
    let cap_tok = rejected_tok.map_or(cur_tok, |r| r.min(cur_tok));
    if history.is_empty() || cur_tok <= 64 { return Ok(None); }

    let archive = paths.session_dir.join(format!("history.archive.{}.json", now_ms()));
    let groups = atomic_groups(history);
    let active_owner = history.iter().rposition(is_trusted_owner_prompt);
    let last_grp = groups.last().copied().unwrap_or((0, history.len()));
    let mut pref_sums = vec![0u64; history.len() + 1];
    for (i, &t) in msg_toks.iter().enumerate() { pref_sums[i + 1] = pref_sums[i] + t; }

    type PrefixOut = (Vec<Value>, Vec<Option<usize>>, u64, Option<(usize, usize)>);
    let prefix_with_archive = |cut_idx: usize, obj_cap: Option<usize>| -> PrefixOut {
        let (mut c, mut src, mut pref_tok, mut pinned) = (Vec::new(), Vec::new(), 0u64, false);
        if let Some(oi) = active_owner.filter(|&i| i < cut_idx) {
            let mut obj = history[oi].clone();
            let untouched = obj_cap.is_none_or(|cap| !bound_message_content(&mut obj, cap, &archive));
            if oi == 0 && untouched { pref_tok = msg_toks[0]; }
            c.push(obj);
            src.push(Some(oi));
            pinned = true;
        }
        let dropped = cut_idx.saturating_sub(usize::from(pinned));
        let notice = (dropped > 0).then(|| {
            let ni = c.len();
            c.push(json!({"role": "user", "content": format!("[harness] context limit reached: archived {dropped} earlier messages to {} (inspect via bash if needed).", archive.display())}));
            src.push(None);
            (ni, dropped)
        });
        (c, src, pref_tok, notice)
    };
    let score_prefix = |cut_idx: usize| -> (u64, u64) {
        let (mut tok, mut pref_tok, mut pinned) = (0u64, 0u64, false);
        if let Some(oi) = active_owner.filter(|&i| i < cut_idx) {
            tok += msg_toks[oi];
            if oi == 0 { pref_tok = msg_toks[0]; }
            pinned = true;
        }
        let dropped = cut_idx.saturating_sub(usize::from(pinned));
        if dropped > 0 {
            let notice = format!("[harness] context limit reached: archived {dropped} earlier messages to {} (inspect via bash if needed).", archive.display());
            tok += 12 + estimate_str_tokens(&notice);
        }
        (tok, pref_tok)
    };

    #[derive(Clone, Copy)]
    enum TrimKind { Baseline, InPlaceTool(usize), SuffixGroups(usize), LastGroupRich }
    struct TrimPlan { kind: TrimKind, tokens: u64, prefix_tok: u64 }

    let base_obj_cap = if force_baseline { 4096 } else { 16_000 };
    let score_baseline = || -> (u64, u64) {
        let (mut tok, mut pref_tok, mut pinned) = (0u64, 0u64, false);
        if let Some(oi) = active_owner.filter(|&i| i < last_grp.0) {
            let (t, changed) = score_bounded_msg(&history[oi], msg_toks[oi], base_obj_cap, &archive);
            tok += t;
            if oi == 0 && !changed { pref_tok = msg_toks[0]; }
            pinned = true;
        }
        let dropped = last_grp.0.saturating_sub(usize::from(pinned));
        let notice_tok = if dropped > 0 {
            12 + estimate_str_tokens(&format!("[harness] context limit reached: archived {dropped} earlier messages to {} (inspect via bash if needed).", archive.display()))
        } else { 0 };
        tok += notice_tok;
        for idx in last_grp.0..last_grp.1 {
            let (m, is_obj) = (&history[idx], active_owner == Some(idx));
            let cap = if m["role"].as_str() == Some("tool") { Some(256) }
                else if force_baseline || (is_obj && m["content"].as_str().is_some_and(|s| s.len() > 16_000)) { Some(base_obj_cap) }
                else if !is_obj { Some(16_000) } else { None };
            tok += match cap { Some(c) => score_bounded_msg(m, msg_toks[idx], c, &archive).0, None => msg_toks[idx] };
        }
        if tok >= cap_tok && dropped > 0 {
            let fname = archive.file_name().and_then(|n| n.to_str()).unwrap_or("history.archive.json");
            let short_tok = 12 + estimate_str_tokens(&format!("[harness] archived {dropped} msgs ({fname})"));
            tok = tok.saturating_sub(notice_tok).saturating_add(short_tok);
        }
        if tok >= cap_tok {
            let mut stripped = if dropped > 0 {
                let fname = archive.file_name().and_then(|n| n.to_str()).unwrap_or("history.archive.json");
                12 + estimate_str_tokens(&format!("[harness] archived {dropped} msgs ({fname})"))
            } else { 0 };
            for idx in active_owner.filter(|&i| i < last_grp.0).into_iter().chain(last_grp.0..last_grp.1) {
                let img_tok = history[idx]["images"].as_array().map_or(0, Vec::len) as u64 * 1024;
                stripped += score_bounded_msg(&history[idx], msg_toks[idx].saturating_sub(img_tok), 1024, &archive).0;
            }
            tok = stripped;
            pref_tok = 0;
        }
        (tok, pref_tok)
    };
    let materialize_baseline = || -> (Vec<Value>, Vec<Option<usize>>) {
        let (mut h0, mut src, _, notice_meta) = prefix_with_archive(last_grp.0, Some(base_obj_cap));
        for (offset, msg) in history[last_grp.0..last_grp.1].iter().enumerate() {
            let old_i = last_grp.0 + offset;
            let (mut m, is_obj) = (msg.clone(), active_owner == Some(old_i));
            if m["role"].as_str() == Some("tool") { bound_message_content(&mut m, 256, &archive); }
            else if force_baseline || (is_obj && m["content"].as_str().is_some_and(|s| s.len() > 16_000)) { bound_message_content(&mut m, base_obj_cap, &archive); }
            else if !is_obj { bound_message_content(&mut m, 16_000, &archive); }
            h0.push(m);
            src.push(Some(old_i));
        }
        if estimate_history_tokens(&h0) >= cap_tok {
            if let Some((ni, dropped)) = notice_meta {
                let fname = archive.file_name().and_then(|n| n.to_str()).unwrap_or("history.archive.json");
                h0[ni] = json!({"role": "user", "content": format!("[harness] archived {dropped} msgs ({fname})")});
            }
        }
        if estimate_history_tokens(&h0) >= cap_tok {
            for m in &mut h0 {
                if let Some(obj) = m.as_object_mut() { obj.remove("images"); }
                bound_message_content(m, 1024, &archive);
            }
        }
        (h0, src)
    };
    let mut plans: Vec<TrimPlan> = Vec::new();
    let (h0_tok, h0_prefix) = score_baseline();
    if h0_tok < cap_tok { plans.push(TrimPlan { kind: TrimKind::Baseline, tokens: h0_tok, prefix_tok: h0_prefix }); }

    if !force_baseline {
        // Rung A: score in-place tool-cap compaction without cloning history.
        if active_owner.is_none_or(|oi| oi == 0) {
            for tool_cap in [256usize, 2048, 6144] {
                let (mut tok, mut first_mut) = (0u64, history.len());
                for (idx, m) in history.iter().enumerate() {
                    if m["role"].as_str() == Some("tool") {
                        let (t, changed) = score_bounded_msg(m, msg_toks[idx], tool_cap, &archive);
                        tok += t;
                        if changed { first_mut = first_mut.min(idx); }
                    } else { tok += msg_toks[idx]; }
                }
                if first_mut < history.len() && tok < cap_tok {
                    plans.push(TrimPlan { kind: TrimKind::InPlaceTool(tool_cap), tokens: tok, prefix_tok: pref_sums[first_mut] });
                }
            }
        }
        // Rung B: score recent atomic-group suffixes without cloning history.
        for keep_tok in [8_000u64, 20_000, 40_000] {
            if let Some(cut_grp) = find_group_cut(&groups, &pref_sums, keep_tok) {
                if groups[cut_grp].0 > 0 {
                    let (mut tok, pref_tok) = score_prefix(groups[cut_grp].0);
                    for (gi, &(gs, ge)) in groups.iter().enumerate().skip(cut_grp) {
                        for idx in gs..ge {
                            if gi + 1 < groups.len() && history[idx]["role"].as_str() == Some("tool") {
                                tok += score_bounded_msg(&history[idx], msg_toks[idx], 4096, &archive).0;
                            } else { tok += msg_toks[idx]; }
                        }
                    }
                    if tok < cap_tok { plans.push(TrimPlan { kind: TrimKind::SuffixGroups(cut_grp), tokens: tok, prefix_tok: pref_tok }); }
                }
            }
        }
        // Rung C: latest group with richer 4 KiB tool excerpts + active owner objective.
        if last_grp.0 > 0 {
            let (mut tok, pref_tok) = score_prefix(last_grp.0);
            for idx in last_grp.0..last_grp.1 {
                tok += if history[idx]["role"].as_str() == Some("tool") { score_bounded_msg(&history[idx], msg_toks[idx], 4096, &archive).0 } else { msg_toks[idx] };
            }
            if tok < cap_tok { plans.push(TrimPlan { kind: TrimKind::LastGroupRich, tokens: tok, prefix_tok: pref_tok }); }
        }
    }

    if plans.is_empty() { return Ok(None); }
    plans.sort_by(|a, b| a.tokens.cmp(&b.tokens).then_with(|| b.prefix_tok.cmp(&a.prefix_tok)));
    plans.dedup_by(|b, a| b.tokens == a.tokens);

    let chosen = if force_baseline || plans.len() == 1 { 0 } else {
        select_mtr_rung(&plans.iter().map(|p| (p.tokens, p.prefix_tok)).collect::<Vec<_>>())
    };
    let (next_history, src_map) = match plans[chosen].kind {
        TrimKind::Baseline => materialize_baseline(),
        TrimKind::InPlaceTool(tool_cap) => {
            let mut c = history.clone();
            for m in &mut c { if m["role"].as_str() == Some("tool") { bound_message_content(m, tool_cap, &archive); } }
            let src = (0..c.len()).map(Some).collect();
            (c, src)
        }
        TrimKind::SuffixGroups(cut_grp) => {
            let (mut c, mut src, _, _) = prefix_with_archive(groups[cut_grp].0, None);
            for (gi, &(gs, ge)) in groups.iter().enumerate().skip(cut_grp) {
                for (off, m) in history[gs..ge].iter().enumerate() {
                    let mut mc = m.clone();
                    if gi + 1 < groups.len() && mc["role"].as_str() == Some("tool") { bound_message_content(&mut mc, 4096, &archive); }
                    c.push(mc);
                    src.push(Some(gs + off));
                }
            }
            (c, src)
        }
        TrimKind::LastGroupRich => {
            let (mut c, mut src, _, _) = prefix_with_archive(last_grp.0, None);
            for (off, m) in history[last_grp.0..last_grp.1].iter().enumerate() {
                let mut mc = m.clone();
                if mc["role"].as_str() == Some("tool") { bound_message_content(&mut mc, 4096, &archive); }
                c.push(mc);
                src.push(Some(last_grp.0 + off));
            }
            (c, src)
        }
    };
    write_json(&archive, history, false)?;
    *history = next_history;
    meter.compactions = meter.compactions.saturating_add(1);
    Ok(Some(src_map))
}

/// Repaired deterministic minimax selector (Theorem 2.1): includes rung 0 (R_0 = V),
/// uses pruned feasible rungs only, breaks ties by longest untouched KV prefix.
fn select_mtr_rung(rungs: &[(u64, u64)]) -> usize {
    let base_tok = rungs[0].0;
    let utils: Vec<u64> = rungs.iter().map(|&(t, _)| t.saturating_sub(base_tok)).collect();
    let v_max = *utils.last().unwrap_or(&0);
    if v_max == 0 { return 0; }
    let (mut best_i, mut best_r, mut best_pref) = (0usize, v_max, rungs[0].1);
    for i in 1..rungs.len() {
        let r_i = v_max.saturating_sub(utils[i]).max(utils[i - 1].saturating_add(utils[i] / 2));
        if r_i < best_r || (r_i == best_r && rungs[i].1 > best_pref) {
            best_i = i; best_r = r_i; best_pref = rungs[i].1;
        }
    }
    best_i
}

fn find_group_cut(groups: &[(usize, usize)], pref_sums: &[u64], keep_tok: u64) -> Option<usize> {
    if groups.len() < 2 { return None; }
    let total = *pref_sums.last()?;
    (1..groups.len()).rev().find(|&gi| total.saturating_sub(pref_sums[groups[gi].0]) >= keep_tok)
}

// ---- Idle & manual autonomous consolidation ----

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ConsolidateState { #[serde(default)] cursors: BTreeMap<String, u64>, #[serde(default)] backoff: BTreeMap<String, (u32, u64)> }

fn load_state(state_dir: &Path) -> ConsolidateState {
    let Some(val) = fs::read_to_string(state_dir.join("memory-state.json")).ok().and_then(|s| serde_json::from_str::<Value>(&s).ok()) else { return ConsolidateState::default(); };
    if val.get("cursors").is_some() { serde_json::from_value(val).unwrap_or_default() }
    else { ConsolidateState { cursors: serde_json::from_value(val).unwrap_or_default(), backoff: BTreeMap::new() } }
}

fn state_lock() -> &'static Mutex<()> { static L: OnceLock<Mutex<()>> = OnceLock::new(); L.get_or_init(|| Mutex::new(())) }

fn update_state(state_dir: &Path, f: impl FnOnce(&mut ConsolidateState) -> bool) -> Result<()> {
    let _g = state_lock().lock().unwrap();
    let mut st = load_state(state_dir);
    if f(&mut st) { write_json(&state_dir.join("memory-state.json"), &st, false)?; }
    Ok(())
}

pub fn clear_session_cursor(state_dir: &Path, session_id: &str) {
    let _ = update_state(state_dir, |st| st.cursors.remove(session_id).is_some() | st.backoff.remove(session_id).is_some());
}

pub fn find_eligible_sessions(state_dir: &Path, active: &[String], idle_s: u64, min_turns: u64, current_ms: u64) -> Vec<String> {
    let busy: HashSet<&str> = active.iter().map(String::as_str).collect();
    let state = load_state(state_dir);
    list_sessions(state_dir).unwrap_or_default().into_iter().filter(|sid| {
        if busy.contains(sid.as_str()) { return false; }
        if idle_s > 0 && state.backoff.get(sid).is_some_and(|&(_, next_ms)| current_ms < next_ms) { return false; }
        let p = SessionPaths::from_root(state_dir, sid);
        if idle_s > 0 {
            let mtime = fs::metadata(&p.history).and_then(|m| m.modified()).ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(current_ms, |d| d.as_millis() as u64);
            if current_ms.saturating_sub(mtime) < idle_s * 1000 { return false; }
        }
        let turns = p.load_meter().turns;
        turns > 0 && turns >= state.cursors.get(sid).copied().unwrap_or(0).saturating_add(min_turns)
    }).collect()
}

pub fn consolidate(state_dir: &Path, base_provider: &ProviderConfig, base_options: &AgentOptions, requested: Option<&str>, active: &[String], trigger: &str, shared: Option<&Shared>) -> Result<String> {
    let cap = env_parse("YOHAKU_CONSOLIDATE_MAX_ROUNDS", 50usize).clamp(1, 1000);
    consolidate_with_max_rounds(state_dir, base_provider, base_options, requested, active, trigger, shared, cap)
}

#[allow(clippy::too_many_arguments)]
fn consolidate_with_max_rounds(state_dir: &Path, base_provider: &ProviderConfig, base_options: &AgentOptions, requested: Option<&str>, active: &[String], trigger: &str, shared: Option<&Shared>, max_rounds: usize) -> Result<String> {
    let targets = if let Some(raw) = requested.map(str::trim).filter(|s| !s.is_empty()) {
        let sid = sanitize_session_id(raw);
        ensure!(!active.iter().any(|a| a == &sid), "session '{sid}' is currently active");
        ensure!(SessionPaths::from_root(state_dir, &sid).history.is_file(), "session '{sid}' not found");
        vec![sid]
    } else if trigger == "idle" {
        find_eligible_sessions(state_dir, active, env_parse("YOHAKU_CONSOLIDATE_IDLE_S", 1200), env_parse("YOHAKU_CONSOLIDATE_MIN_TURNS", 2), now_ms())
    } else {
        find_eligible_sessions(state_dir, active, 0, 1, now_ms())
    };
    let mut ready_targets = Vec::with_capacity(targets.len());
    for sid in targets {
        let p = SessionPaths::from_root(state_dir, &sid);
        if p.rewind_journal_path().is_file() {
            let lock_arc = shared.map(|s| s.session_lock(&sid));
            let _guard = lock_arc.as_ref().map(|m| m.lock().unwrap());
            let Ok(_proc_lock) = crate::control::acquire_session_lock(&p, 0) else { continue; };
            if crate::control::recover_pending_rewind(&p).is_err() { continue; }
        }
        ready_targets.push(sid);
    }
    let targets = ready_targets;
    if targets.is_empty() { return Ok("Nothing new to consolidate.".into()); }

    // Capture pre-review turn counts & conversation IDs so concurrent resets/turns are never overwritten.
    let pre_turns: Vec<(String, u64, String)> = targets.iter().map(|s| {
        let p = SessionPaths::from_root(state_dir, s);
        (s.clone(), p.load_meter().turns.max(1), p.conversation_id())
    }).collect();
    let ctx_win = base_provider.context_window.unwrap_or_else(|| context_window_for_model(&base_provider.model));
    let mut provider = base_provider.clone();
    if let Some(m) = env_str("YOHAKU_MEMORY_MODEL") { provider.model = m; }
    let mut opts = base_options.clone();
    opts.max_rounds = max_rounds.clamp(1, 1000);
    opts.checkpoint_rounds = 0;

    let worker = SessionPaths::from_root(state_dir, CONSOLIDATOR_SESSION);
    worker.ensure_dirs()?;
    worker.reset()?;

    let mut staged_prunes: Vec<(String, PathBuf, u64, usize)> = Vec::new();
    let mut lines = Vec::with_capacity(targets.len());
    for sid in &targets {
        let p = SessionPaths::from_root(state_dir, sid);
        let m = p.load_meter();
        let raw = fs::read(&p.history).unwrap_or_default();
        if !raw.is_empty() && (m.last_context_tokens >= ctx_win * 60 / 100 || raw.len() > 250_000) {
            let staged = worker.workspace.join(format!("prune-{sid}.json"));
            write_atomic(&staged, &raw, false)?;
            lines.push(format!("- `{sid}`: history=`{}` memory=`{}` (ctx={}k/{}k, {}KB; optional prune copy: `{}`)", p.history.display(), p.memory.display(), m.last_context_tokens / 1000, ctx_win / 1000, raw.len() / 1024, staged.display()));
            staged_prunes.push((sid.clone(), staged, fnv1a_64(&raw), raw.len()));
        } else {
            lines.push(format!("- `{sid}`: history=`{}` memory=`{}`", p.history.display(), p.memory.display()));
        }
    }
    let prune_note = if staged_prunes.is_empty() { "" } else {
        " For high-context sessions with a `prune-<sid>.json` copy, after saving durable notes you may prune or condense stale completed tool outputs in that copy (keep recent turns and valid role/tool_calls pairing) to free context."
    };
    let prompt = format!(
        "[Background memory consolidation ({trigger})]\nReview:\n{}\n\n\
         Extract durable preferences, corrections, facts, or recurring workflows via bash. \
         Keep `$YOHAKU_GLOBAL_MEMORY` a concise index (<4 KB), put deeper notes in `$YOHAKU_MEMORY_DIR`, \
         anchor re-condensed facts to original archive/run paths (depth-1 witnesses to prevent multi-hop drift), \
         and create/patch playbooks in `$YOHAKU_SKILLS`.{prune_note} Never store secrets. Reply in 1–3 plain lines.",
        lines.join("\n")
    );

    let abort = |staged_prunes: &[(String, PathBuf, u64, usize)]| {
        for (_, staged, _, _) in staged_prunes { let _ = fs::remove_file(staged); }
        if trigger != "idle" { return; }
        let now = now_ms();
        let _ = update_state(state_dir, |st| {
            for (sid, _, _) in &pre_turns {
                let count = st.backoff.get(sid).map_or(0, |&(c, _)| c).saturating_add(1);
                st.backoff.insert(sid.clone(), (count, now.saturating_add(((120u64 << count.min(5)).min(3600)) * 1000)));
            }
            true
        });
    };

    let out = match agent::run_turn(&ModelClient::new(provider)?, &worker, &opts, &prompt, &[], &Arc::new(AtomicBool::new(false)), |_| {}) {
        Ok(o) if !o.cancelled && o.stopped_reason.is_none() => o,
        Ok(o) => { abort(&staged_prunes); anyhow::bail!("memory consolidation incomplete ({}): {}", o.stopped_reason.as_deref().unwrap_or("cancelled"), o.reply); }
        Err(err) => { abort(&staged_prunes); return Err(err); }
    };
    let (_, redactor) = secrets::resolve_with_redactor(state_dir);
    for (sid, staged, before_hash, before_bytes) in staged_prunes {
        let new_raw = fs::read(&staged).ok();
        let _ = fs::remove_file(&staged);
        let Some(new_raw) = new_raw.filter(|b| fnv1a_64(b) != before_hash) else { continue };
        let Ok(mut msgs) = serde_json::from_slice::<Vec<Value>>(&new_raw) else { continue };
        if msgs.is_empty() || !msgs.iter().all(|m| m.is_object() && m["role"].as_str().is_some()) { continue; }
        let valid_ids: HashSet<String> = msgs.iter().filter(|m| m["role"].as_str() == Some("assistant"))
            .flat_map(|m| m["tool_calls"].as_array().into_iter().flatten()).filter_map(|c| c["id"].as_str().map(str::to_owned)).collect();
        msgs.retain(|m| m["role"].as_str() != Some("tool") || m["tool_call_id"].as_str().is_some_and(|id| valid_ids.contains(id)));
        let mut msgs = agent::repair_orphaned_tool_calls(msgs);
        redact_history_with_redactor(&mut msgs, &redactor);
        let Ok(pruned_bytes) = serde_json::to_vec_pretty(&msgs) else { continue };

        let lock_arc = shared.map(|s| s.session_lock(&sid));
        let _guard = lock_arc.as_ref().map(|m| m.lock().unwrap());
        let p = SessionPaths::from_root(state_dir, &sid);
        let Ok(_proc_lock) = crate::control::acquire_session_lock(&p, 0) else { continue };
        if crate::control::recover_pending_rewind(&p).is_err() { continue; }
        let Ok(cur_raw) = fs::read(&p.history) else { continue };
        if fnv1a_64(&cur_raw) != before_hash { continue; }
        let archive = p.session_dir.join(format!("history.archive.{}.json", now_ms()));
        if let Ok(mut orig) = serde_json::from_slice::<Vec<Value>>(&cur_raw) {
            redact_history_with_redactor(&mut orig, &redactor);
            let _ = write_json(&archive, &orig, false).or_else(|_| write_atomic(&archive, &cur_raw, false));
        }
        write_atomic(&p.history, &pruned_bytes, false)?;
        let mut meter = p.load_meter();
        meter.context_edits = meter.context_edits.saturating_add(1);
        if meter.last_context_tokens > 0 && before_bytes > 0 {
            meter.last_context_tokens = ((meter.last_context_tokens as f64) * (pruned_bytes.len() as f64 / before_bytes as f64).min(1.0)).round() as u64;
        }
        p.save_meter(&meter)?;
    }

    update_state(state_dir, |st| {
        for (sid, turns, conv_id) in pre_turns {
            if SessionPaths::from_root(state_dir, &sid).conversation_id() != conv_id { continue; }
            st.cursors.insert(sid.clone(), turns); st.backoff.remove(&sid);
        }
        true
    })?;
    Ok(out.reply)
}

pub fn run_idle_ticker(state_dir: &Path, shared: &Shared) {
    let poll_ms = env_parse("YOHAKU_CONSOLIDATE_POLL_MS", 60_000u64).clamp(200, 300_000);
    loop {
        thread::sleep(Duration::from_millis(poll_ms));
        if matches!(env_str("YOHAKU_AUTO_CONSOLIDATE").as_deref().map(str::to_ascii_lowercase).as_deref(), Some("0" | "false" | "off" | "no")) { continue; }
        let Ok(_g) = shared.consolidate_lock.try_lock() else { continue };
        if let Err(e) = consolidate(state_dir, &shared.provider, &shared.options, None, &shared.active_sessions(), "idle", Some(shared)) {
            eprintln!("memory consolidation error: {e:#}");
        }
    }
}

pub fn format_memory_overview(state_dir: &Path, session_id: &str) -> String {
    let p = SessionPaths::from_root(state_dir, session_id);
    let secs = secrets::resolve_all(state_dir);
    let (global, sess) = (load_bounded_memory(&p.global_memory, 1500, &secs), load_bounded_memory(&p.memory, 1500, &secs));
    let (files, omitted) = list_memory_files(state_dir, 20);
    let file_block = if files.is_empty() { "_none yet_".into() } else {
        let mut s = files.iter().map(|f| format!("- `{f}`")).collect::<Vec<_>>().join("\n");
        if omitted > 0 { s.push_str(&format!("\n- _+{omitted} more_")); }
        s
    };
    format!(
        "**Global memory** (`memory.md`)\n{}\n\n**Session memory** (`{}`)\n{}\n\n**Memory files** (`memory/`)\n{file_block}",
        if global.is_empty() { "_empty_" } else { &global }, p.session_id, if sess.is_empty() { "_empty_" } else { &sess }
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::TempDir;

    #[test]
    fn infers_context_windows_and_respects_override() {
        assert_eq!(context_window_for_model_with_override("test-model", None), 200_000);
        assert_eq!(context_window_for_model_with_override("test-model", Some("64000")), 64_000);
        assert_eq!(context_window_for_model_with_override("test-model", Some("1048576")), 1_048_576);
        assert_eq!(context_window_for_model_with_override("test-model", Some("100")), 200_000);
        assert_eq!(context_window_for_model_with_override("test-model", Some("abc")), 200_000);
    }

    #[test]
    fn bounds_and_redacts_memory_and_lists_nested_files() {
        let dir = TempDir::new("yh-mem");
        let paths = SessionPaths::from_root(&dir, "s1");
        paths.ensure_dirs().unwrap();
        let secs = BTreeMap::from([("API".into(), "TopSecretToken#99".into())]);
        fs::write(&paths.global_memory, format!("Remember TopSecretToken#99\n{}", "line of notes\n".repeat(400))).unwrap();
        let loaded = load_bounded_memory(&paths.global_memory, 512, &secs);
        assert!(!loaded.contains("TopSecretToken#99") && loaded.contains("[REDACTED]") && loaded.contains("[truncated:"));

        fs::create_dir_all(paths.memory_dir.join("journal")).unwrap();
        fs::write(paths.memory_dir.join("projects.md"), "yohaku").unwrap();
        fs::write(paths.memory_dir.join("journal/2026-12.md"), "entry").unwrap();
        fs::write(paths.memory_dir.join(".hidden"), "ignore").unwrap();
        assert_eq!(list_memory_files(&dir, 10), (vec!["journal/2026-12.md".into(), "projects.md".into()], 0));
    }

    #[test]
    fn archive_and_trim_preserves_raw_history_and_tool_pairs() {
        let dir = TempDir::new("yh-trim");
        let paths = SessionPaths::from_root(&dir, "long");
        paths.ensure_dirs().unwrap();
        let mut history = vec![
            json!({"role": "user", "content": "x".repeat(45_000)}),
            json!({"role": "assistant", "content": "", "tool_calls": [{"id": "c1", "name": "bash", "arguments": {"command": "ls"}}]}),
            json!({"role": "tool", "tool_call_id": "c1", "content": "y".repeat(45_000)}),
            json!({"role": "assistant", "content": "done step 1"}),
            json!({"role": "user", "content": "now step 2"}),
            json!({"role": "assistant", "content": "working on step 2"}),
        ];
        let mut meter = Meter::default();
        assert!(archive_and_trim_history(&paths, &mut history, &mut meter, &BTreeMap::new()).unwrap());
        assert_eq!(meter.compactions, 1);
        assert!(history[0]["content"].as_str().unwrap().contains("history.archive.") && history[1]["role"].as_str() != Some("tool"));
        assert_eq!(fs::read_dir(&paths.session_dir).unwrap().filter_map(Result::ok).filter(|e| e.file_name().to_string_lossy().starts_with("history.archive.")).count(), 1);

        let mut short = vec![json!({"role": "user", "content": "z".repeat(60_000)})];
        assert!(archive_and_trim_history(&paths, &mut short, &mut meter, &BTreeMap::new()).unwrap());
        assert!(short[0]["content"].as_str().unwrap().len() < 35_000 && short[0]["content"].as_str().unwrap().contains("archive:"));

        // Wave 2 MTR regression 1: 8x24KiB aggregate parallel tool overflow must recover cleanly & keep pairing!
        let calls: Vec<Value> = (0..8).map(|i| json!({"id": format!("c{i}"), "name": "bash", "arguments": {"command": "echo x"}})).collect();
        let mut agg = vec![
            json!({"role": "user", "content": "Investigate 8 logs"}),
            json!({"role": "assistant", "content": "", "tool_calls": calls}),
        ];
        for i in 0..8 { agg.push(json!({"role": "tool", "tool_call_id": format!("c{i}"), "content": "L".repeat(24_576)})); }
        let agg_before = estimate_history_tokens(&agg);
        assert!(archive_and_trim_history(&paths, &mut agg, &mut meter, &BTreeMap::new()).unwrap());
        assert!(estimate_history_tokens(&agg) < agg_before && agg.len() == 10 && agg[0]["content"] == "Investigate 8 logs");

        // Wave 2 MTR regression 2: 32,001 B message must strictly shrink (never enlarge!)
        let mut edge = vec![json!({"role": "user", "content": "a".repeat(32_001)})];
        let edge_before = estimate_history_tokens(&edge);
        assert!(archive_and_trim_history(&paths, &mut edge, &mut meter, &BTreeMap::new()).unwrap());
        assert!(edge[0]["content"].as_str().unwrap().len() < 32_001 && estimate_history_tokens(&edge) < edge_before);

        // Wave 2 MTR regression 3: Long single turn must pin the only user objective!
        let mut single_turn = vec![
            json!({"role": "user", "content": "PINNED_USER_OBJECTIVE"}),
            json!({"role": "assistant", "content": "", "tool_calls": [{"id": "a1", "name": "bash", "arguments": {"command": "ls"}}]}),
            json!({"role": "tool", "tool_call_id": "a1", "content": "p".repeat(30_000)}),
            json!({"role": "assistant", "content": "", "tool_calls": [{"id": "a2", "name": "bash", "arguments": {"command": "ls"}}]}),
            json!({"role": "tool", "tool_call_id": "a2", "content": "q".repeat(30_000)}),
        ];
        assert!(archive_and_trim_history(&paths, &mut single_turn, &mut meter, &BTreeMap::new()).unwrap());
        assert!(single_turn.iter().any(|m| m["content"].as_str() == Some("PINNED_USER_OBJECTIVE")), "objective must survive trim");

        // Wave 1 & P1 #10 regressions: fake data:image/ prefix must be redacted, protocol tool_call IDs must stay intact,
        // and observations/external events must NOT displace the trusted owner objective!
        let mut secs = BTreeMap::new();
        secs.insert("K".into(), "TopSecretVal99".into());
        secs.insert("ID".into(), "call_secret_id".into());
        let mut fake_img = vec![
            json!({"role": "user", "content": "data:image/png;base64,TopSecretVal99"}),
            json!({"role": "assistant", "content": "using TopSecretVal99", "tool_calls": [{"id": "call_secret_id", "name": "bash", "arguments": {"command": "echo TopSecretVal99", "images": ["TopSecretVal99"]}}]}),
            json!({"role": "tool", "tool_call_id": "call_secret_id", "content": "ok TopSecretVal99"}),
        ];
        redact_history_value(&mut fake_img, &secs);
        assert!(!fake_img[0]["content"].as_str().unwrap().contains("TopSecretVal99"));
        assert_eq!(fake_img[1]["tool_calls"][0]["id"], "call_secret_id", "protocol tool call ID must remain consistent");
        assert_eq!(fake_img[2]["tool_call_id"], "call_secret_id");
        assert!(!fake_img[1]["tool_calls"][0]["arguments"]["images"][0].as_str().unwrap().contains("TopSecretVal99"));

        // Regression P1 #6: observation with custom note must NOT replace pinned owner objective
        let mut obs_hist = vec![
            json!({"role": "user", "content": "REAL_OWNER_GOAL"}),
            json!({"role": "assistant", "content": "", "tool_calls": [{"id": "o1", "name": "bash", "arguments": {"command": "ls"}}]}),
            json!({"role": "tool", "tool_call_id": "o1", "content": "p".repeat(30_000)}),
            json!({"role": "user", "content": "custom screenshot note", "observation": true, "images": ["a.png"]}),
            json!({"role": "assistant", "content": "", "tool_calls": [{"id": "o2", "name": "bash", "arguments": {"command": "ls"}}]}),
            json!({"role": "tool", "tool_call_id": "o2", "content": "q".repeat(30_000)}),
        ];
        assert!(archive_and_trim_history(&paths, &mut obs_hist, &mut meter, &BTreeMap::new()).unwrap());
        assert!(obs_hist.iter().any(|m| m["content"].as_str() == Some("REAL_OWNER_GOAL")), "observation must not displace owner objective");

        // Regression P2 #3: compact stub emits valid JSON with null exit_code & escaped backslashes
        let stub = compact_tool_content(&"x".repeat(500), 256, Path::new(r"C:\tmp\archive.json"));
        let parsed: Value = serde_json::from_str(&stub).expect("compact stub must be valid JSON");
        assert!(parsed["exit_code"].is_null() && parsed["output_archived"] == true);
    }

    #[test]
    fn idle_eligibility_respects_active_turns_and_idle_time() {
        let dir = TempDir::new("yh-elig");
        for (name, turns) in [("idle-ready", 3), ("too-few", 1), ("active-now", 5)] {
            let p = SessionPaths::from_root(&dir, name);
            p.ensure_dirs().unwrap();
            p.save_history(&[json!({"role": "user", "content": "hi"})]).unwrap();
            p.save_meter(&Meter { turns, ..Meter::default() }).unwrap();
        }
        assert_eq!(find_eligible_sessions(&dir, &["active-now".into()], 1200, 2, now_ms() + 3_600_000), vec!["idle-ready"]);
    }

    #[test]
    fn interrupted_consolidation_preserves_cursors_discards_prunes_and_sets_backoff() {
        use crate::test_util::{mock_provider, spawn_mock_http};
        use std::sync::atomic::Ordering;

        let dir = TempDir::new("yh-cons-int");
        let target = SessionPaths::from_root(&dir, "heavy");
        target.ensure_dirs().unwrap();
        let big_hist = vec![json!({"role": "user", "content": "x".repeat(260_000)})];
        target.save_history(&big_hist).unwrap();
        let orig_raw = fs::read(&target.history).unwrap();
        target.save_meter(&Meter { turns: 4, ..Meter::default() }).unwrap();
        update_state(&dir, |st| { st.cursors.insert("heavy".into(), 2); true }).unwrap();

        let staged_path = SessionPaths::from_root(&dir, CONSOLIDATOR_SESSION).workspace.join("prune-heavy.json");
        let saw_edit = Arc::new(AtomicBool::new(false));
        let se = saw_edit.clone();
        let sp = staged_path.clone();
        let cmd = if cfg!(windows) {
            r#"Set-Content -Path prune-heavy.json -Value '[{"role":"user","content":"pruned"}]'"#
        } else {
            r#"printf '[{"role":"user","content":"pruned"}]' > prune-heavy.json"#
        }.to_owned();
        let url = spawn_mock_http(move |step, _| {
            if step == 0 {
                (200, json!({"choices": [{"message": {"role": "assistant", "content": null, "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "bash", "arguments": json!({"command": cmd}).to_string()}}]}}], "usage": {"prompt_tokens": 10, "completion_tokens": 5}}))
            } else {
                if fs::read_to_string(&sp).is_ok_and(|s| s.contains("\"pruned\"")) { se.store(true, Ordering::SeqCst); }
                (200, json!({"choices": [{"message": {"role": "assistant", "content": "Only staged partial prune; more work left."}}], "usage": {"prompt_tokens": 10, "completion_tokens": 5}}))
            }
        });
        let err = consolidate_with_max_rounds(&dir, &mock_provider(url, "mock"), &AgentOptions::default(), Some("heavy"), &[], "idle", None, 1).unwrap_err();
        assert!(saw_edit.load(Ordering::SeqCst), "test must prove staged prune file was actually edited before abort");
        assert!(format!("{err:#}").contains("max_rounds") && format!("{err:#}").contains("Only staged partial prune"));
        assert_eq!(fs::read(&target.history).unwrap(), orig_raw, "interrupted consolidation must not apply staged prune");
        assert!(!staged_path.exists(), "staged prune temp file must be cleaned up");
        let st = load_state(&dir);
        assert_eq!(st.cursors.get("heavy").copied(), Some(2), "existing cursor must stay unchanged on incomplete consolidation");
        assert!(st.backoff.contains_key("heavy"), "idle backoff must be recorded on incomplete consolidation");

        // Manual trigger incomplete consolidation must fail WITHOUT adding idle backoff.
        let dir2 = TempDir::new("yh-cons-man");
        let t2 = SessionPaths::from_root(&dir2, "man");
        t2.ensure_dirs().unwrap();
        t2.save_history(&[json!({"role": "user", "content": "hi"})]).unwrap();
        t2.save_meter(&Meter { turns: 2, ..Meter::default() }).unwrap();
        let url_trunc = spawn_mock_http(|_, _| {
            (200, json!({"choices": [{"message": {"role": "assistant", "content": "cut"}, "finish_reason": "length"}], "usage": {"prompt_tokens": 10, "completion_tokens": 5}}))
        });
        let err2 = consolidate_with_max_rounds(&dir2, &mock_provider(url_trunc, "mock"), &AgentOptions::default(), Some("man"), &[], "manual", None, 10).unwrap_err();
        assert!(format!("{err2:#}").contains("truncated"));
        let st2 = load_state(&dir2);
        assert!(!st2.cursors.contains_key("man") && !st2.backoff.contains_key("man"));
    }
}
