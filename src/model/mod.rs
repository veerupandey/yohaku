mod profiles;
mod wire;
#[cfg(test)]
mod tests;

pub use profiles::{active_profile_in, build_profile_env_lines, codex_auth_path, has_saved_profile, list_provider_profiles, normalize_model_switch, normalize_model_switch_in, providers_dir, remove_provider_profile, save_provider_profile, split_model_spec, summarize_provider_profiles, switch_model_override, validate_base_url, validate_profile_name, OLLAMA_URL, OPENROUTER_URL};
pub use wire::{detect_image_mime_ext, encode_image_bytes, strip_images_from_history, strip_latest_images_from_history, MAX_INLINE_IMAGE_BYTES};

use crate::session::{env_str, floor_char_boundary, http_model, http_model_stream, Pricing};
use anyhow::{bail, ensure, Context, Result};
use profiles::{codex_auth, is_codex_url, url_has_host, validate_effort, CODEX_URL};
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::HashMap, fmt, io::BufReader, path::Path, sync::atomic::{AtomicBool, Ordering}, thread, time::{Duration, Instant}};
use wire::{
    assemble_compat_sse, assemble_responses_sse, bash_schema, max_output_tokens, parse_tool_args_checked,
    resolve_images_for_request, str_or_uuid, to_anthropic_msgs, to_compat_msg, to_responses_items,
};

#[derive(Debug, Clone)]
pub struct ModelApiError { pub status: u16, pub body: String, pub retry_after_s: Option<u64> }
impl fmt::Display for ModelApiError { fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { write!(f, "Model API error ({}): {}", self.status, self.body) } }
impl std::error::Error for ModelApiError {}

pub(super) const CONTEXT_HINTS: &[&str] = &["context_length_exceeded", "context_length", "maximum context", "prompt is too long", "exceeded the model's context", "input token count", "context window", "too many tokens", "context budget"];
pub(super) const POLICY_HINTS: &[&str] = &["policy", "safety", "content_filter", "content filter", "moderation", "violation", "prohibited", "refused", "blocked"];
pub(super) const RATE_LIMIT_HINTS: &[&str] = &["per minute", "per_minute", "per-minute", "per second", "per_second", "per-second", "requests per", "requests_per", "tokens per", "tokens_per", "rate_limit", "rate limit", "too_many_requests", "too many requests"];
pub(super) const QUOTA_HINTS: &[&str] = &["insufficient_quota", "quota_exceeded", "quota exceeded", "billing_hard_limit", "project_spend_limit", "organization_spend_limit", "api_key_spend_limit", "spend_limit", "spending_limit", "credit balance", "insufficient credit", "out of credit", "payment required", "usage_limit_reached", "exceeded your current quota", "plan_limit", "billing_not_active"];

