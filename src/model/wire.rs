use crate::session::env_str;
use anyhow::{bail, ensure, Context, Result};
use base64::Engine;
use serde_json::{json, Value};
use std::{borrow::Cow, collections::{BTreeMap, HashMap}, fs, io::BufRead, path::Path};

pub const MAX_INLINE_IMAGE_BYTES: usize = 8 * 1024 * 1024;

fn sse_api_error(val: &Value) -> anyhow::Error {
    let body = val.to_string();
    let lo = body.to_ascii_lowercase();
    let has = |keys: &[&str]| keys.iter().any(|k| lo.contains(k));
    let status = val["status"].as_u64().or_else(|| val["code"].as_u64()).filter(|&c| (400..=599).contains(&c)).map(|c| c as u16).unwrap_or_else(|| {
        if has(super::CONTEXT_HINTS) || lo.contains("invalid_request") { 400 }
        else if has(super::POLICY_HINTS) { 403 }
        else if has(super::RATE_LIMIT_HINTS) || lo.contains("resource_exhausted") { 429 }
        else if has(super::QUOTA_HINTS) { 402 }
        else if ["invalid_api_key", "unauthorized", "authentication"].iter().any(|k| lo.contains(k)) { 401 }
        else { 502 }
    });
    super::ModelApiError { status, body, retry_after_s: None }.into()
}

pub(super) fn assemble_compat_sse<R: BufRead>(mut reader: R) -> Result<Value> {
    let (mut line, mut content, mut reasoning_content, mut saw_done) = (String::new(), String::new(), String::new(), false);
    let (mut role, mut finish_reason, mut usage) = (String::from("assistant"), None::<String>, None::<Value>);
    let mut tool_calls: BTreeMap<usize, (String, String, String, Option<Value>)> = BTreeMap::new();

    loop {
        line.clear();
        if reader.read_line(&mut line).context("read SSE chunk")? == 0 { break; }
        let Some(payload) = line.trim().strip_prefix("data:").map(str::trim) else { continue };
        if payload == "[DONE]" { saw_done = true; break; }
        let Ok(chunk) = serde_json::from_str::<Value>(payload) else { continue };
        if !chunk["error"].is_null() { return Err(sse_api_error(&chunk["error"])); }
        if !chunk["usage"].is_null() { usage = Some(chunk["usage"].clone()); }
        let Some(c0) = chunk["choices"].as_array().and_then(|a| a.first()) else { continue };
        if let Some(fr) = c0["finish_reason"].as_str().filter(|s| !s.is_empty()) { finish_reason = Some(fr.to_owned()); }
        let delta = &c0["delta"];
        if let Some(r) = delta["role"].as_str() { role = r.to_owned(); }
        if let Some(t) = delta["content"].as_str() { content.push_str(t); }
        if let Some(rc) = delta["reasoning_content"].as_str().or_else(|| delta["reasoning"].as_str()) { reasoning_content.push_str(rc); }
        for tc in delta["tool_calls"].as_array().into_iter().flatten() {
            let entry = tool_calls.entry(tc["index"].as_u64().unwrap_or(0) as usize).or_insert_with(|| (String::new(), String::new(), String::new(), None));
            if let Some(id) = tc["id"].as_str().filter(|s| !s.is_empty()) { entry.0 = id.to_owned(); }
            if let Some(name) = tc["function"]["name"].as_str() { entry.1.push_str(name); }
            if let Some(args) = tc["function"]["arguments"].as_str() { entry.2.push_str(args); }
            if !tc["extra_content"].is_null() { entry.3 = Some(tc["extra_content"].clone()); }
        }
    }

    ensure!(finish_reason.is_some() || saw_done, "incomplete compat SSE stream");
    if finish_reason.is_none() {
        ensure!(tool_calls.values().all(|(_, n, a, _)| !n.is_empty() && serde_json::from_str::<Value>(a).is_ok_and(|v| v.is_object())), "incomplete compat SSE tool call");
    }
    ensure!(!content.trim().is_empty() || !tool_calls.is_empty() || finish_reason.as_deref() == Some("length"), "empty or truncated SSE stream");
    let mut msg = json!({"role": role, "content": content});
    if !reasoning_content.is_empty() { msg["reasoning_content"] = json!(reasoning_content); }
    if !tool_calls.is_empty() {
        msg["tool_calls"] = json!(tool_calls.into_values().map(|(id, name, args, extra)| {
            let mut obj = json!({"id": id, "type": "function", "function": {"name": name, "arguments": args}});
            if let Some(ec) = extra { obj["extra_content"] = ec; }
            obj
        }).collect::<Vec<_>>());
    }
    let mut out = json!({"choices": [{"index": 0, "message": msg, "finish_reason": finish_reason.unwrap_or_else(|| "stop".into())}]});
    if let Some(u) = usage { out["usage"] = u; }
    Ok(out)
}

