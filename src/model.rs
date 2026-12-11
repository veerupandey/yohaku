use crate::session::{env_str, http_model, http_model_stream};
use anyhow::{bail, ensure, Context, Result};
use base64::Engine;
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::BTreeMap, fmt, fs, io::{BufRead, BufReader}, path::Path, thread, time::{Duration, Instant}};

const MAX_INLINE_IMAGE_BYTES: usize = 8 * 1024 * 1024;
const CODEX_URL: &str = "https://chatgpt.com/backend-api/codex/responses";
fn is_codex_url(url: &str) -> bool { url.contains("chatgpt.com/backend-api/codex") }

fn codex_auth() -> Result<(String, String)> {
    let p = env_str("CODEX_HOME").map(std::path::PathBuf::from).unwrap_or_else(|| std::path::PathBuf::from(env_str("HOME").or_else(|| env_str("USERPROFILE")).unwrap_or_default()).join(".codex")).join("auth.json");
    let v: Value = serde_json::from_str(&fs::read_to_string(&p).with_context(|| format!("read {} (run `codex login`)", p.display()))?)?;
    Ok((v["tokens"]["access_token"].as_str().filter(|s| !s.is_empty()).context("missing Codex access_token (run `codex login`)")?.into(), v["tokens"]["account_id"].as_str().filter(|s| !s.is_empty()).context("missing Codex account_id (run `codex login`)")?.into()))
}

#[derive(Debug, Clone)]
pub struct ModelApiError { pub status: u16, pub body: String }
impl fmt::Display for ModelApiError { fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { write!(f, "Model API error ({}): {}", self.status, self.body) } }
impl std::error::Error for ModelApiError {}

impl ModelApiError {
    fn has(&self, keys: &[&str]) -> bool { let b = self.body.to_ascii_lowercase(); keys.iter().any(|k| b.contains(k)) }
    pub fn is_context_overflow(&self) -> bool { self.status == 413 || self.has(&["context_length_exceeded", "maximum context length", "prompt is too long", "exceeded the model's context", "input token count", "context window", "too many tokens"]) }
    pub fn is_image_error(&self) -> bool { matches!(self.status, 400 | 422) && self.has(&["image", "vision", "multimodal", "invalid_image"]) }
    pub fn is_reasoning_error(&self) -> bool { matches!(self.status, 400 | 422) && self.has(&["reasoning", "encrypted", "thinking", "signature", "thought"]) }
    pub fn is_transcript_rejection(&self) -> bool { matches!(self.status, 400 | 422) && !self.is_context_overflow() && !self.has(&["authentication", "api_key", "unauthorized", "permission", "rate_limit", "quota", "model_not_found"]) }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Protocol { OpenAiResponses, OpenAiCompat, Anthropic }
#[derive(Debug, Clone)]
pub struct ProviderConfig { pub protocol: Protocol, pub url: String, pub api_key: String, pub model: String, pub effort: Option<String> }

impl ProviderConfig {
    pub fn from_env() -> Result<Self> { Self::from_lookup(env_str) }

