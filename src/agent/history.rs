use crate::{bash, memory, model::{self, Protocol}, secrets, session::{now_ms, read_json, write_atomic, write_json, Meter, SessionPaths}};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::{collections::{HashMap, HashSet}, fs, path::{Path, PathBuf}, sync::Arc};

pub fn repair_orphaned_tool_calls(history: Vec<Value>) -> Vec<Value> { repair_orphaned_tool_calls_inner(None, None, history) }
#[cfg(test)]
pub fn repair_orphaned_tool_calls_with_runs(paths: &SessionPaths, history: Vec<Value>) -> Vec<Value> { repair_orphaned_tool_calls_inner(Some(paths), None, history) }
pub(super) fn repair_orphaned_tool_calls_for_turn(paths: &SessionPaths, turn_round: Option<(&str, usize)>, history: Vec<Value>) -> Vec<Value> { repair_orphaned_tool_calls_inner(Some(paths), turn_round, history) }

fn repair_orphaned_tool_calls_inner(paths: Option<&SessionPaths>, turn_round: Option<(&str, usize)>, history: Vec<Value>) -> Vec<Value> {
    let last_asst = history.iter().rposition(|m| m["role"].as_str() == Some("assistant"));
    let (mut repaired, mut iter) = (Vec::with_capacity(history.len()), history.into_iter().enumerate().peekable());
    while let Some((i, msg)) = iter.next() {
        if msg["role"].as_str() != Some("assistant") { repaired.push(msg); continue; }
        let call_ids: Vec<(usize, String)> = msg["tool_calls"].as_array().into_iter().flatten().enumerate().filter_map(|(idx, c)| c["id"].as_str().map(|s| (idx, s.to_owned()))).collect();
        repaired.push(msg);
        let mut answered = HashSet::new();
        while iter.peek().is_some_and(|(_, m)| m["role"].as_str() == Some("tool")) {
            let (_, tm) = iter.next().unwrap();
            if let Some(id) = tm["tool_call_id"].as_str() { answered.insert(id.to_owned()); }
            repaired.push(tm);
        }
        for (idx, id) in call_ids.into_iter().filter(|(_, id)| !answered.contains(id)) {
            let scope = turn_round.map(|(t, r)| format!("{t}-r{r}-i{idx}"));
            let content = (last_asst == Some(i) || turn_round.is_none())
                .then(|| paths.and_then(|p| recover_call_receipt(p, scope.as_deref(), &id))).flatten()
                .unwrap_or_else(|| "{\"error\":\"interrupted before tool completed (uncertain side effects; inspect workspace before retrying)\"}".into());
            repaired.push(json!({"role": "tool", "tool_call_id": id, "content": content}));
        }
    }
    repaired
}

fn recover_call_receipt(paths: &SessionPaths, exec_scope: Option<&str>, call_id: &str) -> Option<String> {
    let dir = bash::run_dir_for_turn(paths, exec_scope, call_id);
    let meta: Value = read_json(&dir.join("meta.json"))?;
    if meta["call_id"].as_str() != Some(call_id) || meta["turn_id"].as_str() != exec_scope { return None; }
    meta.get("completed_at_ms")?.as_u64()?;
    let read_head = |name: &str| {
        use std::io::Read;
        let path = dir.join(name);
        let f = fs::File::open(&path).ok()?;
        let mut buf = Vec::with_capacity(4097);
        f.take(4097).read_to_end(&mut buf).ok()?;
        let truncated = buf.len() > 4096;
        if truncated { buf.truncate(4096); }
        let s = String::from_utf8_lossy(&buf);
        Some(if truncated { format!("{s}... [see {}]", path.display()) } else { s.into_owned() })
    };
    let output = match (read_head("stdout").unwrap_or_default(), read_head("stderr").unwrap_or_default()) {
        (o, e) if !o.is_empty() && !e.is_empty() => format!("{o}\n[stderr]\n{e}"),
        (_, e) if !e.is_empty() => format!("[stderr]\n{e}"),
        (o, _) => o,
    };
    Some(json!({"recovered_from_run": true, "exit_code": meta["exit_code"], "timed_out": meta["timed_out"], "cancelled": meta["cancelled"], "duration_ms": meta["duration_ms"], "output": output, "stdout_path": meta["stdout_path"], "stderr_path": meta["stderr_path"]}).to_string())
}

