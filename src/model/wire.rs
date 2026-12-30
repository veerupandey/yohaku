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

/// Reads SSE `data:` events per WHATWG SSE framing incrementally (strips initial UTF-8 BOM, dispatches
/// LF/CRLF/CR immediately without blocking CR-only streams on EOF, assembles multi-line events, ignores `:` comments).
fn for_each_sse_data<R: BufRead>(mut reader: R, mut on_data: impl FnMut(&str) -> Result<bool>) -> Result<()> {
    let (mut line_bytes, mut buf, mut first_line, mut skip_leading_lf) = (Vec::<u8>::new(), String::new(), true, false);
    fn flush_buf(buf: &mut String, on_data: &mut impl FnMut(&str) -> Result<bool>) -> Result<bool> {
        if buf.is_empty() { return Ok(false); }
        let stop = on_data(buf)?;
        buf.clear();
        Ok(stop)
    }
    let mut dispatch_line = |raw: &[u8], buf: &mut String, first_line: &mut bool| -> Result<bool> {
        let s = String::from_utf8_lossy(raw);
        let sub = if *first_line { *first_line = false; s.strip_prefix('\u{FEFF}').unwrap_or(&s) } else { &s };
        if sub.is_empty() { return flush_buf(buf, &mut on_data); }
        if sub.starts_with(':') { return Ok(false); }
        if let Some(rest) = sub.strip_prefix("data:") {
            let payload = rest.strip_prefix(' ').unwrap_or(rest);
            if payload.trim() == "[DONE]" {
                if flush_buf(buf, &mut on_data)? { return Ok(true); }
                return on_data("[DONE]");
            }
            if !buf.is_empty() && serde_json::from_str::<Value>(buf).is_ok() && flush_buf(buf, &mut on_data)? { return Ok(true); }
            if !buf.is_empty() { buf.push('\n'); }
            buf.push_str(payload);
        }
        Ok(false)
    };
    loop {
        let avail = match reader.fill_buf() {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e).context("read SSE chunk"),
        };
        if avail.is_empty() {
            if !line_bytes.is_empty() {
                let stop = dispatch_line(&line_bytes, &mut buf, &mut first_line)?;
                line_bytes.clear();
                if stop { return Ok(()); }
            }
            if !buf.is_empty() {
                let t = buf.trim();
                if t == "[DONE]" || serde_json::from_str::<Value>(t).is_ok() { let _ = on_data(&buf)?; }
            }
            return Ok(());
        }
        let mut i = 0usize;
        if skip_leading_lf {
            skip_leading_lf = false;
            if avail[0] == b'\n' { i = 1; }
        }
        while i < avail.len() {
            if let Some(rel) = avail[i..].iter().position(|&b| b == b'\n' || b == b'\r') {
                let delim_idx = i + rel;
                line_bytes.extend_from_slice(&avail[i..delim_idx]);
                let delim = avail[delim_idx];
                let mut next_i = delim_idx + 1;
                if delim == b'\r' {
                    if next_i < avail.len() {
                        if avail[next_i] == b'\n' { next_i += 1; }
                    } else {
                        skip_leading_lf = true;
                    }
                }
                let stop = dispatch_line(&line_bytes, &mut buf, &mut first_line)?;
                line_bytes.clear();
                if stop {
                    reader.consume(next_i);
                    return Ok(());
                }
                i = next_i;
            } else {
                line_bytes.extend_from_slice(&avail[i..]);
                i = avail.len();
            }
        }
        let consumed = avail.len();
        reader.consume(consumed);
    }
}