    pub fn from_lookup(env: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let (explicit_url, openai_base, anthropic_base) = (env("YOHAKU_MODEL_URL"), env("OPENAI_BASE_URL"), env("ANTHROPIC_BASE_URL"));
        let (openai_key, anthropic_key, gemini_key) = (env("OPENAI_API_KEY"), env("ANTHROPIC_API_KEY"), env("GEMINI_API_KEY").or_else(|| env("GOOGLE_API_KEY")));
        let (key_ov, model_ov, raw_proto) = (env("YOHAKU_MODEL_KEY"), env("YOHAKU_MODEL_NAME"), env("YOHAKU_MODEL_PROTOCOL"));
        let is_gemini = raw_proto.as_deref() == Some("gemini")
            || (raw_proto.is_none() && explicit_url.is_none() && openai_base.is_none() && openai_key.is_none() && anthropic_key.is_none() && gemini_key.is_some());

        let protocol = match raw_proto.as_deref() {
            Some("openai_responses" | "codex") => Protocol::OpenAiResponses,
            Some("openai_compat" | "gemini") => Protocol::OpenAiCompat,
            Some("anthropic_compat" | "anthropic") => Protocol::Anthropic,
            Some(o) => bail!("Unsupported YOHAKU_MODEL_PROTOCOL: {o}"),
            None if is_gemini || explicit_url.is_some() || openai_base.is_some() => Protocol::OpenAiCompat,
            None if openai_key.is_some() => Protocol::OpenAiResponses,
            None if anthropic_key.is_some() => Protocol::Anthropic,
            None => bail!("Set OPENAI_API_KEY, ANTHROPIC_API_KEY, GEMINI_API_KEY, or OPENAI_BASE_URL + OPENAI_MODEL."),
        };

        let (url, api_key, model) = match protocol {
            Protocol::OpenAiResponses if raw_proto.as_deref() == Some("codex") => (explicit_url.unwrap_or_else(|| CODEX_URL.into()), String::new(), model_ov.or_else(|| env("OPENAI_MODEL")).unwrap_or_else(|| "gpt-6.1-terra".into())),
            Protocol::OpenAiResponses => {
                let url = explicit_url.unwrap_or_else(|| format!("{}/responses", openai_base.as_deref().unwrap_or("https://api.openai.com/v1").trim_end_matches('/')));
                let key = key_ov.or(openai_key).unwrap_or_default();
                ensure!(!key.is_empty() || !url.contains("api.openai.com"), "Set OPENAI_API_KEY");
                (url, key, model_ov.or_else(|| env("OPENAI_MODEL")).unwrap_or_else(|| "gpt-5.4".into()))
            }
            Protocol::OpenAiCompat if is_gemini => {
                let key = key_ov.or(gemini_key).unwrap_or_default();
                ensure!(!key.is_empty(), "Set GEMINI_API_KEY or GOOGLE_API_KEY");
                (explicit_url.unwrap_or_else(|| "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions".into()), key, model_ov.or_else(|| env("GEMINI_MODEL")).unwrap_or_else(|| "gemini-4-hydrogen".into()))
            }
            Protocol::OpenAiCompat => (
                explicit_url.unwrap_or_else(|| format!("{}/chat/completions", openai_base.as_deref().unwrap_or("https://api.openai.com/v1").trim_end_matches('/'))),
                key_ov.or(openai_key).or(gemini_key).unwrap_or_default(),
                model_ov.or_else(|| env("OPENAI_MODEL")).or_else(|| env("GEMINI_MODEL")).context("Set OPENAI_MODEL for openai_compat")?,
            ),
            Protocol::Anthropic => {
                let url = explicit_url.unwrap_or_else(|| format!("{}/messages", anthropic_base.as_deref().unwrap_or("https://api.anthropic.com/v1").trim_end_matches('/')));
                let key = key_ov.or(anthropic_key).unwrap_or_default();
                ensure!(!key.is_empty() || !url.contains("api.anthropic.com"), "Set ANTHROPIC_API_KEY");
                (url, key, model_ov.or_else(|| env("ANTHROPIC_MODEL")).unwrap_or_else(|| "claude-sonnet-4-6".into()))
            }
        };
        let effort = env("YOHAKU_REASONING_EFFORT").filter(|e| !e.eq_ignore_ascii_case("default"));
        Ok(Self { protocol, url, api_key, model, effort })
    }

    pub fn resolve_override(&self, spec: &str) -> Result<Self> { self.resolve_override_in(spec, &crate::session::default_config_dir().join("providers"), env_str) }

    pub fn resolve_override_in(&self, spec: &str, dir: &Path, fallback: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let (target, effort_ov) = spec.trim().split_once('@').map_or((spec.trim(), None), |(t, e)| (t.trim(), Some(e.trim()).filter(|s| !s.is_empty())));
        ensure!(!target.is_empty() || effort_ov.is_some(), "model cannot be empty");
        let mut cfg = if target.is_empty() {
            self.clone()
        } else {
            let (prof, model_ov) = target.split_once(':').map_or((target, None), |(p, m)| (p.trim(), Some(m.trim()).filter(|s| !s.is_empty())));
            let path = dir.join(format!("{prof}.env"));
            if !prof.is_empty() && prof.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')) && path.is_file() {
                let map: BTreeMap<String, String> = fs::read_to_string(&path)?.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#'))
                    .filter_map(|l| l.split_once('=').map(|(k, v)| (k.trim().into(), v.trim().trim_matches('"').trim_matches('\'').into()))).collect();
                let mut c = Self::from_lookup(|k| map.get(k).cloned().filter(|v| !v.is_empty()).or_else(|| k.ends_with("_API_KEY").then(|| fallback(k)).flatten()))?;
                if let Some(m) = model_ov { c.model = m.into(); }
                c
            } else {
                Self { model: target.into(), ..self.clone() }
            }
        };
        if let Some(e) = effort_ov { cfg.effort = (!e.eq_ignore_ascii_case("default")).then(|| e.to_owned()); }
        Ok(cfg)
    }
}