impl ModelApiError {
    fn has(&self, keys: &[&str]) -> bool { let b = self.body.to_ascii_lowercase(); keys.iter().any(|k| b.contains(k)) }
    pub fn is_context_overflow(&self) -> bool { self.status == 413 || (matches!(self.status, 400 | 422) && self.has(CONTEXT_HINTS)) }
    pub fn is_image_error(&self) -> bool { matches!(self.status, 400 | 422) && self.has(&["image", "vision", "multimodal", "invalid_image"]) }
    pub fn is_reasoning_error(&self) -> bool { matches!(self.status, 400 | 422) && self.has(&["reasoning", "encrypted", "thinking", "signature", "thought"]) }
    pub fn is_policy_rejection(&self) -> bool { matches!(self.status, 400 | 403) && self.has(POLICY_HINTS) }
    pub fn is_quota_exhausted(&self) -> bool {
        if self.status == 402 { return true; }
        if !matches!(self.status, 400 | 401 | 403 | 429) || self.is_context_overflow() || self.is_policy_rejection() { return false; }
        if self.status == 429 && self.has(RATE_LIMIT_HINTS) { return false; }
        self.has(QUOTA_HINTS)
    }
    pub fn is_rate_limited(&self) -> bool { self.status == 429 && !self.is_quota_exhausted() }
    pub fn is_auth_error(&self) -> bool { self.status == 401 || (self.status == 403 && !self.is_policy_rejection() && !self.is_quota_exhausted()) }
    pub fn is_failover_eligible(&self) -> bool {
        !self.is_context_overflow() && !self.is_image_error() && !self.is_reasoning_error() && !self.is_policy_rejection()
            && (self.is_quota_exhausted() || self.is_rate_limited() || self.is_auth_error() || matches!(self.status, 502 | 503 | 504 | 529))
    }
    pub fn is_transcript_rejection(&self) -> bool { matches!(self.status, 400 | 422) && !self.is_context_overflow() && !self.is_quota_exhausted() && !self.is_policy_rejection() && !self.has(&["authentication", "api_key", "unauthorized", "permission", "rate_limit", "quota", "model_not_found"]) }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Protocol { OpenAiResponses, OpenAiCompat, Anthropic }
#[derive(Debug, Clone)]
pub struct ProviderConfig {
    pub protocol: Protocol, pub url: String, pub api_key: String, pub model: String, pub effort: Option<String>,
    pub context_window: Option<u64>, pub pricing: Pricing,
}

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
            None => bail!("Set YOHAKU_MODEL_NAME (plus OPENAI_API_KEY, ANTHROPIC_API_KEY, GEMINI_API_KEY, or OPENAI_BASE_URL)."),
        };

        let (url, api_key, model) = match protocol {
            Protocol::OpenAiResponses if raw_proto.as_deref() == Some("codex") => (explicit_url.unwrap_or_else(|| CODEX_URL.into()), String::new(), model_ov.or_else(|| env("OPENAI_MODEL")).context("Set YOHAKU_MODEL_NAME or OPENAI_MODEL (or pass --model)")?),
            Protocol::OpenAiResponses => {
                let (url, key) = (explicit_url.unwrap_or_else(|| format!("{}/responses", openai_base.as_deref().unwrap_or("https://api.openai.com/v1").trim_end_matches('/'))), key_ov.or(openai_key).unwrap_or_default());
                ensure!(!key.is_empty() || !url_has_host(&url, "api.openai.com"), "Set OPENAI_API_KEY");
                (url, key, model_ov.or_else(|| env("OPENAI_MODEL")).context("Set YOHAKU_MODEL_NAME or OPENAI_MODEL (or pass --model)")?)
            }
            Protocol::OpenAiCompat if is_gemini => {
                let key = key_ov.or(gemini_key).unwrap_or_default();
                ensure!(!key.is_empty(), "Set GEMINI_API_KEY or GOOGLE_API_KEY");
                (explicit_url.unwrap_or_else(|| "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions".into()), key, model_ov.or_else(|| env("GEMINI_MODEL")).context("Set YOHAKU_MODEL_NAME or GEMINI_MODEL (or pass --model)")?)
            }
            Protocol::OpenAiCompat => {
                let url = explicit_url.unwrap_or_else(|| format!("{}/chat/completions", openai_base.as_deref().unwrap_or("https://api.openai.com/v1").trim_end_matches('/')));
                let key = key_ov.or(openai_key).or_else(|| url_has_host(&url, "generativelanguage.googleapis.com").then_some(gemini_key).flatten()).unwrap_or_default();
                ensure!(!key.is_empty() || !url_has_host(&url, "api.openai.com"), "Set OPENAI_API_KEY (or OPENAI_BASE_URL for local endpoints)");
                (url, key, model_ov.or_else(|| env("OPENAI_MODEL")).or_else(|| env("GEMINI_MODEL")).context("Set YOHAKU_MODEL_NAME or OPENAI_MODEL (or pass --model)")?)
            }
            Protocol::Anthropic => {
                let (url, key) = (explicit_url.unwrap_or_else(|| format!("{}/messages", anthropic_base.as_deref().unwrap_or("https://api.anthropic.com/v1").trim_end_matches('/'))), key_ov.or(anthropic_key).unwrap_or_default());
                ensure!(!key.is_empty() || !url_has_host(&url, "api.anthropic.com"), "Set ANTHROPIC_API_KEY");
                (url, key, model_ov.or_else(|| env("ANTHROPIC_MODEL")).context("Set YOHAKU_MODEL_NAME or ANTHROPIC_MODEL (or pass --model)")?)
            }
        };
        let effort = env("YOHAKU_REASONING_EFFORT").as_deref().map(validate_effort).transpose()?.flatten().map(str::to_owned);
        let parse_u64 = |k: &str| env(k).and_then(|s| s.trim().parse::<u64>().ok());
        let pricing = Pricing::from_lookup(&env);
        Ok(Self { protocol, url, api_key, model, effort, context_window: parse_u64("YOHAKU_CONTEXT_WINDOW").filter(|&n| n >= 4_000), pricing })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String, pub name: String, pub arguments: Value,
    #[serde(skip)] pub parse_error: Option<String>,
}
#[derive(Debug, Clone, Default)]
pub struct Usage { pub input_tokens: u64, pub cache_creation_tokens: u64, pub cached_tokens: u64, pub output_tokens: u64, pub duration_ms: u64 }
#[derive(Debug, Clone)]
pub struct ModelReply { pub text: String, pub tool_calls: Vec<ToolCall>, pub reasoning: Vec<Value>, pub usage: Usage, pub truncated: bool }
pub struct ModelClient { config: ProviderConfig, http: &'static Client, compat_no_cache_key: AtomicBool }

type SseAssembler = fn(BufReader<reqwest::blocking::Response>) -> Result<Value>;

/// Command Code Provider API requires one stable ID per conversation (printable ASCII, <=256 chars); harmless elsewhere.
pub(crate) const SESSION_HEADER: &str = "CommandCode-Session-Id";
pub(crate) fn conversation_id(session_id: &str) -> String {
    let raw = if session_id.starts_with("yohaku-") { session_id.to_owned() } else { format!("yohaku-{session_id}") };
    raw.chars().map(|c| if c.is_ascii_graphic() { c } else { '_' }).take(256).collect()
}

impl ModelClient {
    pub fn new(config: ProviderConfig) -> Result<Self> { Ok(Self { config, http: http_model(), compat_no_cache_key: AtomicBool::new(false) }) }
    pub fn model_name(&self) -> &str { &self.config.model }
    pub fn config(&self) -> &ProviderConfig { &self.config }