fn merge_reasoning_detail(details: &mut Vec<Value>, item: &Value) {
    let Some(obj) = item.as_object() else { return };
    let idx = obj.get("index").and_then(Value::as_u64);
    let id = obj.get("id").and_then(Value::as_str);
    let kind = obj.get("type").and_then(Value::as_str);
    let same_slot = |d: &&mut Value| {
        if d.get("type").and_then(Value::as_str) != kind { return false; }
        match (idx, id) {
            (Some(i), _) => d.get("index").and_then(Value::as_u64) == Some(i),
            (None, Some(s)) => d.get("id").and_then(Value::as_str) == Some(s),
            (None, None) => d.get("index").is_none() && d.get("id").is_none(),
        }
    };
    if let Some(prev) = details.iter_mut().rev().find(same_slot) {
        if let Some(po) = prev.as_object_mut() {
            for field in ["text", "summary", "data"] {
                if let Some(add) = obj.get(field).and_then(Value::as_str) {
                    let cur = po.get(field).and_then(Value::as_str).unwrap_or("");
                    po.insert(field.into(), json!(format!("{cur}{add}")));
                }
            }
            for (k, v) in obj {
                if !matches!(k.as_str(), "text" | "summary" | "data") && !v.is_null() { po.insert(k.clone(), v.clone()); }
            }
            return;
        }
    }
    details.push(item.clone());
}