pub fn list_provider_profiles() -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(crate::session::default_config_dir().join("providers")).into_iter().flatten().filter_map(Result::ok)
        .filter(|e| e.path().is_file()).filter_map(|e| e.file_name().to_str()?.strip_suffix(".env").map(str::to_owned)).collect();
    names.sort();
    names
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall { pub id: String, pub name: String, pub arguments: Value }
#[derive(Debug, Clone, Default)]
pub struct Usage { pub input_tokens: u64, pub cached_tokens: u64, pub output_tokens: u64, pub duration_ms: u64 }
#[derive(Debug, Clone)]
pub struct ModelReply { pub text: String, pub tool_calls: Vec<ToolCall>, pub reasoning: Vec<Value>, pub usage: Usage, pub truncated: bool }
pub struct ModelClient { config: ProviderConfig, http: &'static Client }

impl ModelClient {
    pub fn new(config: ProviderConfig) -> Result<Self> { Ok(Self { config, http: http_model() }) }
    pub fn model_name(&self) -> &str { &self.config.model }
    pub fn complete(&self, session_id: &str, system: &str, history: &[Value]) -> Result<ModelReply> { self.complete_with_workspace(session_id, system, history, None) }

    pub fn complete_with_workspace(&self, session_id: &str, system: &str, history: &[Value], workspace: Option<&Path>) -> Result<ModelReply> {
        let resolved = resolve_images_for_request(history, workspace);
        let start = Instant::now();
        let mut reply = match self.config.protocol {
            Protocol::OpenAiResponses => self.call_responses(session_id, system, &resolved)?,
            Protocol::OpenAiCompat => self.call_compat(system, &resolved)?,
            Protocol::Anthropic => self.call_anthropic(system, &resolved)?,
        };
        reply.usage.duration_ms = start.elapsed().as_millis() as u64;
        Ok(reply)
    }