pub(super) fn assemble_responses_sse<R: BufRead>(mut reader: R) -> Result<Value> {
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line).context("read SSE chunk")? == 0 { break; }
        let Some(payload) = line.trim().strip_prefix("data:").map(str::trim) else { continue };
        let Ok(ev) = serde_json::from_str::<Value>(payload) else { continue };
        match ev["type"].as_str() {
            Some("response.completed" | "response.incomplete") if !ev["response"].is_null() => return Ok(ev["response"].clone()),
            Some("response.failed") => return Err(sse_api_error(&ev["response"]["error"])),
            Some("error") => return Err(sse_api_error(ev.get("error").filter(|v| !v.is_null()).unwrap_or(&ev))),
            _ => {}
        }
    }
    bail!("incomplete responses SSE stream")
}

pub(super) fn parse_max_output_tokens(raw: Option<&str>) -> Option<u64> { raw.and_then(|v| v.trim().parse::<u64>().ok()).filter(|&n| n > 0) }
pub(super) fn max_output_tokens() -> Option<u64> { parse_max_output_tokens(env_str("YOHAKU_MAX_OUTPUT_TOKENS").as_deref()) }
pub(super) fn bash_schema() -> Value { json!({"type": "object", "properties": {"command": {"type": "string"}, "timeout_s": {"type": "integer", "minimum": 1, "maximum": 3600}}, "required": ["command"], "additionalProperties": false}) }
pub(super) fn str_or_uuid(v: &Value) -> String { v.as_str().filter(|s| !s.is_empty()).map_or_else(|| format!("call_{}", uuid::Uuid::new_v4().simple()), str::to_owned) }
pub(super) fn parse_json_str(s: Option<&str>) -> Value { s.and_then(|raw| serde_json::from_str(raw).ok()).unwrap_or_else(|| json!({})) }

fn strip_images(history: &mut [Value], only_latest: bool) -> usize {
    let mut removed = 0;
    for idx in (0..history.len()).rev() {
        let Some(obj) = history[idx].as_object_mut() else { continue };
        let Some(n) = obj.get("images").and_then(Value::as_array).map(Vec::len).filter(|&n| n > 0) else { continue };
        obj.remove("images");
        append_msg_note(obj, "[harness: removed image attachment rejected by API]");
        removed += n;
        if only_latest { break; }
    }
    removed
}

pub fn strip_latest_images_from_history(history: &mut [Value]) -> usize { strip_images(history, true) }
pub fn strip_images_from_history(history: &mut [Value]) -> usize { strip_images(history, false) }

fn append_msg_note(obj: &mut serde_json::Map<String, Value>, note: &str) {
    let prev = obj.get("content").and_then(Value::as_str).unwrap_or("");
    obj.insert("content".into(), json!(if prev.is_empty() { note.to_owned() } else { format!("{prev}\n{note}") }));
}

