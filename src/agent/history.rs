use crate::{
    memory,
    session::{Meter, SessionPaths},
};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
};

pub fn repair_orphaned_tool_calls(history: Vec<Value>) -> Vec<Value> {
    let answered: HashSet<String> = history
        .iter()
        .filter(|m| m["role"].as_str() == Some("tool"))
        .filter_map(|m| m["tool_call_id"].as_str().map(str::to_owned))
        .collect();
    let mut repaired = Vec::with_capacity(history.len());
    for msg in history {
        let missing: Vec<String> = if msg["role"].as_str() == Some("assistant") {
            msg["tool_calls"].as_array().into_iter().flatten()
                .filter_map(|c| c["id"].as_str())
                .filter(|id| !answered.contains(*id))
                .map(str::to_owned)
                .collect()
        } else {
            Vec::new()
        };
        repaired.push(msg);
        for id in missing {
            repaired.push(json!({"role": "tool", "tool_call_id": id, "content": "{\"error\":\"interrupted before tool completed (daemon restarted)\"}"}));
        }
    }
    repaired
}

pub(super) fn attach_in_turn_reasoning(history: &[Value], reasoning: &HashMap<String, Vec<Value>>) -> Option<Vec<Value>> {
    if reasoning.is_empty() { return None; }
    let mut out = history.to_vec();
    for msg in out.iter_mut().filter(|m| m["role"].as_str() == Some("assistant")) {
        if let Some(blocks) = msg["tool_calls"].as_array().and_then(|a| a.first()).and_then(|c| c["id"].as_str()).and_then(|id| reasoning.get(id)) {
            if let Some(obj) = msg.as_object_mut() { obj.insert("reasoning".into(), Value::Array(blocks.clone())); }
        }
    }
    Some(out)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn adopt_history_edit(
    paths: &SessionPaths, history: &mut Vec<Value>, saved_hash: u64, before_bytes: usize, before_len: usize,
    in_flight: Value, results: &[(String, String)], secret_map: &BTreeMap<String, String>,
    edited_pending: &mut bool, meter: &mut Meter,
) -> (Option<String>, Vec<Value>) {
    let Ok(raw) = fs::read(&paths.history) else { return (None, Vec::new()); };
    if memory::fnv1a_64(&raw) == saved_hash { return (None, Vec::new()); }
    let parsed = serde_json::from_slice::<Vec<Value>>(&raw)
        .map_err(|e| e.to_string())
        .and_then(|v| if v.iter().all(|m| m.is_object() && m["role"].as_str().is_some()) { Ok(v) } else { Err("expected JSON array of role objects".into()) });
    match parsed {
        Ok(mut reloaded) => {
            memory::redact_history_value(&mut reloaded, secret_map);
            let after_bytes = serde_json::to_vec_pretty(&reloaded).map(|b| b.len()).unwrap_or(raw.len());
            let ids: HashSet<&str> = results.iter().map(|(id, _)| id.as_str()).collect();
            let edited_len = reloaded.len();
            let extra = if let Some(pos) = reloaded.iter().rposition(|m| {
                m["role"].as_str() == Some("assistant") && m["tool_calls"].as_array().is_some_and(|a| a.len() == ids.len() && ids.iter().all(|id| a.iter().any(|c| c["id"].as_str() == Some(*id))))
            }) {
                reloaded.split_off(pos + 1).into_iter()
                    .filter(|m| !(m["role"].as_str() == Some("tool") && m["tool_call_id"].as_str().is_some_and(|id| ids.contains(id))))
                    .collect()
            } else { reloaded.push(in_flight); Vec::new() };
            *history = reloaded;
            *edited_pending = true;
            meter.context_edits += 1;
            if meter.last_context_tokens > 0 && before_bytes > 0 {
                meter.last_context_tokens = ((meter.last_context_tokens as f64) * (after_bytes as f64 / before_bytes as f64)).round() as u64;
            }
            (Some(format!("[harness] loaded your edited history.json ({before_len} -> {edited_len} items).")), extra)
        }
        Err(err) => {
            let _ = paths.save_history(history);
            (Some(format!("[harness] history.json edit was invalid ({err}); kept previous history.")), Vec::new())
        }
    }
}