    fn post_json(&self, body: &Value, anthropic: bool) -> Result<Value> {
        let mut last_err = None;
        for attempt in 1..=3u32 {
            let mut req = self.http.post(&self.config.url).json(body);
            if anthropic { req = req.header("x-api-key", &self.config.api_key).header("anthropic-version", "2023-06-01"); }
            else if !self.config.api_key.is_empty() { req = req.bearer_auth(&self.config.api_key); }
            match req.send() {
                Ok(resp) => {
                    let (status, text) = (resp.status(), resp.text().unwrap_or_default());
                    if status.is_success() { return serde_json::from_str(&text).with_context(|| format!("invalid model JSON: {}", &text[..text.len().min(300)])); }
                    let err: anyhow::Error = ModelApiError { status: status.as_u16(), body: text }.into();
                    if !matches!(status.as_u16(), 408 | 429 | 500 | 502 | 503 | 504) || attempt == 3 { return Err(err); }
                    last_err = Some(err);
                }
                Err(err) => { if attempt == 3 { return Err(err).context("model HTTP request failed"); } last_err = Some(err.into()); }
            }
            thread::sleep(Duration::from_secs(u64::from(attempt)));
        }
        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("model HTTP request failed")))
    }

    fn post_stream(&self, body: &Value, assemble: fn(BufReader<reqwest::blocking::Response>) -> Result<Value>) -> Result<Value> {
        let mut last_err = None;
        for attempt in 1..=3u32 {
            let mut req = http_model_stream()
                .post(&self.config.url)
                .header("Accept", "text/event-stream, application/json")
                .json(body);
            if is_codex_url(&self.config.url) {
                let (tok, acc) = codex_auth()?;
                req = req.bearer_auth(&tok).header("ChatGPT-Account-ID", &acc);
            } else if !self.config.api_key.is_empty() { req = req.bearer_auth(&self.config.api_key); }
            match req.send() {
                Ok(resp) => {
                    let status = resp.status();
                    let is_sse = is_codex_url(&self.config.url) || resp.headers().get(reqwest::header::CONTENT_TYPE)
                        .and_then(|v| v.to_str().ok())
                        .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/event-stream"));
                    if status.is_success() {
                        let parsed = if is_sse {
                            assemble(BufReader::new(resp))
                        } else {
                            let text = resp.text().unwrap_or_default();
                            serde_json::from_str(&text).with_context(|| format!("invalid model JSON: {}", &text[..text.len().min(300)]))
                        };
                        match parsed {
                            Ok(val) => return Ok(val),
                            Err(err) if attempt < 3 => { last_err = Some(err); }
                            Err(err) => return Err(err),
                        }
                    } else {
                        let text = resp.text().unwrap_or_default();
                        let err: anyhow::Error = ModelApiError { status: status.as_u16(), body: text }.into();
                        if !matches!(status.as_u16(), 408 | 429 | 500 | 502 | 503 | 504 | 520 | 522 | 524) || attempt == 3 { return Err(err); }
                        last_err = Some(err);
                    }
                }
                Err(err) => { if attempt == 3 { return Err(err).context("model HTTP stream request failed"); } last_err = Some(err.into()); }
            }
            thread::sleep(Duration::from_secs(u64::from(attempt)));
        }
        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("model HTTP stream request failed")))
    }

    fn call_compat(&self, system: &str, history: &[Value]) -> Result<ModelReply> {
        let mut messages = vec![json!({"role": "system", "content": system})];
        messages.extend(history.iter().map(to_compat_msg));
        let use_stream = env_str("YOHAKU_NO_STREAM").as_deref() != Some("1");
        let mut body = json!({
            "model": self.config.model,
            "messages": messages,
            "tools": [{"type": "function", "function": {"name": "bash", "description": "Run bash in YOHAKU_WORKSPACE.", "parameters": bash_schema()}}],
        });
        if let Some(effort) = &self.config.effort { body["reasoning_effort"] = json!(effort); }
        if let Some(max_tok) = max_output_tokens() { body["max_tokens"] = json!(max_tok); }
        let p = if use_stream {
            body["stream"] = json!(true);
            body["stream_options"] = json!({"include_usage": true});
            self.post_stream(&body, assemble_compat_sse)?
        } else {
            self.post_json(&body, false)?
        };
        let msg = &p["choices"].get(0).context("missing choices[0]")?["message"];
        let truncated = p["choices"].get(0).and_then(|c| c["finish_reason"].as_str()) == Some("length");
        let (mut calls, mut reasoning) = (Vec::new(), Vec::new());
        if let Some(rc) = msg["reasoning_content"].as_str().or_else(|| msg["reasoning"].as_str()).filter(|s| !s.is_empty()) {
            reasoning.push(json!({"reasoning_content": rc}));
        }
        for c in msg["tool_calls"].as_array().into_iter().flatten() {
            let id = str_or_uuid(&c["id"]);
            if let Some(sig) = c["extra_content"]["google"]["thought_signature"].as_str() { reasoning.push(json!({"call_id": id, "thought_signature": sig})); }
            calls.push(ToolCall { id, name: c["function"]["name"].as_str().unwrap_or("").into(), arguments: parse_json_str(c["function"]["arguments"].as_str()) });
        }
        Ok(ModelReply {
            text: msg["content"].as_str().unwrap_or("").into(), tool_calls: calls, reasoning,
            usage: Usage { input_tokens: p["usage"]["prompt_tokens"].as_u64().unwrap_or(0), cached_tokens: p["usage"]["prompt_tokens_details"]["cached_tokens"].as_u64().unwrap_or(0), output_tokens: p["usage"]["completion_tokens"].as_u64().unwrap_or(0), duration_ms: 0 },
            truncated,
        })
    }

    fn call_responses(&self, session_id: &str, system: &str, history: &[Value]) -> Result<ModelReply> {
        let mut input = Vec::new();
        for msg in history { to_responses_items(msg, &mut input); }
        let mut body = json!({"model": self.config.model, "instructions": system, "prompt_cache_key": format!("yohaku-{session_id}"), "input": input, "tools": [{"type": "function", "name": "bash", "description": "Run bash in YOHAKU_WORKSPACE.", "parameters": bash_schema()}]});
        if let Some(effort) = &self.config.effort { body["reasoning"] = json!({"effort": effort}); }
        let is_codex = is_codex_url(&self.config.url);
        if is_codex { body["store"] = json!(false); }
        if !is_codex { if let Some(max_tok) = max_output_tokens() { body["max_output_tokens"] = json!(max_tok); } }
        let p = if is_codex || env_str("YOHAKU_NO_STREAM").as_deref() != Some("1") {
            body["stream"] = json!(true);
            self.post_stream(&body, assemble_responses_sse)?
        } else {
            self.post_json(&body, false)?
        };
        let (mut text, mut calls, mut reasoning) = (Vec::new(), Vec::new(), Vec::new());
        for item in p["output"].as_array().into_iter().flatten() {
            match item["type"].as_str() {
                Some("reasoning") => reasoning.push(item.clone()),
                Some("message") => for part in item["content"].as_array().into_iter().flatten() { if let Some(t) = part["text"].as_str() { text.push(t); } },
                Some("function_call") => calls.push(ToolCall { id: str_or_uuid(if item["call_id"].is_string() { &item["call_id"] } else { &item["id"] }), name: item["name"].as_str().unwrap_or("").into(), arguments: parse_json_str(item["arguments"].as_str()) }),
                _ => {}
            }
        }
        Ok(ModelReply {
            text: text.join("\n"), tool_calls: calls, reasoning,
            usage: Usage { input_tokens: p["usage"]["input_tokens"].as_u64().unwrap_or(0), cached_tokens: p["usage"]["input_tokens_details"]["cached_tokens"].as_u64().unwrap_or(0), output_tokens: p["usage"]["output_tokens"].as_u64().unwrap_or(0), duration_ms: 0 },
            truncated: p["status"].as_str() == Some("incomplete"),
        })
    }

    fn call_anthropic(&self, system: &str, history: &[Value]) -> Result<ModelReply> {
        let mut messages = to_anthropic_msgs(history);
        if let Some(b) = messages.last_mut().and_then(|m| m["content"].as_array_mut()).and_then(|a| a.last_mut()) { b["cache_control"] = json!({"type": "ephemeral"}); }
        let p = self.post_json(&json!({"model": self.config.model, "max_tokens": max_output_tokens().unwrap_or(8192), "system": [{"type": "text", "text": system, "cache_control": {"type": "ephemeral"}}], "messages": messages, "tools": [{"name": "bash", "description": "Run bash in YOHAKU_WORKSPACE.", "input_schema": bash_schema()}]}), true)?;
        let (mut text, mut calls, mut reasoning) = (Vec::new(), Vec::new(), Vec::new());
        for block in p["content"].as_array().into_iter().flatten() {
            match block["type"].as_str() {
                Some("thinking" | "redacted_thinking") => reasoning.push(block.clone()),
                Some("text") => if let Some(t) = block["text"].as_str() { text.push(t); },
                Some("tool_use") => calls.push(ToolCall { id: str_or_uuid(&block["id"]), name: block["name"].as_str().unwrap_or("").into(), arguments: block["input"].clone() }),
                _ => {}
            }
        }
        let (input, cached) = (p["usage"]["input_tokens"].as_u64().unwrap_or(0), p["usage"]["cache_read_input_tokens"].as_u64().unwrap_or(0));
        Ok(ModelReply { text: text.join("\n"), tool_calls: calls, reasoning, usage: Usage { input_tokens: input + cached, cached_tokens: cached, output_tokens: p["usage"]["output_tokens"].as_u64().unwrap_or(0), duration_ms: 0 }, truncated: p["stop_reason"].as_str() == Some("max_tokens") })
    }
}