pub(super) fn assemble_compat_sse<R: BufRead>(reader: R) -> Result<Value> {
    let (mut content, mut reasoning_content, mut saw_done) = (String::new(), String::new(), false);
    let (mut role, mut finish_reason, mut usage) = (String::from("assistant"), None::<String>, None::<Value>);
    let mut reasoning_details: Vec<Value> = Vec::new();
    let mut slot_by_idx: BTreeMap<usize, usize> = BTreeMap::new();
    let mut tool_calls: Vec<(String, String, String, Option<Value>)> = Vec::new();

    for_each_sse_data(reader, |raw| {
        let payload = raw.trim();
        if payload.is_empty() { return Ok(false); }
        if payload == "[DONE]" { saw_done = true; return Ok(true); }
        let chunk: Value = serde_json::from_str(payload).with_context(|| "malformed compat SSE JSON chunk")?;
        if !chunk["error"].is_null() { return Err(sse_api_error(&chunk["error"])); }
        if chunk["usage"]["prompt_tokens"].as_u64().is_some() || chunk["usage"]["completion_tokens"].as_u64().is_some() {
            usage = Some(chunk["usage"].clone());
        }
        let Some(c0) = chunk["choices"].as_array().and_then(|a| a.first()) else { return Ok(false); };
        if let Some(fr) = c0["finish_reason"].as_str().filter(|s| !s.is_empty()) { finish_reason = Some(fr.to_owned()); }
        let delta = &c0["delta"];
        if let Some(r) = delta["role"].as_str() { role = r.to_owned(); }
        if let Some(t) = delta["content"].as_str() { content.push_str(t); }
        if let Some(rc) = delta["reasoning_content"].as_str().filter(|s| !s.is_empty()).or_else(|| delta["reasoning"].as_str().filter(|s| !s.is_empty())) {
            reasoning_content.push_str(rc);
        }
        if let Some(arr) = delta["reasoning_details"].as_array() {
            for item in arr { merge_reasoning_detail(&mut reasoning_details, item); }
        }
        for tc in delta["tool_calls"].as_array().into_iter().flatten() {
            let id_opt = tc["id"].as_str().filter(|s| !s.is_empty());
            let idx_opt = tc["index"].as_u64().map(|n| n as usize);
            fn alloc_slot(calls: &mut Vec<(String, String, String, Option<Value>)>, map: &mut BTreeMap<usize, usize>, bind_idx: Option<usize>) -> usize {
                let np = calls.len();
                calls.push((String::new(), String::new(), String::new(), None));
                if let Some(i) = bind_idx { map.insert(i, np); }
                np
            }
            // Resolve existing index binding FIRST so duplicate provider IDs across distinct indices stay isolated!
            let pos = if let Some(idx) = idx_opt {
                if let Some(&p) = slot_by_idx.get(&idx) {
                    if let Some(nid) = id_opt {
                        if !tool_calls[p].0.is_empty() && tool_calls[p].0 != nid {
                            let prev_complete = !tool_calls[p].1.is_empty()
                                && parse_tool_args_checked(&Value::String(tool_calls[p].2.clone()), false).1.is_none();
                            ensure!(prev_complete, "conflicting SSE tool_call index reuse before previous call completed");
                            alloc_slot(&mut tool_calls, &mut slot_by_idx, Some(idx))
                        } else if tool_calls[p].0.is_empty() {
                            if let Some(other) = tool_calls.iter().rposition(|e| e.0 == nid) {
                                if other != p && (!tool_calls[p].1.is_empty() || !tool_calls[p].2.is_empty()) {
                                    bail!("conflicting SSE tool_call index/id reconciliation");
                                }
                                slot_by_idx.insert(idx, other);
                                other
                            } else { p }
                        } else { p }
                    } else { p }
                } else if let Some(existing) = id_opt.and_then(|nid| tool_calls.iter().rposition(|e| e.0 == nid)) {
                    if slot_by_idx.values().any(|&p| p == existing) { alloc_slot(&mut tool_calls, &mut slot_by_idx, Some(idx)) }
                    else { slot_by_idx.insert(idx, existing); existing }
                } else { alloc_slot(&mut tool_calls, &mut slot_by_idx, Some(idx)) }
            } else if let Some(nid) = id_opt {
                let matches: Vec<usize> = tool_calls.iter().enumerate().filter(|(_, e)| e.0 == nid).map(|(i, _)| i).collect();
                ensure!(matches.len() <= 1, "ambiguous unindexed SSE tool_call id '{nid}' matches {} slots", matches.len());
                matches.first().copied().unwrap_or_else(|| alloc_slot(&mut tool_calls, &mut slot_by_idx, None))
            } else if tool_calls.is_empty() {
                alloc_slot(&mut tool_calls, &mut slot_by_idx, None)
            } else {
                ensure!(tool_calls.len() == 1, "ambiguous unindexed SSE tool_call fragment across {} active calls", tool_calls.len());
                0
            };
            let entry = &mut tool_calls[pos];
            if let Some(id) = id_opt { entry.0 = id.to_owned(); }
            if let Some(name) = tc["function"]["name"].as_str().filter(|s| !s.is_empty()) {
                if entry.1.is_empty() { entry.1.push_str(name); }
                else if name.starts_with(&entry.1) && name.len() > entry.1.len() { entry.1 = name.to_owned(); }
                else if name != entry.1 { entry.1.push_str(name); }
            }
            if let Some(args) = tc["function"]["arguments"].as_str() { entry.2.push_str(args); }
            else if tc["function"]["arguments"].is_object() { entry.2 = tc["function"]["arguments"].to_string(); }
            if !tc["extra_content"].is_null() { entry.3 = Some(tc["extra_content"].clone()); }
        }
        Ok(false)
    })?;

    ensure!(finish_reason.is_some() || saw_done, "incomplete compat SSE stream");
    ensure!(finish_reason.as_deref() != Some("tool_calls") || !tool_calls.is_empty(), "empty tool_calls with finish_reason=tool_calls");
    if finish_reason.is_none() {
        ensure!(tool_calls.iter().all(|(_, n, a, _)| !n.is_empty() && parse_tool_args_checked(&Value::String(a.clone()), false).1.is_none()), "incomplete compat SSE tool call");
        ensure!(!content.trim().is_empty() || !tool_calls.is_empty() || !reasoning_content.is_empty() || !reasoning_details.is_empty(), "empty or truncated SSE stream");
    }
    let mut msg = json!({"role": role, "content": content});
    if !reasoning_content.is_empty() { msg["reasoning_content"] = json!(reasoning_content); }
    if !reasoning_details.is_empty() { msg["reasoning_details"] = Value::Array(reasoning_details); }
    if !tool_calls.is_empty() {
        msg["tool_calls"] = json!(tool_calls.into_iter().map(|(id, name, args, extra)| {
            let mut obj = json!({"id": id, "type": "function", "function": {"name": name, "arguments": args}});
            if let Some(ec) = extra { obj["extra_content"] = ec; }
            obj
        }).collect::<Vec<_>>());
    }
    let mut out = json!({"choices": [{"index": 0, "message": msg, "finish_reason": finish_reason.unwrap_or_else(|| "stop".into())}]});
    if let Some(u) = usage { out["usage"] = u; }
    Ok(out)
}