pub(super) type ReasoningEntry = Arc<(Protocol, String, Vec<Value>)>;
/// Keyed by `(history_index, canonical_assistant_fingerprint)` so reused provider `call_0` IDs
/// across rounds never clobber earlier reasoning or mutate the serialized KV prefix, and edits
/// to assistant text or tool arguments invalidate stale attachments.
pub(super) type ReasoningMap = HashMap<(usize, u64), ReasoningEntry>;

pub(super) fn assistant_calls_fingerprint(msg: &Value) -> Option<u64> {
    if msg["role"].as_str() != Some("assistant") { return None; }
    let calls = msg["tool_calls"].as_array().filter(|a| !a.is_empty())?;
    let mut sig = String::new();
    sig.push_str(msg["content"].as_str().unwrap_or(""));
    sig.push('\x1f');
    for c in calls {
        sig.push_str(c["id"].as_str().unwrap_or(""));
        sig.push('\0');
        sig.push_str(c["name"].as_str().unwrap_or(""));
        sig.push('\0');
        sig.push_str(&c["arguments"].to_string());
        sig.push('\n');
    }
    Some(memory::fnv1a_64(sig.as_bytes()))
}

pub(super) fn attach_in_turn_reasoning(history: &[Value], reasoning: &ReasoningMap, active_proto: Protocol, active_model: &str) -> Option<Vec<Value>> {
    if reasoning.is_empty() { return None; }
    let mut out = history.to_vec();
    let mut attached = false;
    for (idx, msg) in out.iter_mut().enumerate() {
        let Some(fp) = assistant_calls_fingerprint(msg) else { continue };
        if let Some(entry) = reasoning.get(&(idx, fp)) {
            let (p, m, blocks) = entry.as_ref();
            if *p == active_proto && m == active_model {
                if let Some(obj) = msg.as_object_mut() {
                    obj.insert("reasoning".into(), Value::Array(blocks.clone()));
                    attached = true;
                }
            }
        }
    }
    attached.then_some(out)
}

pub(super) fn walk_reasoning(blk: &Value, visit: &mut impl FnMut(&str, bool)) {
    if let Some(s) = blk["reasoning_content"].as_str().filter(|s| !s.is_empty()).or_else(|| blk["thinking"].as_str().filter(|s| !s.is_empty())) { visit(s, false); }
    if let Some(enc) = blk["encrypted_content"].as_str() { visit(enc, true); }
    for part in blk["summary"].as_array().into_iter().flatten() { if let Some(t) = part["text"].as_str().filter(|s| !s.is_empty()) { visit(t, false); } }
    for d in blk["reasoning_details"].as_array().into_iter().flatten() {
        if let Some(t) = d["text"].as_str().filter(|s| !s.is_empty()).or_else(|| d["summary"].as_str().filter(|s| !s.is_empty())) { visit(t, false); }
        if let Some(enc) = d["data"].as_str() { visit(enc, true); }
    }
    for entry in blk["_order"].as_array().into_iter().flatten() {
        if entry["k"].as_str() == Some("r") { walk_reasoning(&entry["v"], visit); }
    }
}

pub(super) fn estimate_reasoning_map_tokens(reasoning: &ReasoningMap) -> u64 {
    let (mut seen, mut tok) = (HashSet::<usize>::new(), 0u64);
    for entry in reasoning.values() {
        if seen.insert(Arc::as_ptr(entry) as usize) {
            for blk in &entry.2 {
                walk_reasoning(blk, &mut |s, opaque| tok += if opaque { (s.len() as u64).div_ceil(4) } else { memory::estimate_str_tokens(s) });
            }
        }
    }
    tok
}

/// Re-maps surviving unmodified assistant messages' reasoning to their exact new indices via
/// explicit source-index provenance from MTR compaction (100% unambiguous even for repeated identical calls).
pub(super) fn remap_reasoning_by_source(reasoning: &mut ReasoningMap, new_history: &[Value], src_indices: &[Option<usize>]) {
    if reasoning.is_empty() { return; }
    let mut new_reasoning = ReasoningMap::new();
    for (new_idx, (msg, &src)) in new_history.iter().zip(src_indices).enumerate() {
        let (Some(old_idx), Some(fp)) = (src, assistant_calls_fingerprint(msg)) else { continue };
        if let Some(entry) = reasoning.get(&(old_idx, fp)) {
            new_reasoning.insert((new_idx, fp), entry.clone());
        }
    }
    *reasoning = new_reasoning;
}