fn assemble_compat_sse<R: BufRead>(mut reader: R) -> Result<Value> {
    let mut line = String::new();
    let mut content = String::new();
    let mut reasoning_content = String::new();
    let mut role = String::from("assistant");
    let mut finish_reason: Option<String> = None;
    let mut usage: Option<Value> = None;
    // index -> (id, name, arguments, extra_content)
    let mut tool_calls: BTreeMap<usize, (String, String, String, Option<Value>)> = BTreeMap::new();

    loop {
        line.clear();
        let n = reader.read_line(&mut line).context("read SSE chunk")?;
        if n == 0 { break; }
        let trimmed = line.trim();
        let Some(payload) = trimmed.strip_prefix("data:").map(str::trim) else { continue };
        if payload == "[DONE]" { break; }
        let Ok(chunk) = serde_json::from_str::<Value>(payload) else { continue };
        if !chunk["error"].is_null() { bail!("compat stream error: {}", chunk["error"]); }
        if !chunk["usage"].is_null() { usage = Some(chunk["usage"].clone()); }
        let Some(c0) = chunk["choices"].as_array().and_then(|a| a.first()) else { continue };
        if let Some(fr) = c0["finish_reason"].as_str() { finish_reason = Some(fr.to_owned()); }
        let delta = &c0["delta"];
        if let Some(r) = delta["role"].as_str() { role = r.to_owned(); }
        if let Some(t) = delta["content"].as_str() { content.push_str(t); }
        if let Some(rc) = delta["reasoning_content"].as_str().or_else(|| delta["reasoning"].as_str()) { reasoning_content.push_str(rc); }
        for tc in delta["tool_calls"].as_array().into_iter().flatten() {
            let idx = tc["index"].as_u64().unwrap_or(0) as usize;
            let entry = tool_calls.entry(idx).or_insert_with(|| (String::new(), String::new(), String::new(), None));
            if let Some(id) = tc["id"].as_str().filter(|s| !s.is_empty()) { entry.0 = id.to_owned(); }
            if let Some(name) = tc["function"]["name"].as_str() { entry.1.push_str(name); }
            if let Some(args) = tc["function"]["arguments"].as_str() { entry.2.push_str(args); }
            if !tc["extra_content"].is_null() { entry.3 = Some(tc["extra_content"].clone()); }
        }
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

fn assemble_responses_sse<R: BufRead>(mut reader: R) -> Result<Value> {
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line).context("read SSE chunk")? == 0 { break; }
        let Some(payload) = line.trim().strip_prefix("data:").map(str::trim) else { continue };
        let Ok(ev) = serde_json::from_str::<Value>(payload) else { continue };
        match ev["type"].as_str() {
            Some("response.completed" | "response.incomplete") if !ev["response"].is_null() => return Ok(ev["response"].clone()),
            Some("response.failed") => bail!("responses stream failed: {}", ev["response"]["error"]),
            Some("error") => bail!("responses stream error: {}", ev.get("error").filter(|v| !v.is_null()).unwrap_or(&ev)),
            _ => {}
        }
    }
    bail!("incomplete responses SSE stream")
}