pub(super) fn resolve_images_for_request<'a>(history: &'a [Value], workspace: Option<&Path>, mut cache: Option<&mut HashMap<String, String>>) -> Cow<'a, [Value]> {
    if !history.iter().any(|m| m.get("images").and_then(Value::as_array).is_some_and(|a| !a.is_empty())) {
        return Cow::Borrowed(history);
    }
    Cow::Owned(history.iter().map(|msg| {
        let Some(imgs) = msg.get("images").and_then(Value::as_array).filter(|a| !a.is_empty()) else { return msg.clone(); };
        let (mut resolved, mut warns) = (Vec::with_capacity(imgs.len()), Vec::new());
        for raw in imgs.iter().filter_map(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
            if raw.starts_with("data:") || raw.starts_with("http://") || raw.starts_with("https://") { resolved.push(json!(raw)); continue; }
            let p = Path::new(raw);
            let full = if p.is_absolute() { p.to_path_buf() } else { workspace.map_or_else(|| p.to_path_buf(), |ws| ws.join(p)) };
            let is_immutable = full.parent().and_then(|d| d.file_name()) == Some(std::ffi::OsStr::new("media"));
            let meta_res = fs::metadata(&full);
            let cache_key = (cache.is_some() && is_immutable).then(|| meta_res.as_ref().ok().map(|m| {
                let mt = m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos());
                format!("{}|{}|{mt}", full.display(), m.len())
            })).flatten();
            if let Some(hit) = cache_key.as_deref().and_then(|k| cache.as_deref().and_then(|c| c.get(k))) {
                resolved.push(json!(hit));
                continue;
            }
            match meta_res.map_err(|e| format!("not readable ({e})"))
                .and_then(|m| if m.len() as usize > MAX_INLINE_IMAGE_BYTES { Err(format!("exceeds {} MB", MAX_INLINE_IMAGE_BYTES / (1024 * 1024))) } else { fs::read(&full).map_err(|e| format!("read failed ({e})")) })
                .and_then(|b| encode_image_bytes(&b, &full.to_string_lossy(), "").ok_or_else(|| "unsupported format".into()))
            {
                Ok(url) => {
                    if let (Some(c), Some(k)) = (cache.as_deref_mut(), cache_key) { c.insert(k, url.clone()); }
                    resolved.push(json!(url));
                }
                Err(e) => warns.push(format!("[harness: skipped image '{raw}': {e}]")),
            }
        }
        let mut cloned = msg.clone();
        if let Some(obj) = cloned.as_object_mut() {
            if resolved.is_empty() { obj.remove("images"); } else { obj.insert("images".into(), Value::Array(resolved)); }
            if !warns.is_empty() { append_msg_note(obj, &warns.join("\n")); }
        }
        cloned
    }).collect())
}

pub fn detect_image_mime_ext(bytes: &[u8], _name: &str, _mime_hint: &str) -> Option<(&'static str, &'static str)> {
    if bytes.starts_with(&[0x89, 0x50, 0x4e, 0x47]) { Some(("image/png", "png")) }
    else if bytes.starts_with(&[0xff, 0xd8, 0xff]) { Some(("image/jpeg", "jpg")) }
    else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") { Some(("image/gif", "gif")) }
    else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" { Some(("image/webp", "webp")) }
    else { None }
}

pub fn encode_image_bytes(bytes: &[u8], name: &str, mime_hint: &str) -> Option<String> {
    let (mime, _) = detect_image_mime_ext(bytes, name, mime_hint)?;
    Some(format!("data:{mime};base64,{}", base64::engine::general_purpose::STANDARD.encode(bytes)))
}

fn normalize_tool_args(v: &Value) -> Value {
    if v.is_object() { return v.clone(); }
    v.as_str().and_then(|s| serde_json::from_str::<Value>(s).ok()).filter(Value::is_object).unwrap_or_else(|| json!({}))
}

pub(super) fn to_compat_msg(msg: &Value) -> Value {
    match msg["role"].as_str() {
        Some("user") => match msg["images"].as_array().filter(|a| !a.is_empty()) {
            Some(imgs) => {
                let mut parts = vec![json!({"type": "text", "text": msg["content"].as_str().unwrap_or("")})];
                parts.extend(imgs.iter().filter_map(Value::as_str).map(|u| json!({"type": "image_url", "image_url": {"url": u}})));
                json!({"role": "user", "content": parts})
            }
            None => json!({"role": "user", "content": msg["content"].as_str().unwrap_or("")}),
        },
        Some("assistant") => {
            let mut out = json!({"role": "assistant", "content": msg["content"].as_str().filter(|s| !s.is_empty())});
            if let Some(rc) = msg["reasoning"].as_array().and_then(|a| a.iter().find_map(|r| r["reasoning_content"].as_str())) {
                out["reasoning_content"] = json!(rc);
            }
            if let Some(calls) = msg["tool_calls"].as_array().filter(|a| !a.is_empty()) {
                let sigs = msg["reasoning"].as_array();
                out["tool_calls"] = json!(calls.iter().map(|c| {
                    let mut w = json!({"id": c["id"], "type": "function", "function": {"name": c["name"], "arguments": normalize_tool_args(&c["arguments"]).to_string()}});
                    if let Some(sig) = sigs.and_then(|a| a.iter().find(|r| r["call_id"] == c["id"]).and_then(|r| r["thought_signature"].as_str())) {
                        w["extra_content"] = json!({"google": {"thought_signature": sig}});
                    }
                    w
                }).collect::<Vec<_>>());
            }
            out
        }
        Some("tool") => json!({"role": "tool", "tool_call_id": msg["tool_call_id"], "content": msg["content"].as_str().unwrap_or("")}),
        _ => msg.clone(),
    }
}