pub(super) fn assemble_responses_sse<R: BufRead>(reader: R) -> Result<Value> {
    let mut result: Option<Value> = None;
    for_each_sse_data(reader, |raw| {
        let payload = raw.trim();
        if payload.is_empty() || payload == "[DONE]" { return Ok(false); }
        let ev: Value = serde_json::from_str(payload).with_context(|| "malformed responses SSE JSON chunk")?;
        match ev["type"].as_str() {
            Some("response.completed") if !ev["response"].is_null() => { result = Some(ev["response"].clone()); Ok(true) }
            Some("response.incomplete") if !ev["response"].is_null() => {
                let mut r = ev["response"].clone();
                if let Some(obj) = r.as_object_mut() { obj.insert("_sse_incomplete".into(), json!(true)); }
                result = Some(r);
                Ok(true)
            }
            Some("response.failed") => Err(sse_api_error(&ev["response"]["error"])),
            Some("error") => Err(sse_api_error(ev.get("error").filter(|v| !v.is_null()).unwrap_or(&ev))),
            _ => Ok(false),
        }
    })?;
    result.context("incomplete responses SSE stream")
}

pub(super) const DEFAULT_COMPAT_MAX_OUTPUT_TOKENS: u64 = 24_576;
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum OutputCap { Unset, Explicit(u64), Default(u64) }
impl OutputCap {
    pub(super) fn tokens(self) -> Option<u64> { match self { Self::Unset => None, Self::Explicit(n) | Self::Default(n) => Some(n) } }
    pub(super) fn is_default(self) -> bool { matches!(self, Self::Default(_)) }
}
pub(super) fn parse_max_output_tokens(raw: Option<&str>) -> Option<u64> { raw.and_then(|v| v.trim().parse::<u64>().ok()).filter(|&n| n > 0) }
pub(super) fn max_output_tokens() -> Option<u64> { parse_max_output_tokens(env_str("YOHAKU_MAX_OUTPUT_TOKENS").as_deref()) }
pub(super) fn resolve_output_cap(no_default: bool) -> OutputCap {
    match env_str("YOHAKU_MAX_OUTPUT_TOKENS").and_then(|v| v.trim().parse::<u64>().ok()) {
        Some(0) => OutputCap::Unset,
        Some(n) => OutputCap::Explicit(n),
        None if !no_default => OutputCap::Default(DEFAULT_COMPAT_MAX_OUTPUT_TOKENS),
        None => OutputCap::Unset,
    }
}
pub(super) fn bash_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "command": {"type": "string", "description": "Shell command to run in YOHAKU_WORKSPACE (required for fresh shells; omit when awaiting or killing yielded job-N)"},
            "timeout_s": {"type": "integer", "minimum": 1, "maximum": 3600, "description": "Optional hard-kill timeout in seconds for fresh calls (default 300; lifted if wait_ms exceeds it)"},
            "session": {"type": "string", "description": "Optional persistent shell session name, or yielded job-N returned by a still-running command"},
            "stdin": {"type": "string", "description": "Optional verbatim text written to an active persistent session's stdin"},
            "wait_ms": {"type": "integer", "minimum": 0, "maximum": 3600000, "description": "Optional wait duration in ms (fresh call: default 60000 before yielding, or 120000 when timeout_s>60; job-N: default 60000, 30000 with until, 0 polls immediately; persistent session: default 30000 with until else 2000)"},
            "until": {"description": "Optional substring or array of up to 16 substrings to wake on matching session or job output"},
            "kill": {"type": "boolean", "description": "Optional: terminate the named persistent session or yielded job-N and return remaining output"},
            "max_output_bytes": {"type": "integer", "minimum": 1024, "maximum": 65536, "description": "Optional preview size cap in bytes (default 32768)"},
            "pipefail": {"type": "boolean", "description": "Optional: enable bash pipefail so pipeline exit status reflects failing commands"}
        }
    })
}
pub(super) fn str_or_uuid(v: &Value) -> String { v.as_str().filter(|s| !s.is_empty()).map_or_else(|| format!("call_{}", uuid::Uuid::new_v4().simple()), str::to_owned) }