    pub fn complete_with_workspace(&self, session_id: &str, system: &str, history: &[Value], workspace: Option<&Path>) -> Result<ModelReply> {
        self.complete_with_cache(session_id, system, history, workspace, None)
    }

    fn call_once(&self, session_id: &str, system: &str, history: &[Value], effort: Option<&str>, fast_failover: bool) -> Result<ModelReply> {
        match self.config.protocol {
            Protocol::OpenAiResponses => self.call_responses(session_id, system, history, effort, fast_failover),
            Protocol::OpenAiCompat => self.call_compat(session_id, system, history, effort, fast_failover),
            Protocol::Anthropic => self.call_anthropic(session_id, system, history, effort, fast_failover),
        }
    }

    pub fn complete_with_cache(&self, session_id: &str, system: &str, history: &[Value], workspace: Option<&Path>, image_cache: Option<&mut HashMap<String, String>>) -> Result<ModelReply> {
        self.complete_with_options(session_id, system, history, workspace, image_cache, false)
    }

    pub fn complete_with_options(&self, session_id: &str, system: &str, history: &[Value], workspace: Option<&Path>, image_cache: Option<&mut HashMap<String, String>>, fast_failover: bool) -> Result<ModelReply> {
        self.complete_with_effort(session_id, system, history, workspace, image_cache, fast_failover, None)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn complete_with_effort(&self, session_id: &str, system: &str, history: &[Value], workspace: Option<&Path>, image_cache: Option<&mut HashMap<String, String>>, fast_failover: bool, effort_override: Option<Option<&str>>) -> Result<ModelReply> {
        let resolved = resolve_images_for_request(history, workspace, image_cache);
        let start = Instant::now();
        let has_reasoning = resolved.iter().any(|m| m["reasoning"].as_array().is_some_and(|a| !a.is_empty()));
        let effort = effort_override.unwrap_or(self.config.effort.as_deref());
        let mut reply = match self.call_once(session_id, system, &resolved, effort, fast_failover) {
            Ok(r) => r,
            Err(e) if effort.is_some() && !has_reasoning && e.downcast_ref::<ModelApiError>().is_some_and(ModelApiError::is_reasoning_error) => self.call_once(session_id, system, &resolved, None, fast_failover)?,
            Err(e) => return Err(e),
        };
        reply.usage.duration_ms = start.elapsed().as_millis() as u64;
        Ok(reply)
    }

    fn post(&self, session_id: &str, body: &Value, anthropic: bool, stream: Option<SseAssembler>, fast_failover: bool) -> Result<Value> {
        let (mut last_err, sid) = (None, conversation_id(session_id));
        for attempt in 1..=3u32 {
            let client = if stream.is_some() { http_model_stream() } else { self.http };
            let mut req = client.post(&self.config.url).json(body).header(SESSION_HEADER, &sid);
            if stream.is_some() { req = req.header("Accept", "text/event-stream, application/json"); }
            if anthropic { req = req.header("x-api-key", &self.config.api_key).header("anthropic-version", "2023-06-01"); }
            else if is_codex_url(&self.config.url) { let (tok, acc) = codex_auth()?; req = req.bearer_auth(&tok).header("ChatGPT-Account-ID", &acc); }
            else if !self.config.api_key.is_empty() { req = req.bearer_auth(&self.config.api_key); }
            let mut sleep_s = u64::from(attempt);
            match req.send() {
                Ok(resp) => {
                    let status = resp.status();
                    let retry_after_s = resp.headers().get(reqwest::header::RETRY_AFTER).and_then(|v| v.to_str().ok()).and_then(|s| s.trim().parse::<u64>().ok());
                    if let Some(ra) = retry_after_s { sleep_s = ra.clamp(1, 30); }
                    let is_sse = stream.is_some() && (is_codex_url(&self.config.url)
                        || resp.headers().get(reqwest::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).is_some_and(|ct| ct.to_ascii_lowercase().contains("text/event-stream")));
                    if status.is_success() {
                        let parsed = if let (Some(assemble), true) = (stream, is_sse) {
                            assemble(BufReader::new(resp))
                        } else {
                            let text = resp.text().unwrap_or_default();
                            serde_json::from_str(&text).with_context(|| format!("invalid model JSON: {}", &text[..floor_char_boundary(&text, 300)]))
                        };
                        match parsed {
                            Ok(val) => return Ok(val),
                            Err(err) if err.downcast_ref::<ModelApiError>().is_some_and(|e| e.is_quota_exhausted() || e.is_policy_rejection() || e.is_auth_error() || e.is_context_overflow() || (fast_failover && e.is_failover_eligible())) => return Err(err),
                            Err(err) if stream.is_some() && attempt < 3 => { last_err = Some(err); }
                            Err(err) => return Err(err),
                        }
                    } else {
                        let api_err = ModelApiError { status: status.as_u16(), body: resp.text().unwrap_or_default(), retry_after_s };
                        let retryable = !(api_err.is_quota_exhausted() || (fast_failover && api_err.is_failover_eligible())) && matches!(status.as_u16(), 408 | 429 | 500 | 502 | 503 | 504 | 520 | 522 | 524 | 529);
                        let err: anyhow::Error = api_err.into();
                        if !retryable || attempt == 3 { return Err(err); }
                        last_err = Some(err);
                    }
                }
                Err(err) => { if attempt == 3 { return Err(err).context("model HTTP request failed"); } last_err = Some(err.into()); }
            }
            thread::sleep(Duration::from_secs(sleep_s));
        }
        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("model HTTP request failed")))
    }