pub(super) fn to_responses_items(msg: &Value, out: &mut Vec<Value>) {
    match msg["role"].as_str() {
        Some("user") => {
            let mut parts = vec![json!({"type": "input_text", "text": msg["content"].as_str().unwrap_or("")})];
            parts.extend(msg["images"].as_array().into_iter().flatten().filter_map(Value::as_str).map(|u| json!({"type": "input_image", "image_url": u})));
            out.push(json!({"role": "user", "content": parts}));
        }
        Some("assistant") => {
            out.extend(msg["reasoning"].as_array().into_iter().flatten().cloned());
            if let Some(t) = msg["content"].as_str().filter(|s| !s.is_empty()) { out.push(json!({"role": "assistant", "content": [{"type": "output_text", "text": t}]})); }
            for c in msg["tool_calls"].as_array().into_iter().flatten() { out.push(json!({"type": "function_call", "call_id": c["id"], "name": c["name"], "arguments": normalize_tool_args(&c["arguments"]).to_string()})); }
        }
        Some("tool") => out.push(json!({"type": "function_call_output", "call_id": msg["tool_call_id"], "output": msg["content"].as_str().unwrap_or("")})),
        _ => {}
    }
}

pub(super) fn to_anthropic_msgs(history: &[Value]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::with_capacity(history.len());
    let push = |out: &mut Vec<Value>, role: &str, mut blocks: Vec<Value>| {
        if let Some(arr) = out.last_mut().filter(|m| m["role"].as_str() == Some(role)).and_then(|m| m["content"].as_array_mut()) { arr.append(&mut blocks); }
        else { out.push(json!({"role": role, "content": blocks})); }
    };
    for msg in history {
        match msg["role"].as_str() {
            Some("user") => {
                let mut blocks: Vec<Value> = msg["images"].as_array().into_iter().flatten().filter_map(Value::as_str).filter_map(|u| {
                    if let Some((m, d)) = u.strip_prefix("data:").and_then(|s| s.split_once(',')) { Some(json!({"type": "image", "source": {"type": "base64", "media_type": m.strip_suffix(";base64")?, "data": d}})) }
                    else if u.starts_with("http://") || u.starts_with("https://") { Some(json!({"type": "image", "source": {"type": "url", "url": u}})) }
                    else { None }
                }).collect();
                let text = msg["content"].as_str().unwrap_or("");
                if !text.is_empty() || blocks.is_empty() { blocks.push(json!({"type": "text", "text": text})); }
                push(&mut out, "user", blocks);
            }
            Some("assistant") => {
                let mut blocks: Vec<Value> = msg["reasoning"].as_array().into_iter().flatten().cloned().collect();
                if let Some(t) = msg["content"].as_str().filter(|s| !s.is_empty()) { blocks.push(json!({"type": "text", "text": t})); }
                for c in msg["tool_calls"].as_array().into_iter().flatten() { blocks.push(json!({"type": "tool_use", "id": c["id"], "name": c["name"], "input": normalize_tool_args(&c["arguments"])})); }
                if !blocks.is_empty() { push(&mut out, "assistant", blocks); }
            }
            Some("tool") => push(&mut out, "user", vec![json!({"type": "tool_result", "tool_use_id": msg["tool_call_id"], "content": msg["content"].as_str().unwrap_or("")})]),
            _ => {}
        }
    }
    out
}