fn parse_max_output_tokens(raw: Option<&str>) -> Option<u64> { raw.and_then(|v| v.trim().parse::<u64>().ok()).filter(|&n| n > 0) }
fn max_output_tokens() -> Option<u64> { parse_max_output_tokens(env_str("YOHAKU_MAX_OUTPUT_TOKENS").as_deref()) }
fn bash_schema() -> Value { json!({"type": "object", "properties": {"command": {"type": "string"}, "timeout_s": {"type": "integer", "minimum": 1, "maximum": 3600}}, "required": ["command"], "additionalProperties": false}) }
fn str_or_uuid(v: &Value) -> String { v.as_str().map(str::to_owned).unwrap_or_else(|| format!("call_{}", uuid::Uuid::new_v4().simple())) }
fn parse_json_str(s: Option<&str>) -> Value { s.and_then(|raw| serde_json::from_str(raw).ok()).unwrap_or_else(|| json!({})) }

pub fn strip_images_from_history(history: &mut [Value]) -> usize {
    let mut removed = 0;
    for obj in history.iter_mut().filter_map(Value::as_object_mut) {
        if let Some(n) = obj.get("images").and_then(Value::as_array).map(Vec::len).filter(|&n| n > 0) {
            obj.remove("images");
            removed += n;
            append_msg_note(obj, "[harness: removed image attachment rejected by API]");
        }
    }
    removed
}

fn append_msg_note(obj: &mut serde_json::Map<String, Value>, note: &str) {
    let prev = obj.get("content").and_then(Value::as_str).unwrap_or("");
    obj.insert("content".into(), json!(if prev.is_empty() { note.to_owned() } else { format!("{prev}\n{note}") }));
}

fn resolve_images_for_request(history: &[Value], workspace: Option<&Path>) -> Vec<Value> {
    history.iter().map(|msg| {
        let Some(imgs) = msg.get("images").and_then(Value::as_array).filter(|a| !a.is_empty()) else { return msg.clone(); };
        let (mut resolved, mut warns) = (Vec::with_capacity(imgs.len()), Vec::new());
        for raw in imgs.iter().filter_map(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
            if raw.starts_with("data:") || raw.starts_with("http://") || raw.starts_with("https://") { resolved.push(json!(raw)); continue; }
            let p = Path::new(raw);
            let full = if p.is_absolute() { p.to_path_buf() } else { workspace.map_or_else(|| p.to_path_buf(), |ws| ws.join(p)) };
            match fs::metadata(&full).map_err(|e| format!("not readable ({e})"))
                .and_then(|m| if m.len() as usize > MAX_INLINE_IMAGE_BYTES { Err(format!("exceeds {} MB", MAX_INLINE_IMAGE_BYTES / (1024 * 1024))) } else { fs::read(&full).map_err(|e| format!("read failed ({e})")) })
                .and_then(|b| encode_image_bytes(&b, &full.to_string_lossy(), "").ok_or_else(|| "unsupported format".into()))
            {
                Ok(url) => resolved.push(json!(url)),
                Err(e) => warns.push(format!("[harness: skipped image '{raw}': {e}]")),
            }
        }
        let mut cloned = msg.clone();
        if let Some(obj) = cloned.as_object_mut() {
            if resolved.is_empty() { obj.remove("images"); } else { obj.insert("images".into(), Value::Array(resolved)); }
            if !warns.is_empty() { append_msg_note(obj, &warns.join("\n")); }
        }
        cloned
    }).collect()
}