    fn call_compat(&self, session_id: &str, system: &str, history: &[Value], effort: Option<&str>, fast_failover: bool) -> Result<ModelReply> {
        let mut messages = Vec::with_capacity(history.len() + 1);
        messages.push(json!({"role": "system", "content": system}));
        messages.extend(history.iter().map(to_compat_msg));
        let mut body = json!({"model": self.config.model, "messages": messages, "tools": [{"type": "function", "function": {"name": "bash", "description": "Run bash in YOHAKU_WORKSPACE.", "parameters": bash_schema()}}]});
        let sent_cache_key = !self.compat_no_cache_key.load(Ordering::Relaxed) && !url_has_host(&self.config.url, "generativelanguage.googleapis.com");
        if sent_cache_key { body["prompt_cache_key"] = json!(conversation_id(session_id)); }
        if let Some(effort) = effort { body["reasoning_effort"] = json!(effort); }
        if let Some(max_tok) = max_output_tokens() { body["max_tokens"] = json!(max_tok); }
        let stream = (env_str("YOHAKU_NO_STREAM").as_deref() != Some("1")).then_some(assemble_compat_sse as SseAssembler);
        if stream.is_some() { body["stream"] = json!(true); body["stream_options"] = json!({"include_usage": true}); }
        let mut retried_without_cache_key = false;
        let p = match self.post(session_id, &body, false, stream, fast_failover) {
            Ok(v) => v,
            Err(e) if sent_cache_key && e.downcast_ref::<ModelApiError>().is_some_and(|ae| {
                matches!(ae.status, 400 | 422) && !ae.is_reasoning_error() && ae.has(&["prompt_cache_key", "extra_forbidden", "unrecognized", "unknown field", "additional properties"])
            }) => {
                if let Some(obj) = body.as_object_mut() { obj.remove("prompt_cache_key"); }
                retried_without_cache_key = true;
                self.post(session_id, &body, false, stream, fast_failover)?
            }
            Err(e) => return Err(e),
        };
        let choice = p["choices"].get(0).context("missing choices[0]")?;
        let (msg, finish_reason) = (&choice["message"], choice["finish_reason"].as_str());
        let truncated = finish_reason == Some("length");
        let (mut calls, mut reasoning) = (Vec::new(), Vec::new());
        if let Some(rc) = msg["reasoning_content"].as_str().or_else(|| msg["reasoning"].as_str()).filter(|s| !s.is_empty()) {
            reasoning.push(json!({"reasoning_content": rc}));
        }
        for c in msg["tool_calls"].as_array().into_iter().flatten() {
            let id = str_or_uuid(&c["id"]);
            if let Some(sig) = c["extra_content"]["google"]["thought_signature"].as_str() { reasoning.push(json!({"call_id": id, "thought_signature": sig})); }
            let (arguments, parse_error) = parse_tool_args_checked(&c["function"]["arguments"], truncated);
            calls.push(ToolCall { id, name: c["function"]["name"].as_str().unwrap_or("").into(), arguments, parse_error });
        }
        ensure!(finish_reason != Some("tool_calls") || !calls.is_empty(), "empty tool_calls with finish_reason=tool_calls");
        if retried_without_cache_key { self.compat_no_cache_key.store(true, Ordering::Relaxed); }
        let cached = p["usage"]["prompt_tokens_details"]["cached_tokens"].as_u64()
            .or_else(|| p["usage"]["prompt_cache_hit_tokens"].as_u64()).unwrap_or(0);
        Ok(ModelReply {
            text: msg["content"].as_str().unwrap_or("").into(), tool_calls: calls, reasoning,
            usage: Usage { input_tokens: p["usage"]["prompt_tokens"].as_u64().unwrap_or(0), cache_creation_tokens: 0, cached_tokens: cached, output_tokens: p["usage"]["completion_tokens"].as_u64().unwrap_or(0), duration_ms: 0 },
            truncated,
        })
    }