/// Sound 4-stage RFC-8259 JSON error-correcting decoder (AJEC): exact identity on valid JSON,
/// fallback-only single-pass lexical FST for raw control chars, invalid regex/\u escapes,
/// trailing commas, double-encoded string unwrap, and structured syndrome diagnostic.
/// Never repairs when `truncated` is true (prevents executing partial commands cut off at max_tokens).
pub(super) fn parse_tool_args_checked(val: &Value, truncated: bool) -> (Value, Option<String>) {
    if val.is_object() { return (val.clone(), None); }
    if val.is_null() { return (json!({}), None); }
    let Some(raw) = val.as_str() else {
        let kind = match val { Value::Array(_) => "array", Value::Bool(_) => "boolean", Value::Number(_) => "number", _ => "non-object" };
        return (json!({}), Some(format!("expected JSON object or string arguments, got {kind}")));
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return if truncated { (json!({}), Some("tool arguments were truncated at max_tokens".into())) } else { (json!({}), None) };
    }
    let first_err = match serde_json::from_str::<Value>(trimmed) {
        Ok(Value::Object(m)) => return (Value::Object(m), None),
        Ok(Value::String(inner)) if !truncated => {
            if let Ok(Value::Object(m)) = serde_json::from_str::<Value>(inner.trim()) { return (Value::Object(m), None); }
            if let Some(obj) = ajec_recover_object(&inner, 0) { return (obj, None); }
            "double-encoded string did not contain a JSON object".to_owned()
        }
        Ok(_) => "tool arguments must decode to a JSON object".to_owned(),
        Err(e) => e.to_string(),
    };
    if truncated {
        return (json!({}), Some(format!("tool arguments were truncated at max_tokens ({first_err})")));
    }
    if let Some(obj) = ajec_recover_object(trimmed, 1) { return (obj, None); }
    (json!({}), Some(format!("malformed JSON tool arguments ({first_err}); re-emit valid JSON with properly escaped quotes, newlines, and backslashes")))
}

fn ajec_recover_object(raw: &str, depth: u8) -> Option<Value> {
    let mut s = raw.trim();
    if let Some(rest) = s.strip_prefix("```") {
        let rest = rest.split_once('\n').map_or(rest, |(_, body)| body);
        if let Some(body) = rest.trim_end().strip_suffix("```") { s = body.trim(); }
    }
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len() + 16);
    let (mut in_str, mut esc, mut i) = (false, false, 0usize);
    while i < chars.len() {
        let ch = chars[i];
        if in_str {
            if esc {
                let valid_u = ch == 'u' && i + 4 < chars.len() && chars[i + 1..=i + 4].iter().all(char::is_ascii_hexdigit);
                if !matches!(ch, '"' | '\\' | '/' | 'b' | 'f' | 'n' | 'r' | 't') && !valid_u { out.push('\\'); }
                out.push(ch);
                esc = false;
            } else {
                match ch {
                    '\\' => { out.push('\\'); esc = true; }
                    '"' => { out.push('"'); in_str = false; }
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
                    c => out.push(c),
                }
            }
        } else {
            if ch == ',' {
                let mut j = i + 1;
                while j < chars.len() && chars[j].is_ascii_whitespace() { j += 1; }
                if j < chars.len() && matches!(chars[j], '}' | ']') { i += 1; continue; }
            }
            if ch == '"' { in_str = true; }
            out.push(ch);
        }
        i += 1;
    }
    if in_str { return None; }
    let mut stream = serde_json::Deserializer::from_str(&out).into_iter::<Value>();
    let first = stream.next()?.ok()?;
    let trailing = out[stream.byte_offset()..].trim();
    if !trailing.is_empty() && !trailing.bytes().all(|b| b == b'}') { return None; }
    match first {
        Value::Object(m) => Some(Value::Object(m)),
        Value::String(inner) if depth > 0 => serde_json::from_str::<Value>(inner.trim()).ok().filter(Value::is_object).or_else(|| ajec_recover_object(&inner, depth - 1)),
        _ => None,
    }
}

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