/// Re-maps surviving unmodified assistant messages' reasoning to their new indices unambiguously:
/// preserves reasoning when fingerprint counts match 1-to-1 or index is unchanged (discards ambiguous shifts).
pub(super) fn remap_reasoning(reasoning: &mut ReasoningMap, new_history: &[Value]) {
    if reasoning.is_empty() { return; }
    let mut old_by_fp: HashMap<u64, Vec<(usize, ReasoningEntry)>> = HashMap::new();
    for (&(old_idx, fp), entry) in reasoning.iter() {
        old_by_fp.entry(fp).or_default().push((old_idx, entry.clone()));
    }
    for list in old_by_fp.values_mut() { list.sort_by_key(|&(i, _)| i); }
    let mut new_by_fp: HashMap<u64, Vec<usize>> = HashMap::new();
    for (new_idx, msg) in new_history.iter().enumerate() {
        if let Some(fp) = assistant_calls_fingerprint(msg) { new_by_fp.entry(fp).or_default().push(new_idx); }
    }
    let mut new_reasoning = ReasoningMap::new();
    for (fp, new_idxs) in new_by_fp {
        if let Some(old_list) = old_by_fp.get(&fp) {
            if old_list.len() == new_idxs.len() {
                for (&nidx, (_, entry)) in new_idxs.iter().zip(old_list) {
                    new_reasoning.insert((nidx, fp), entry.clone());
                }
            } else {
                for &nidx in &new_idxs {
                    if let Some((_, entry)) = old_list.iter().find(|&&(oidx, _)| oidx == nidx) {
                        new_reasoning.insert((nidx, fp), entry.clone());
                    }
                }
            }
        }
    }
    *reasoning = new_reasoning;
}

#[allow(clippy::too_many_arguments)]
pub(super) fn adopt_history_edit(
    paths: &SessionPaths, history: &mut Vec<Value>, saved_hash: u64, before_bytes: usize, before_len: usize,
    in_flight: Value, call_ids: &[String], redactor: &Arc<secrets::Redactor>,
    edited_pending: &mut bool, meter: &mut Meter, reasoning: &mut ReasoningMap,
) -> (Option<String>, Vec<Value>) {
    let Ok(raw) = fs::read(&paths.history) else { return (None, Vec::new()); };
    if memory::fnv1a_64(&raw) == saved_hash { return (None, Vec::new()); }
    let parsed = serde_json::from_slice::<Vec<Value>>(&raw)
        .map_err(|e| e.to_string())
        .and_then(|v| if v.iter().all(|m| m.is_object() && m["role"].as_str().is_some()) { Ok(v) } else { Err("expected JSON array of role objects".into()) });
    match parsed {
        Ok(mut reloaded) => {
            memory::redact_history_with_redactor(&mut reloaded, redactor);
            let after_bytes = serde_json::to_vec_pretty(&reloaded).map(|b| b.len()).unwrap_or(raw.len());
            let ids: HashSet<&str> = call_ids.iter().map(String::as_str).collect();
            let edited_len = reloaded.len();
            let extra = if let Some(pos) = reloaded.iter().rposition(|m| {
                m["role"].as_str() == Some("assistant") && m["tool_calls"].as_array().is_some_and(|a| a.len() == ids.len() && ids.iter().all(|id| a.iter().any(|c| c["id"].as_str() == Some(*id))))
            }) {
                reloaded.split_off(pos + 1).into_iter()
                    .filter(|m| !(m["role"].as_str() == Some("tool") && m["tool_call_id"].as_str().is_some_and(|id| ids.contains(id))))
                    .collect()
            } else { reloaded.push(in_flight); Vec::new() };

            remap_reasoning(reasoning, &reloaded);

            let common = history.iter().zip(&reloaded).take_while(|(a, b)| a == b).count();
            let unchanged_tok: u64 = history[..common].iter().map(memory::estimate_msg_tokens).sum();

            *history = reloaded;
            *edited_pending = true;
            meter.context_edits = meter.context_edits.saturating_add(1);
            if meter.last_context_tokens > 0 && before_bytes > 0 {
                meter.last_context_tokens = ((meter.last_context_tokens as f64) * (after_bytes as f64 / before_bytes as f64)).round() as u64;
            }
            (Some(format!("[harness] loaded your edited history.json ({before_len} -> {edited_len} items, unchanged_prefix={}k tok).", unchanged_tok / 1000)), extra)
        }
        Err(err) => {
            let _ = paths.save_history(history);
            (Some(format!("[harness] history.json edit was invalid ({err}); kept previous history.")), Vec::new())
        }
    }
}