    fn call_responses(&self, session_id: &str, system: &str, history: &[Value], effort: Option<&str>, fast_failover: bool) -> Result<ModelReply> {
        let mut input = Vec::with_capacity(history.len());
        for msg in history { to_responses_items(msg, &mut input); }
        let mut body = json!({"model": self.config.model, "instructions": system, "prompt_cache_key": conversation_id(session_id), "input": input, "tools": [{"type": "function", "name": "bash", "description": "Run bash in YOHAKU_WORKSPACE.", "parameters": bash_schema()}]});
        if let Some(effort) = effort { body["reasoning"] = json!({"effort": effort}); }
        let is_codex = is_codex_url(&self.config.url);
        if is_codex { body["store"] = json!(false); }
        else if let Some(max_tok) = max_output_tokens() { body["max_output_tokens"] = json!(max_tok); }
        let p = if is_codex || env_str("YOHAKU_NO_STREAM").as_deref() != Some("1") {
            body["stream"] = json!(true);
            self.post(session_id, &body, false, Some(assemble_responses_sse), fast_failover)?
        } else {
            self.post(session_id, &body, false, None, fast_failover)?
        };
        let truncated = p["status"].as_str() == Some("incomplete");
        let (mut text, mut calls, mut reasoning) = (Vec::new(), Vec::new(), Vec::new());
        for item in p["output"].as_array().into_iter().flatten() {
            match item["type"].as_str() {
                Some("reasoning") => reasoning.push(item.clone()),
                Some("message") => for part in item["content"].as_array().into_iter().flatten() { if let Some(t) = part["text"].as_str() { text.push(t); } },
                Some("function_call") => {
                    let (arguments, parse_error) = parse_tool_args_checked(&item["arguments"], truncated);
                    calls.push(ToolCall { id: str_or_uuid(if item["call_id"].is_string() { &item["call_id"] } else { &item["id"] }), name: item["name"].as_str().unwrap_or("").into(), arguments, parse_error });
                }
                _ => {}
            }
        }
        Ok(ModelReply {
            text: text.join("\n"), tool_calls: calls, reasoning,
            usage: Usage {
                input_tokens: p["usage"]["input_tokens"].as_u64().unwrap_or(0),
                cache_creation_tokens: p["usage"]["input_tokens_details"]["cache_write_tokens"].as_u64().unwrap_or(0),
                cached_tokens: p["usage"]["input_tokens_details"]["cached_tokens"].as_u64().unwrap_or(0),
                output_tokens: p["usage"]["output_tokens"].as_u64().unwrap_or(0),
                duration_ms: 0,
            },
            truncated,
        })
    }