pub fn encode_image_bytes(bytes: &[u8], name: &str, mime_hint: &str) -> Option<String> {
    let lower = name.to_ascii_lowercase();
    let mime = if bytes.starts_with(&[0x89, 0x50, 0x4e, 0x47]) { "image/png" }
        else if bytes.starts_with(&[0xff, 0xd8, 0xff]) { "image/jpeg" }
        else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") || mime_hint.eq_ignore_ascii_case("image/gif") || lower.ends_with(".gif") { "image/gif" }
        else if (bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP") || mime_hint.eq_ignore_ascii_case("image/webp") || lower.ends_with(".webp") { "image/webp" }
        else if lower.ends_with(".png") { "image/png" }
        else if lower.ends_with(".jpg") || lower.ends_with(".jpeg") { "image/jpeg" }
        else { return None };
    Some(format!("data:{mime};base64,{}", base64::engine::general_purpose::STANDARD.encode(bytes)))
}

fn to_compat_msg(msg: &Value) -> Value {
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
                    let mut w = json!({"id": c["id"], "type": "function", "function": {"name": c["name"], "arguments": c["arguments"].to_string()}});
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

fn to_responses_items(msg: &Value, out: &mut Vec<Value>) {
    match msg["role"].as_str() {
        Some("user") => {
            let mut parts = vec![json!({"type": "input_text", "text": msg["content"].as_str().unwrap_or("")})];
            parts.extend(msg["images"].as_array().into_iter().flatten().filter_map(Value::as_str).map(|u| json!({"type": "input_image", "image_url": u})));
            out.push(json!({"role": "user", "content": parts}));
        }
        Some("assistant") => {
            out.extend(msg["reasoning"].as_array().into_iter().flatten().cloned());
            if let Some(t) = msg["content"].as_str().filter(|s| !s.is_empty()) { out.push(json!({"role": "assistant", "content": [{"type": "output_text", "text": t}]})); }
            for c in msg["tool_calls"].as_array().into_iter().flatten() { out.push(json!({"type": "function_call", "call_id": c["id"], "name": c["name"], "arguments": c["arguments"].to_string()})); }
        }
        Some("tool") => out.push(json!({"type": "function_call_output", "call_id": msg["tool_call_id"], "output": msg["content"].as_str().unwrap_or("")})),
        _ => {}
    }
}

fn to_anthropic_msgs(history: &[Value]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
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
                for c in msg["tool_calls"].as_array().into_iter().flatten() { blocks.push(json!({"type": "tool_use", "id": c["id"], "name": c["name"], "input": c["arguments"]})); }
                if !blocks.is_empty() { push(&mut out, "assistant", blocks); }
            }
            Some("tool") => push(&mut out, "user", vec![json!({"type": "tool_result", "tool_use_id": msg["tool_call_id"], "content": msg["content"].as_str().unwrap_or("")})]),
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_provider_from_env() {
        assert_eq!(ProviderConfig::from_lookup(|k| (k == "OPENAI_API_KEY").then(|| "sk-t".into())).unwrap().protocol, Protocol::OpenAiResponses);
        assert_eq!(ProviderConfig::from_lookup(|k| (k == "ANTHROPIC_API_KEY").then(|| "sk-a".into())).unwrap().protocol, Protocol::Anthropic);
        let cfg = ProviderConfig::from_lookup(|k| match k { "OPENAI_BASE_URL" => Some("http://127.0.0.1:8080/v1".into()), "OPENAI_MODEL" => Some("qwen3".into()), _ => None }).unwrap();
        assert_eq!((cfg.protocol, cfg.url.as_str()), (Protocol::OpenAiCompat, "http://127.0.0.1:8080/v1/chat/completions"));
        let gem = ProviderConfig::from_lookup(|k| (k == "GEMINI_API_KEY").then(|| "AIza-t".into())).unwrap();
        assert_eq!((gem.protocol, gem.model.as_str()), (Protocol::OpenAiCompat, "gemini-4-hydrogen"));
        assert!(gem.url.contains("generativelanguage.googleapis.com"));
        let cdx = ProviderConfig::from_lookup(|k| (k == "YOHAKU_MODEL_PROTOCOL").then(|| "codex".into())).unwrap();
        assert_eq!((&cdx.protocol, cdx.url.as_str(), cdx.model.as_str()), (&Protocol::OpenAiResponses, CODEX_URL, "gpt-6.1-terra"));
        let wire = to_compat_msg(&json!({"role": "assistant", "content": "", "tool_calls": [{"id": "c1", "name": "bash", "arguments": {"command": "ls"}}], "reasoning": [{"reasoning_content": "step 1"}, {"call_id": "c1", "thought_signature": "sig_gem_1"}]}));
        assert_eq!(wire["reasoning_content"], "step 1");
        assert_eq!(wire["tool_calls"][0]["extra_content"]["google"]["thought_signature"], "sig_gem_1");

        let dir = std::env::temp_dir().join(format!("yh-prov-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("gemini.env"), "YOHAKU_MODEL_PROTOCOL=gemini\nGEMINI_API_KEY=AIza-p\nGEMINI_MODEL=gemini-4-hydrogen\nYOHAKU_REASONING_EFFORT=medium\n").unwrap();
        fs::write(dir.join("cmd.env"), "OPENAI_BASE_URL=https://api.commandcode.ai/v1\nOPENAI_API_KEY=cc-1\nOPENAI_MODEL=deepseek/deepseek-v4.1-flash\n").unwrap();
        let g = cdx.resolve_override_in("gemini:gemini-4-carbon", &dir, |_| None).unwrap();
        assert_eq!((g.model.as_str(), g.effort.as_deref()), ("gemini-4-carbon", Some("medium")));
        assert_eq!(cdx.resolve_override_in("cmd:recursive/flint-v1.1:free@low", &dir, |_| None).unwrap().effort.as_deref(), Some("low"));
        assert_eq!(cdx.resolve_override_in("@high", &dir, |_| None).unwrap().effort.as_deref(), Some("high"));
        assert_eq!(cdx.resolve_override_in("gpt-6.1-sol@default", &dir, |_| None).unwrap().effort, None);
        assert_eq!(parse_max_output_tokens(Some(" 4096 ")), Some(4096));
        assert_eq!(parse_max_output_tokens(Some("0")), None);
        assert_eq!(parse_max_output_tokens(Some("abc")), None);
        assert_eq!(parse_max_output_tokens(None), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn assembles_compat_sse_stream() {
        let sse = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"reasoning_content\":\"think \"}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"more\",\"content\":\"Running \"}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"cmd\",\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"bash\",\"arguments\":\"{\\\"command\\\":\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"echo hi\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":120,\"completion_tokens\":18,\"prompt_tokens_details\":{\"cached_tokens\":64}}}\n\n",
            "data: [DONE]\n"
        );
        let assembled = assemble_compat_sse(std::io::Cursor::new(sse)).unwrap();
        let msg = &assembled["choices"][0]["message"];
        assert_eq!(msg["reasoning_content"], "think more");
        assert_eq!(msg["content"], "Running cmd");
        assert_eq!(msg["tool_calls"][0]["id"], "call_1");
        assert_eq!(msg["tool_calls"][0]["function"]["name"], "bash");
        assert_eq!(msg["tool_calls"][0]["function"]["arguments"], "{\"command\":\"echo hi\"}");
        assert_eq!(assembled["usage"]["prompt_tokens"], 120);
        assert_eq!(assembled["usage"]["prompt_tokens_details"]["cached_tokens"], 64);

        assert!(assemble_compat_sse(std::io::Cursor::new("data: [DONE]\n")).is_err());
        assert!(assemble_compat_sse(std::io::Cursor::new("data: {\"error\":{\"message\":\"upstream drop\"}}\n\ndata: [DONE]\n")).is_err());
        let len_only = assemble_compat_sse(std::io::Cursor::new("data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"partial\"},\"finish_reason\":\"length\"}]}\n\ndata: [DONE]\n")).unwrap();
        assert_eq!(len_only["choices"][0]["finish_reason"], "length");
    }

    #[test]
    fn assembles_responses_sse_stream() {
        let sse = concat!(
            "event: response.created\n",
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\",\"status\":\"in_progress\"}}\n\n",
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"hi\"}]}],\"usage\":{\"input_tokens\":80,\"output_tokens\":5,\"input_tokens_details\":{\"cached_tokens\":32}}}}\n\n"
        );
        let completed = assemble_responses_sse(std::io::Cursor::new(sse)).unwrap();
        assert_eq!(completed["output"][0]["content"][0]["text"], "hi");
        assert_eq!(completed["usage"]["input_tokens"], 80);
        assert_eq!(completed["usage"]["input_tokens_details"]["cached_tokens"], 32);

        let incomplete = "data: {\"type\":\"response.incomplete\",\"response\":{\"status\":\"incomplete\",\"output\":[]}}\n\n";
        assert_eq!(assemble_responses_sse(std::io::Cursor::new(incomplete)).unwrap()["status"], "incomplete");

        let failed = "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"message\":\"boom\"}}}\n\n";
        assert!(assemble_responses_sse(std::io::Cursor::new(failed)).is_err());

        let truncated = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\n";
        assert!(assemble_responses_sse(std::io::Cursor::new(truncated)).is_err());
    }
}