pub fn record_observation(paths: &SessionPaths, files: &[PathBuf], note: Option<&str>, run_dir: Option<&Path>) -> Result<Value> {
    ensure!(!files.is_empty(), "provide at least one image path");
    paths.ensure_dirs()?;
    let (mut media_paths, mut sources) = (Vec::with_capacity(files.len()), Vec::with_capacity(files.len()));
    for p in files {
        let meta = fs::metadata(p).with_context(|| format!("stat {}", p.display()))?;
        ensure!(meta.is_file(), "not a file: {}", p.display());
        ensure!(meta.len() as usize <= model::MAX_INLINE_IMAGE_BYTES, "{} exceeds {} MB limit", p.display(), model::MAX_INLINE_IMAGE_BYTES / (1024 * 1024));
        let bytes = fs::read(p).with_context(|| format!("read {}", p.display()))?;
        let (_, ext) = model::detect_image_mime_ext(&bytes, &p.to_string_lossy(), "").with_context(|| format!("unsupported image format: {}", p.display()))?;
        let dest = paths.media.join(format!("{:016x}-{}.{ext}", memory::fnv1a_64(&bytes), bytes.len()));
        if !dest.is_file() { write_atomic(&dest, &bytes, true)?; }
        media_paths.push(dest.display().to_string());
        sources.push(p.display().to_string());
    }
    let clean_note = note.map(str::trim).filter(|s| !s.is_empty()).map(|s| secrets::resolve_with_redactor(&paths.root).1.redact_str(s).into_owned()).unwrap_or_default();
    let manifest_name = format!("observe-{}-{}.json", now_ms(), &uuid::Uuid::new_v4().simple().to_string()[..8]);
    let manifest_path = match run_dir { Some(dir) => { fs::create_dir_all(dir)?; dir.join(manifest_name) } None => paths.runs.join(manifest_name) };
    write_json(&manifest_path, &json!({"note": clean_note, "media": media_paths, "sources": sources}), true)?;
    Ok(json!({"observed": sources, "media": media_paths}))
}

fn sorted_observe_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(rd) = fs::read_dir(dir) else { return Vec::new() };
    let mut files: Vec<PathBuf> = rd.filter_map(Result::ok).map(|e| e.path())
        .filter(|p| p.is_file() && p.file_name().and_then(|n| n.to_str()).is_some_and(|n| (n == "observe.json" || n.starts_with("observe-")) && n.ends_with(".json"))).collect();
    files.sort();
    files
}

pub(super) fn drain_observations(paths: &SessionPaths, turn_round: Option<(&str, usize)>, call_ids: &[String], extra_dirs: &[PathBuf]) -> (Vec<Value>, Vec<PathBuf>) {
    let mut manifests = Vec::new();
    for (idx, id) in call_ids.iter().enumerate() {
        let scope = turn_round.map(|(t, r)| format!("{t}-r{r}-i{idx}"));
        manifests.extend(sorted_observe_files(&bash::run_dir_for_turn(paths, scope.as_deref(), id)));
        if turn_round.is_some() { manifests.extend(sorted_observe_files(&bash::run_dir_for(paths, id))); }
    }
    for d in extra_dirs { manifests.extend(sorted_observe_files(d)); }
    manifests.extend(sorted_observe_files(&paths.runs));
    let mut seen_paths = HashSet::new();
    manifests.retain(|p| seen_paths.insert(p.clone()));
    let (mut out, mut consumed) = (Vec::new(), Vec::new());
    for path in manifests {
        let Some(val) = read_json::<Value>(&path) else { let _ = fs::remove_file(&path); continue; };
        consumed.push(path);
        let entries: Vec<Value> = match val { Value::Array(a) => a, other => vec![other] };
        for entry in entries {
            let media: Vec<Value> = entry["media"].as_array().into_iter().flatten().cloned().collect();
            if media.is_empty() { continue; }
            let note = entry["note"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).unwrap_or_else(|| {
                let srcs: Vec<&str> = entry["sources"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
                format!("[Observed image(s): {}]", srcs.join(", "))
            });
            out.push(json!({"role": "user", "content": note, "images": media, "observation": true}));
        }
    }
    (out, consumed)
}