    fn call_anthropic(&self, session_id: &str, system: &str, history: &[Value], effort: Option<&str>, fast_failover: bool) -> Result<ModelReply> {
        fn mark_last_cacheable(blocks: &mut [Value]) {
            if let Some(b) = blocks.iter_mut().rev().find(|x| !matches!(x["type"].as_str(), Some("thinking" | "redacted_thinking"))) {
                b["cache_control"] = json!({"type": "ephemeral"});
            }
        }
        let mut messages = to_anthropic_msgs(history);
        // If a transient harness note ([harness...] / [harness:...]) was merged into the last user message,
        // anchor a breakpoint on the persistent block immediately preceding it so the cached prefix survives.
        if let Some(arr) = messages.last_mut().and_then(|m| m["content"].as_array_mut()) {
            let last_is_transient = arr.last().and_then(|b| b["text"].as_str()).is_some_and(|t| t.starts_with("[harness:") || t.starts_with("[harness]"));
            if last_is_transient && arr.len() >= 2 {
                let before_last = arr.len() - 1;
                mark_last_cacheable(&mut arr[..before_last]);
            }
        }
        // Anthropic 20-block lookback guard: when the trailing assistant+user round adds >= 16 blocks,
        // anchor a breakpoint on the prior turn's last message (len - 3) so warm KV lookup hits at 0-block
        // distance regardless of parallel batch size (total <= 4 breakpoints: system + anchor + pre-transient + last).
        let tail_blocks: usize = messages.iter().rev().take(2).filter_map(|m| m["content"].as_array().map(Vec::len)).sum();
        if tail_blocks >= 16 {
            let anchor = if messages.len() >= 3 { Some(messages.len() - 3) } else if messages.len() == 2 { Some(0) } else { None };
            if let Some(idx) = anchor {
                if let Some(arr) = messages[idx]["content"].as_array_mut() { mark_last_cacheable(arr); }
            }
        }
        if let Some(arr) = messages.last_mut().and_then(|m| m["content"].as_array_mut()) { mark_last_cacheable(arr); }
        let budget = effort.and_then(|e| match e {
            "minimal" => Some(1024u64), "low" => Some(2048), "medium" => Some(8192), "high" => Some(16384), "xhigh" | "max" => Some(32768), _ => None,
        });
        let max_tok = max_output_tokens().unwrap_or(8192).max(budget.map_or(0, |b| b + 4096));
        let mut body = json!({"model": self.config.model, "max_tokens": max_tok, "system": [{"type": "text", "text": system, "cache_control": {"type": "ephemeral"}}], "messages": messages, "tools": [{"name": "bash", "description": "Run bash in YOHAKU_WORKSPACE.", "input_schema": bash_schema()}]});
        if let Some(b) = budget { body["thinking"] = json!({"type": "enabled", "budget_tokens": b}); }
        let p = self.post(session_id, &body, true, None, fast_failover)?;
        let (mut text, mut calls, mut reasoning) = (Vec::new(), Vec::new(), Vec::new());
        for block in p["content"].as_array().into_iter().flatten() {
            match block["type"].as_str() {
                Some("thinking" | "redacted_thinking") => reasoning.push(block.clone()),
                Some("text") => if let Some(t) = block["text"].as_str() { text.push(t); },
                Some("tool_use") => calls.push(ToolCall { id: str_or_uuid(&block["id"]), name: block["name"].as_str().unwrap_or("").into(), arguments: block["input"].clone(), parse_error: None }),
                _ => {}
            }
        }
        let (input, cache_create, cached) = (
            p["usage"]["input_tokens"].as_u64().unwrap_or(0),
            p["usage"]["cache_creation_input_tokens"].as_u64().unwrap_or(0),
            p["usage"]["cache_read_input_tokens"].as_u64().unwrap_or(0),
        );
        Ok(ModelReply { text: text.join("\n"), tool_calls: calls, reasoning, usage: Usage { input_tokens: input.saturating_add(cache_create).saturating_add(cached), cache_creation_tokens: cache_create, cached_tokens: cached, output_tokens: p["usage"]["output_tokens"].as_u64().unwrap_or(0), duration_ms: 0 }, truncated: p["stop_reason"].as_str() == Some("max_tokens") })
    }
}