pub fn strip_images_from_history(history: &mut [Value], only_latest: bool) -> usize { strip_images(history, only_latest) }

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
            let mut out = json!({"role": "assistant", "content": msg["content"].as_str().unwrap_or("")});
            if let Some(rc) = msg["reasoning"].as_array().and_then(|a| a.iter().find_map(|r| r["reasoning_content"].as_str().filter(|s| !s.is_empty()))) {
                out["reasoning_content"] = json!(rc);
            }
            if let Some(rd) = msg["reasoning"].as_array().and_then(|a| a.iter().find_map(|r| r["reasoning_details"].as_array().filter(|d| !d.is_empty()))) {
                out["reasoning_details"] = Value::Array(rd.clone());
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

/// Replays assistant items in native provider order while ALWAYS pulling text & tool arguments from
/// the canonical (redacted, post-edit) message fields so stale/unredacted payloads can never leak.
fn replay_ordered_blocks(msg: &Value, is_anthropic: bool) -> Option<Vec<Value>> {
    let order = msg["reasoning"].as_array()?.iter().find_map(|r| r["_order"].as_array()).filter(|a| !a.is_empty())?;
    let calls: HashMap<&str, &Value> = msg["tool_calls"].as_array().into_iter().flatten()
        .filter_map(|c| Some((c["id"].as_str()?, c))).collect();
    let canon_text = msg["content"].as_str().filter(|s| !s.is_empty());
    let mut emitted_text = false;
    let mut emitted_cids: std::collections::HashSet<&str> = std::collections::HashSet::with_capacity(calls.len());
    let mut out = Vec::with_capacity(order.len());
    for entry in order {
        match entry["k"].as_str() {
            Some("r") => if !entry["v"].is_null() { out.push(entry["v"].clone()); },
            Some("t") => if !emitted_text {
                if let Some(t) = canon_text {
                    out.push(if is_anthropic { json!({"type": "text", "text": t}) } else { json!({"role": "assistant", "content": [{"type": "output_text", "text": t}]}) });
                    emitted_text = true;
                }
            },
            Some("c") => {
                let cid = entry["id"].as_str()?;
                if !emitted_cids.insert(cid) { return None; }
                let c = calls.get(cid)?;
                out.push(if is_anthropic {
                    json!({"type": "tool_use", "id": c["id"], "name": c["name"], "input": normalize_tool_args(&c["arguments"])})
                } else {
                    json!({"type": "function_call", "call_id": c["id"], "name": c["name"], "arguments": normalize_tool_args(&c["arguments"]).to_string()})
                });
            }
            _ => return None,
        }
    }
    if emitted_cids.len() != calls.len() || (canon_text.is_some() && !emitted_text) { return None; }
    Some(out)
}

pub(super) fn to_responses_items(msg: &Value, out: &mut Vec<Value>) {
    match msg["role"].as_str() {
        Some("user") => {
            let mut parts = vec![json!({"type": "input_text", "text": msg["content"].as_str().unwrap_or("")})];
            parts.extend(msg["images"].as_array().into_iter().flatten().filter_map(Value::as_str).map(|u| json!({"type": "input_image", "image_url": u})));
            out.push(json!({"role": "user", "content": parts}));
        }
        Some("assistant") => {
            if let Some(ordered) = replay_ordered_blocks(msg, false) { out.extend(ordered); return; }
            out.extend(msg["reasoning"].as_array().into_iter().flatten().filter(|r| r.get("_order").is_none()).cloned());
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
                if let Some(ordered) = replay_ordered_blocks(msg, true) { push(&mut out, "assistant", ordered); continue; }
                let mut blocks: Vec<Value> = msg["reasoning"].as_array().into_iter().flatten().filter(|r| r.get("_order").is_none()).cloned().collect();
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
