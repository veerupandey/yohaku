mod agy;
mod profiles;
mod wire;
#[cfg(test)]
mod tests;

pub use agy::{agy_state_path, run_agy_turn};
pub use profiles::{active_profile_in, build_profile_env_lines, codex_auth_path, has_saved_profile, normalize_model_switch_in, providers_dir, remove_provider_profile, save_provider_profile, split_model_spec, summarize_provider_profiles, switch_model_override, validate_base_url, validate_profile_name, OLLAMA_URL, OPENROUTER_URL};
#[cfg(test)]
pub use profiles::normalize_model_switch;
pub use wire::{detect_image_mime_ext, encode_image_bytes, strip_images_from_history, MAX_INLINE_IMAGE_BYTES};

use crate::session::{env_str, floor_char_boundary, http_model, http_model_stream, Pricing};
use anyhow::{bail, ensure, Context, Result};
use profiles::{codex_auth, is_codex_url, url_has_host, validate_effort, CODEX_URL};
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::{HashMap, HashSet}, fmt, io::BufReader, path::Path, sync::atomic::{AtomicBool, AtomicU8, Ordering}, thread, time::{Duration, Instant}};
use wire::{
    assemble_compat_sse, assemble_responses_sse, bash_schema, max_output_tokens, parse_tool_args_checked,
    resolve_images_for_request, resolve_output_cap, str_or_uuid, to_anthropic_msgs, to_compat_msg, to_responses_items,
};

#[derive(Debug, Clone)]
pub struct ModelApiError { pub status: u16, pub body: String, pub retry_after_s: Option<u64> }
impl fmt::Display for ModelApiError { fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { write!(f, "Model API error ({}): {}", self.status, self.body) } }
impl std::error::Error for ModelApiError {}

pub(super) const CONTEXT_HINTS: &[&str] = &["context_length_exceeded", "context_length", "context length", "maximum context", "prompt is too long", "exceeded the model's context", "input token count", "context window", "too many tokens", "context budget", "reduce the length"];
pub(super) const POLICY_HINTS: &[&str] = &["policy", "safety", "content_filter", "content filter", "moderation", "violation", "prohibited", "refused", "blocked"];
pub(super) const RATE_LIMIT_HINTS: &[&str] = &["per minute", "per_minute", "per-minute", "per second", "per_second", "per-second", "requests per", "requests_per", "tokens per", "tokens_per", "rate_limit", "rate limit", "too_many_requests", "too many requests"];
pub(super) const QUOTA_HINTS: &[&str] = &["insufficient_quota", "quota_exceeded", "quota exceeded", "billing_hard_limit", "project_spend_limit", "organization_spend_limit", "api_key_spend_limit", "spend_limit", "spending_limit", "credit balance", "insufficient credit", "out of credit", "payment required", "usage_limit_reached", "exceeded your current quota", "plan_limit", "billing_not_active"];

impl ModelApiError {
    fn has(&self, keys: &[&str]) -> bool { let b = self.body.to_ascii_lowercase(); keys.iter().any(|k| b.contains(k)) }
    pub fn is_context_overflow(&self) -> bool { self.status == 413 || (matches!(self.status, 400 | 422) && self.has(CONTEXT_HINTS)) }
    pub fn is_image_error(&self) -> bool { matches!(self.status, 400 | 422) && self.has(&["image", "vision", "multimodal", "invalid_image"]) }
    pub fn is_effort_param_error(&self) -> bool {
        matches!(self.status, 400 | 422) && !self.has(&["signature", "encrypted"]) && (
            self.has(&["reasoning_effort", "reasoning.effort", "budget_tokens"])
                || (self.has(&["effort"]) && self.has(&["unrecognized", "extra_forbidden", "unknown", "unsupported", "invalid", "not allowed", "not supported", "additionalproperties", "additional properties", "expected one of"]))
        )
    }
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
    pub fn is_default_max_tokens_error(&self) -> bool {
        matches!(self.status, 400 | 422) && (
            self.has(&["max_tokens", "max_output_tokens", "max_completion_tokens", "max_new_tokens"])
            || (self.is_context_overflow() && self.has(&["completion", "in the output", "24576"]))
        )
    }
    pub fn is_transcript_rejection(&self) -> bool { matches!(self.status, 400 | 422) && !self.is_context_overflow() && !self.is_quota_exhausted() && !self.is_policy_rejection() && !self.has(&["authentication", "api_key", "unauthorized", "permission", "rate_limit", "quota", "model_not_found"]) }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Protocol { OpenAiResponses, OpenAiCompat, Anthropic, Agy }
#[derive(Debug, Clone)]
pub struct ProviderConfig {
    pub protocol: Protocol, pub url: String, pub api_key: String, pub model: String, pub effort: Option<String>,
    pub context_window: Option<u64>, pub pricing: Pricing, pub agy_skip_permissions: bool,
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
            Some("agy") => Protocol::Agy,
            Some(o) => bail!("Unsupported YOHAKU_MODEL_PROTOCOL: {o}"),
            None if is_gemini || explicit_url.is_some() || openai_base.is_some() => Protocol::OpenAiCompat,
            None if openai_key.is_some() => Protocol::OpenAiResponses,
            None if anthropic_key.is_some() => Protocol::Anthropic,
            None => bail!("Set YOHAKU_MODEL_NAME (plus OPENAI_API_KEY, ANTHROPIC_API_KEY, GEMINI_API_KEY, or OPENAI_BASE_URL)."),
        };

        let need_model = |var: &str, alt: Option<&str>| {
            model_ov.clone().or_else(|| env(var)).or_else(|| alt.and_then(&env))
                .with_context(|| format!("Set YOHAKU_MODEL_NAME or {var} (or pass --model)"))
        };
        let join_url = |base: Option<&str>, def: &str, suffix: &str| {
            explicit_url.clone().unwrap_or_else(|| format!("{}/{suffix}", base.unwrap_or(def).trim_end_matches('/')))
        };
        let (url, api_key, model) = match protocol {
            Protocol::OpenAiResponses if raw_proto.as_deref() == Some("codex") => (explicit_url.unwrap_or_else(|| CODEX_URL.into()), String::new(), need_model("OPENAI_MODEL", None)?),
            Protocol::OpenAiResponses => {
                let (url, key) = (join_url(openai_base.as_deref(), "https://api.openai.com/v1", "responses"), key_ov.or(openai_key).unwrap_or_default());
                ensure!(!key.is_empty() || !url_has_host(&url, "api.openai.com"), "Set OPENAI_API_KEY");
                (url, key, need_model("OPENAI_MODEL", None)?)
            }
            Protocol::OpenAiCompat if is_gemini => {
                let (key, url) = (key_ov.or(gemini_key).unwrap_or_default(), join_url(openai_base.as_deref(), "https://generativelanguage.googleapis.com/v1beta/openai", "chat/completions"));
                ensure!(!key.is_empty() || !url_has_host(&url, "generativelanguage.googleapis.com"), "Set GEMINI_API_KEY or GOOGLE_API_KEY");
                (url, key, need_model("GEMINI_MODEL", None)?)
            }
            Protocol::OpenAiCompat => {
                let url = join_url(openai_base.as_deref(), "https://api.openai.com/v1", "chat/completions");
                let key = key_ov.or(openai_key).or_else(|| url_has_host(&url, "generativelanguage.googleapis.com").then_some(gemini_key).flatten()).unwrap_or_default();
                ensure!(!key.is_empty() || !url_has_host(&url, "api.openai.com"), "Set OPENAI_API_KEY (or OPENAI_BASE_URL for local endpoints)");
                (url, key, need_model("OPENAI_MODEL", Some("GEMINI_MODEL"))?)
            }
            Protocol::Anthropic => {
                let url = explicit_url.unwrap_or_else(|| {
                    let base = anthropic_base.as_deref().unwrap_or("https://api.anthropic.com/v1").trim_end_matches('/');
                    if base.ends_with("/messages") { base.to_owned() } else if base.ends_with("/v1") { format!("{base}/messages") } else { format!("{base}/v1/messages") }
                });
                let key = key_ov.or(anthropic_key).unwrap_or_default();
                ensure!(!key.is_empty() || !url_has_host(&url, "api.anthropic.com"), "Set ANTHROPIC_API_KEY");
                (url, key, need_model("ANTHROPIC_MODEL", None)?)
            }
            Protocol::Agy => (env("YOHAKU_AGY_BIN").unwrap_or_else(|| "agy".into()), String::new(), need_model("AGY_MODEL", None)?),
        };
        let agy_skip_permissions = env("YOHAKU_AGY_PERMISSIONS").is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "skip" | "dangerously-skip-permissions" | "1" | "true"));
        let effort = env("YOHAKU_REASONING_EFFORT").as_deref().map(validate_effort).transpose()?.flatten().map(str::to_owned);
        let parse_u64 = |k: &str| env(k).and_then(|s| s.trim().parse::<u64>().ok());
        let pricing = Pricing::from_lookup(&env);
        Ok(Self { protocol, url, api_key, model, effort, context_window: parse_u64("YOHAKU_CONTEXT_WINDOW").filter(|&n| n >= 4_000), pricing, agy_skip_permissions })
    }

    pub fn profile_key(&self) -> String { format!("{:?}|{}|{}", self.protocol, self.url, self.model) }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String, pub name: String, pub arguments: Value,
    #[serde(skip)] pub parse_error: Option<String>,
}
#[derive(Debug, Clone, Default)]
pub struct Usage { pub input_tokens: u64, pub cache_creation_tokens: u64, pub cached_tokens: u64, pub cache_reported: bool, pub output_tokens: u64, pub duration_ms: u64, pub context_tokens: Option<u64> }
#[derive(Debug, Clone)]
pub struct ModelReply { pub text: String, pub tool_calls: Vec<ToolCall>, pub reasoning: Vec<Value>, pub usage: Usage, pub truncated: bool, pub incomplete: bool }
pub struct ModelClient {
    config: ProviderConfig, http: &'static Client,
    no_cache_key: AtomicBool, compat_no_stream_options: AtomicBool, no_default_max_tokens: AtomicBool,
    effort_fallback: AtomicU8, // 0=configured, 1=step_high, 2=disabled
}

type SseAssembler = fn(BufReader<reqwest::blocking::Response>) -> Result<Value>;

/// Command Code Provider API requires one stable ID per conversation (printable ASCII, <=256 chars); harmless elsewhere.
pub(crate) const SESSION_HEADER: &str = "CommandCode-Session-Id";
pub(crate) fn conversation_id(session_id: &str) -> String {
    let raw = if session_id.starts_with("yohaku-") { session_id.to_owned() } else { format!("yohaku-{session_id}") };
    raw.chars().map(|c| if c.is_ascii_graphic() { c } else { '_' }).take(256).collect()
}

fn coalesce_compat_messages(history: &[Value]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::with_capacity(history.len() + 1);
    for msg in history {
        let wire = to_compat_msg(msg);
        if wire["role"].as_str() == Some("user") {
            if let (Some(prev), Some(next_txt)) = (out.last_mut().filter(|m| m["role"].as_str() == Some("user")), wire["content"].as_str()) {
                if let Some(prev_txt) = prev["content"].as_str() {
                    prev["content"] = json!(if prev_txt.is_empty() { next_txt.to_owned() } else if next_txt.is_empty() { prev_txt.to_owned() } else { format!("{prev_txt}\n\n{next_txt}") });
                    continue;
                }
            }
        }
        out.push(wire);
    }
    out
}

/// Ensures every tool_call ID within one assistant batch is unique, updating paired thought_signatures
/// and `_order` refs by exact call position `idx` (then removing temporary position tags).
fn dedup_batch_call_ids(calls: &mut [ToolCall], reasoning: &mut [Value]) {
    let mut seen: HashSet<String> = HashSet::with_capacity(calls.len());
    for (idx, call) in calls.iter_mut().enumerate() {
        let mut renamed: Option<String> = None;
        if !seen.insert(call.id.clone()) {
            let base = call.id.clone();
            let mut n = 2usize;
            let mut fresh = format!("{base}-{n}");
            while !seen.insert(fresh.clone()) { n += 1; fresh = format!("{base}-{n}"); }
            call.id = fresh.clone();
            renamed = Some(fresh);
        }
        for r in reasoning.iter_mut() {
            if r.get("_call_pos").and_then(Value::as_u64) == Some(idx as u64) {
                if let Some(ref f) = renamed { r["call_id"] = json!(f); }
                if let Some(obj) = r.as_object_mut() { obj.remove("_call_pos"); }
            }
            if let Some(ord) = r.get_mut("_order").and_then(Value::as_array_mut) {
                for item in ord.iter_mut() {
                    if item["k"].as_str() == Some("c") && item.get("_pos").and_then(Value::as_u64) == Some(idx as u64) {
                        if let Some(ref f) = renamed { item["id"] = json!(f); }
                        if let Some(obj) = item.as_object_mut() { obj.remove("_pos"); }
                    }
                }
            }
        }
    }
}

fn sleep_interruptible(secs: u64, cancelled: Option<&AtomicBool>) -> bool {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < deadline {
        if cancelled.is_some_and(|c| c.load(Ordering::Relaxed)) { return true; }
        thread::sleep(Duration::from_millis(50));
    }
    cancelled.is_some_and(|c| c.load(Ordering::Relaxed))
}

#[derive(Default)]
struct OrderedReplyBuilder<'a> { text: Vec<&'a str>, calls: Vec<ToolCall>, reasoning: Vec<Value>, order: Vec<Value>, stage: u8, non_canonical: bool }
impl<'a> OrderedReplyBuilder<'a> {
    fn push_reasoning(&mut self, item: &Value) {
        if self.stage > 0 { self.non_canonical = true; }
        self.reasoning.push(item.clone());
        self.order.push(json!({"k": "r", "v": item}));
    }
    fn push_text_group(&mut self, mut had_text: bool) {
        if self.stage > 1 { self.non_canonical = true; }
        self.stage = self.stage.max(1);
        if had_text { self.order.push(json!({"k": "t"})); }
        let _ = &mut had_text;
    }
    fn push_call(&mut self, id: String, name: String, arguments: Value, parse_error: Option<String>) {
        self.stage = 2;
        self.order.push(json!({"k": "c", "_pos": self.calls.len(), "id": id}));
        self.calls.push(ToolCall { id, name, arguments, parse_error });
    }
    fn finish(mut self) -> (String, Vec<ToolCall>, Vec<Value>) {
        if self.non_canonical && !self.reasoning.is_empty() { self.reasoning = vec![json!({"_order": self.order})]; }
        dedup_batch_call_ids(&mut self.calls, &mut self.reasoning);
        (self.text.join("\n"), self.calls, self.reasoning)
    }
}

impl ModelClient {
    pub fn new(config: ProviderConfig) -> Result<Self> {
        Ok(Self { config, http: http_model(), no_cache_key: AtomicBool::new(false), compat_no_stream_options: AtomicBool::new(false), no_default_max_tokens: AtomicBool::new(false), effort_fallback: AtomicU8::new(0) })
    }
    pub fn model_name(&self) -> &str { &self.config.model }
    pub fn config(&self) -> &ProviderConfig { &self.config }

    pub(crate) fn retry_effort(&self, prior: Option<&str>) -> Option<&'static str> {
        match (prior.or(self.config.effort.as_deref()), self.effort_fallback.load(Ordering::Relaxed)) {
            (_, 2) => None,
            (Some("max" | "xhigh"), 1) | (Some("high"), _) => Some("medium"),
            (Some("max" | "xhigh"), _) => Some("high"),
            (Some("medium"), _) => Some("low"),
            (Some("low"), _) => Some("minimal"),
            (Some("minimal"), _) if prior.is_some() => Some("minimal"),
            _ => None,
        }
    }

    #[cfg(test)]
    pub fn complete_with_workspace(&self, session_id: &str, system: &str, history: &[Value], workspace: Option<&Path>) -> Result<ModelReply> {
        self.complete_with_controls(session_id, system, history, workspace, None, false, None, true, None)
    }

    #[cfg(test)]
    pub fn complete_with_cache(&self, session_id: &str, system: &str, history: &[Value], workspace: Option<&Path>, image_cache: Option<&mut HashMap<String, String>>) -> Result<ModelReply> {
        self.complete_with_controls(session_id, system, history, workspace, image_cache, false, None, true, None)
    }

    #[allow(clippy::too_many_arguments)]
    fn call_once(&self, session_id: &str, system: &str, history: &[Value], effort: Option<&str>, fast_failover: bool, tools_enabled: bool, cancelled: Option<&AtomicBool>) -> Result<ModelReply> {
        match self.config.protocol {
            Protocol::OpenAiResponses => self.call_responses(session_id, system, history, effort, fast_failover, tools_enabled, cancelled),
            Protocol::OpenAiCompat => self.call_compat(session_id, system, history, effort, fast_failover, tools_enabled, cancelled),
            Protocol::Anthropic => self.call_anthropic(session_id, system, history, effort, fast_failover, tools_enabled, cancelled),
            Protocol::Agy => bail!("agy protocol must run through agent::run_turn"),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn complete_with_controls(&self, session_id: &str, system: &str, history: &[Value], workspace: Option<&Path>, image_cache: Option<&mut HashMap<String, String>>, fast_failover: bool, effort_override: Option<Option<&str>>, tools_enabled: bool, cancelled: Option<&AtomicBool>) -> Result<ModelReply> {
        let resolved = resolve_images_for_request(history, workspace, image_cache);
        let start = Instant::now();
        let has_reasoning = resolved.iter().any(|m| m["reasoning"].as_array().is_some_and(|a| !a.is_empty()));
        let fb_mode = self.effort_fallback.load(Ordering::Relaxed);
        let resolve = |e| match (e, fb_mode) { (_, 2) => None, (Some("max" | "xhigh"), 1) => Some("high"), (e, _) => e };
        let configured = resolve(self.config.effort.as_deref());
        // Respect known disabled-effort fallback (fb_mode == 2) even when an override is requested.
        let mut cur_effort = effort_override.map(resolve).unwrap_or(configured);
        let mut restore = (cur_effort != configured).then_some(configured);
        let is_effort_err = |e: &anyhow::Error| e.downcast_ref::<ModelApiError>().is_some_and(|ae| ae.is_effort_param_error() || (!has_reasoning && ae.is_reasoning_error()));
        let is_override_reject = |e: &anyhow::Error| e.downcast_ref::<ModelApiError>().is_some_and(|ae| {
            matches!(ae.status, 400 | 422) && !ae.is_context_overflow() && !ae.is_policy_rejection() && !ae.is_image_error() && !ae.is_quota_exhausted() && !ae.has(&["signature", "encrypted"])
        });
        let mut stepped = 0u8;
        let mut reply = loop {
            match self.call_once(session_id, system, &resolved, cur_effort, fast_failover, tools_enabled, cancelled) {
                Ok(r) => {
                    if stepped == 1 { self.effort_fallback.store(1, Ordering::Relaxed); }
                    else if stepped == 2 { self.effort_fallback.store(2, Ordering::Relaxed); }
                    break r;
                }
                Err(e) if cur_effort.is_some() && (is_effort_err(&e) || (restore.is_some() && is_override_reject(&e))) => {
                    // Never let a rejected one-shot override poison effort_fallback; restore configured effort first.
                    if let Some(base) = restore.take() { cur_effort = base; continue; }
                    if matches!(cur_effort, Some("max" | "xhigh")) && effort_override != Some(Some("high")) { cur_effort = Some("high"); stepped = 1; }
                    else { cur_effort = None; stepped = 2; }
                }
                Err(e) => return Err(e),
            }
        };
        reply.usage.duration_ms = start.elapsed().as_millis() as u64;
        Ok(reply)
    }

    #[allow(clippy::too_many_arguments)]
    fn post(&self, session_id: &str, body: &Value, anthropic: bool, stream: Option<SseAssembler>, fast_failover: bool, cancelled: Option<&AtomicBool>) -> Result<Value> {
        let max_attempts = if fast_failover { 3u32 } else { 5u32 };
        let (mut last_err, sid) = (None, conversation_id(session_id));
        for attempt in 1..=max_attempts {
            if cancelled.is_some_and(|c| c.load(Ordering::Relaxed)) { bail!("turn cancelled"); }
            let client = if stream.is_some() { http_model_stream() } else { self.http };
            let mut req = client.post(&self.config.url).json(body).header(SESSION_HEADER, &sid);
            if stream.is_some() { req = req.header("Accept", "text/event-stream, application/json"); }
            if anthropic { req = req.header("x-api-key", &self.config.api_key).header("anthropic-version", "2023-06-01"); }
            else if is_codex_url(&self.config.url) { let (tok, acc) = codex_auth()?; req = req.bearer_auth(&tok).header("ChatGPT-Account-ID", &acc); }
            else if !self.config.api_key.is_empty() { req = req.bearer_auth(&self.config.api_key); }
            let mut sleep_s = (1u64 << (attempt - 1).min(4)).min(16);
            match req.send() {
                Ok(resp) => {
                    let status = resp.status();
                    let retry_after_s = resp.headers().get(reqwest::header::RETRY_AFTER).and_then(|v| v.to_str().ok()).and_then(|s| s.trim().parse::<u64>().ok());
                    if let Some(ra) = retry_after_s { sleep_s = ra.clamp(1, 60); }
                    let is_sse = stream.is_some() && (is_codex_url(&self.config.url)
                        || resp.headers().get(reqwest::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).is_some_and(|ct| ct.to_ascii_lowercase().contains("text/event-stream")));
                    if status.is_success() {
                        let parsed = if let (Some(assemble), true) = (stream, is_sse) {
                            assemble(BufReader::new(resp))
                        } else {
                            resp.text().context("read model response body").and_then(|text| {
                                serde_json::from_str(&text).with_context(|| format!("invalid model JSON: {}", &text[..floor_char_boundary(&text, 300)]))
                            })
                        };
                        match parsed {
                            Ok(val) => return Ok(val),
                            Err(err) if err.downcast_ref::<ModelApiError>().is_some_and(|e| e.is_quota_exhausted() || e.is_policy_rejection() || e.is_auth_error() || e.is_context_overflow() || (fast_failover && e.is_failover_eligible())) => return Err(err),
                            Err(err) if attempt < max_attempts => { last_err = Some(err); }
                            Err(err) => return Err(err),
                        }
                    } else {
                        let api_err = ModelApiError { status: status.as_u16(), body: resp.text().unwrap_or_default(), retry_after_s };
                        let retryable = !(api_err.is_quota_exhausted() || (fast_failover && api_err.is_failover_eligible())) && matches!(status.as_u16(), 408 | 429 | 500 | 502 | 503 | 504 | 520 | 522 | 524 | 529);
                        let err: anyhow::Error = api_err.into();
                        if !retryable || attempt == max_attempts { return Err(err); }
                        last_err = Some(err);
                    }
                }
                Err(err) => { if attempt == max_attempts { return Err(err).context("model HTTP request failed"); } last_err = Some(err.into()); }
            }
            if sleep_interruptible(sleep_s, cancelled) { bail!("turn cancelled"); }
        }
        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("model HTTP request failed")))
    }

    #[allow(clippy::too_many_arguments)]
    fn call_compat(&self, session_id: &str, system: &str, history: &[Value], effort: Option<&str>, fast_failover: bool, tools_enabled: bool, cancelled: Option<&AtomicBool>) -> Result<ModelReply> {
        let mut messages = Vec::with_capacity(history.len() + 1);
        messages.push(json!({"role": "system", "content": system}));
        messages.extend(coalesce_compat_messages(history));
        let mut body = json!({"model": self.config.model, "messages": messages});
        if tools_enabled {
            body["tools"] = json!([{"type": "function", "function": {"name": "bash", "description": "Run bash in YOHAKU_WORKSPACE.", "parameters": bash_schema()}}]);
        }
        let sent_cache_key = !self.no_cache_key.load(Ordering::Relaxed) && !url_has_host(&self.config.url, "generativelanguage.googleapis.com");
        if sent_cache_key { body["prompt_cache_key"] = json!(conversation_id(session_id)); }
        if let Some(effort) = effort { body["reasoning_effort"] = json!(effort); }
        let out_cap = resolve_output_cap(self.no_default_max_tokens.load(Ordering::Relaxed));
        if let Some(max_tok) = out_cap.tokens() { body["max_tokens"] = json!(max_tok); }
        let stream = (env_str("YOHAKU_NO_STREAM").as_deref() != Some("1")).then_some(assemble_compat_sse as SseAssembler);
        let sent_stream_opts = stream.is_some() && !self.compat_no_stream_options.load(Ordering::Relaxed);
        if stream.is_some() {
            body["stream"] = json!(true);
            if sent_stream_opts { body["stream_options"] = json!({"include_usage": true}); }
        }
        let (mut retried_without_cache_key, mut retried_without_stream_opts, mut retried_without_max_tok, mut cache_no_default_cap) = (false, false, false, false);
        let mut p = loop {
            match self.post(session_id, &body, false, stream, fast_failover, cancelled) {
                Ok(v) => break v,
                Err(e) if sent_stream_opts && !retried_without_stream_opts && e.downcast_ref::<ModelApiError>().is_some_and(|ae| matches!(ae.status, 400 | 422) && ae.has(&["stream_options", "include_usage"])) => {
                    if let Some(obj) = body.as_object_mut() { obj.remove("stream_options"); }
                    retried_without_stream_opts = true;
                }
                Err(e) if sent_cache_key && !retried_without_cache_key && e.downcast_ref::<ModelApiError>().is_some_and(|ae| {
                    matches!(ae.status, 400 | 422) && (ae.has(&["prompt_cache_key"])
                        || (!ae.is_reasoning_error() && !ae.is_effort_param_error() && ae.has(&["extra_forbidden", "unrecognized", "unknown field", "unknown parameter", "invalid parameter", "additional properties", "additionalproperties", "1210", "1214"])))
                }) => {
                    if let Some(obj) = body.as_object_mut() { obj.remove("prompt_cache_key"); }
                    retried_without_cache_key = true;
                }
                Err(e) if out_cap.is_default() && !retried_without_max_tok && e.downcast_ref::<ModelApiError>().is_some_and(ModelApiError::is_default_max_tokens_error) => {
                    if let Some(obj) = body.as_object_mut() { obj.remove("max_tokens"); }
                    retried_without_max_tok = true;
                    cache_no_default_cap = e.downcast_ref::<ModelApiError>().is_some_and(|ae| !ae.is_context_overflow());
                }
                Err(e) => return Err(e),
            }
        };
        if stream.is_none()
            && p["choices"].get(0).is_some_and(|c| c["finish_reason"].as_str() == Some("tool_calls") && c["message"]["tool_calls"].as_array().is_none_or(Vec::is_empty))
        {
            p = self.post(session_id, &body, false, None, fast_failover, cancelled)?;
        }
        let choice = p["choices"].get(0).context("missing choices[0]")?;
        let (msg, finish_reason) = (&choice["message"], choice["finish_reason"].as_str());
        let truncated = finish_reason == Some("length");
        let incomplete = truncated || finish_reason.is_some_and(|r| !matches!(r, "stop" | "tool_calls" | "function_call"));
        let (mut calls, mut reasoning) = (Vec::new(), Vec::new());
        if let Some(rc) = msg["reasoning_content"].as_str().filter(|s| !s.is_empty()).or_else(|| msg["reasoning"].as_str().filter(|s| !s.is_empty())) {
            reasoning.push(json!({"reasoning_content": rc}));
        }
        if let Some(rd) = msg["reasoning_details"].as_array().filter(|a| !a.is_empty()) {
            reasoning.push(json!({"reasoning_details": rd}));
        }
        for (pos, c) in msg["tool_calls"].as_array().into_iter().flatten().enumerate() {
            let id = str_or_uuid(&c["id"]);
            if let Some(sig) = c["extra_content"]["google"]["thought_signature"].as_str() { reasoning.push(json!({"_call_pos": pos, "call_id": id, "thought_signature": sig})); }
            let (arguments, parse_error) = parse_tool_args_checked(&c["function"]["arguments"], incomplete);
            calls.push(ToolCall { id, name: c["function"]["name"].as_str().unwrap_or("").into(), arguments, parse_error });
        }
        dedup_batch_call_ids(&mut calls, &mut reasoning);
        ensure!(finish_reason != Some("tool_calls") || !calls.is_empty(), "empty tool_calls with finish_reason=tool_calls");
        if retried_without_cache_key { self.no_cache_key.store(true, Ordering::Relaxed); }
        if retried_without_stream_opts { self.compat_no_stream_options.store(true, Ordering::Relaxed); }
        if retried_without_max_tok && cache_no_default_cap { self.no_default_max_tokens.store(true, Ordering::Relaxed); }
        let details_cached = p["usage"]["prompt_tokens_details"]["cached_tokens"].as_u64();
        let hit_cached = p["usage"]["prompt_cache_hit_tokens"].as_u64();
        let cache_reported = details_cached.is_some() || hit_cached.is_some();
        let cached = details_cached.filter(|&n| n > 0).or(hit_cached).or(details_cached).unwrap_or(0);
        Ok(ModelReply {
            text: msg["content"].as_str().unwrap_or("").into(), tool_calls: calls, reasoning,
            usage: Usage { input_tokens: p["usage"]["prompt_tokens"].as_u64().unwrap_or(0), cache_creation_tokens: 0, cached_tokens: cached, cache_reported, output_tokens: p["usage"]["completion_tokens"].as_u64().unwrap_or(0), duration_ms: 0, context_tokens: None },
            truncated, incomplete,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn call_responses(&self, session_id: &str, system: &str, history: &[Value], effort: Option<&str>, fast_failover: bool, tools_enabled: bool, cancelled: Option<&AtomicBool>) -> Result<ModelReply> {
        let mut input = Vec::with_capacity(history.len());
        for msg in history { to_responses_items(msg, &mut input); }
        let mut body = json!({"model": self.config.model, "instructions": system, "input": input});
        if tools_enabled {
            body["tools"] = json!([{"type": "function", "name": "bash", "description": "Run bash in YOHAKU_WORKSPACE.", "parameters": bash_schema()}]);
        }
        let sent_cache_key = !self.no_cache_key.load(Ordering::Relaxed);
        if sent_cache_key { body["prompt_cache_key"] = json!(conversation_id(session_id)); }
        if let Some(effort) = effort { body["reasoning"] = json!({"effort": effort}); }
        let is_codex = is_codex_url(&self.config.url);
        if is_codex { body["store"] = json!(false); }
        else if let Some(max_tok) = max_output_tokens() { body["max_output_tokens"] = json!(max_tok); }
        let stream = (is_codex || env_str("YOHAKU_NO_STREAM").as_deref() != Some("1")).then_some(assemble_responses_sse as SseAssembler);
        if stream.is_some() { body["stream"] = json!(true); }
        let mut retried_no_ck = false;
        let p = match self.post(session_id, &body, false, stream, fast_failover, cancelled) {
            Ok(v) => v,
            Err(e) if sent_cache_key && e.downcast_ref::<ModelApiError>().is_some_and(|ae| {
                matches!(ae.status, 400 | 422) && ae.has(&["prompt_cache_key", "extra_forbidden", "unknown parameter", "additionalproperties", "additional properties"])
            }) => {
                if let Some(obj) = body.as_object_mut() { obj.remove("prompt_cache_key"); }
                retried_no_ck = true;
                self.post(session_id, &body, false, stream, fast_failover, cancelled)?
            }
            Err(e) => return Err(e),
        };
        if retried_no_ck { self.no_cache_key.store(true, Ordering::Relaxed); }
        let sse_inc = p["_sse_incomplete"].as_bool() == Some(true);
        let outer_status = p["status"].as_str();
        let any_unfinished_item = p["output"].as_array().into_iter().flatten()
            .any(|it| matches!(it["status"].as_str(), Some("incomplete" | "in_progress" | "failed")));
        let incomplete = sse_inc || outer_status.is_some_and(|s| s != "completed") || any_unfinished_item;
        let truncated = (sse_inc || outer_status == Some("incomplete"))
            && p["incomplete_details"]["reason"].as_str() == Some("max_output_tokens");
        let mut b = OrderedReplyBuilder::default();
        for item in p["output"].as_array().into_iter().flatten() {
            match item["type"].as_str() {
                Some("reasoning") => b.push_reasoning(item),
                Some("message") => {
                    let mut had_txt = false;
                    for part in item["content"].as_array().into_iter().flatten() {
                        if let Some(t) = part["text"].as_str().or_else(|| part["refusal"].as_str()) { b.text.push(t); had_txt = true; }
                    }
                    b.push_text_group(had_txt);
                }
                Some("function_call") => {
                    let (arguments, parse_error) = parse_tool_args_checked(&item["arguments"], incomplete);
                    let id_val = if item["call_id"].as_str().is_some_and(|s| !s.is_empty()) { &item["call_id"] } else { &item["id"] };
                    b.push_call(str_or_uuid(id_val), item["name"].as_str().unwrap_or("").into(), arguments, parse_error);
                }
                _ => {}
            }
        }
        let (text, calls, reasoning) = b.finish();
        let cached_opt = p["usage"]["input_tokens_details"]["cached_tokens"].as_u64();
        Ok(ModelReply {
            text, tool_calls: calls, reasoning,
            usage: Usage {
                input_tokens: p["usage"]["input_tokens"].as_u64().unwrap_or(0),
                cache_creation_tokens: p["usage"]["input_tokens_details"]["cache_write_tokens"].as_u64().unwrap_or(0),
                cached_tokens: cached_opt.unwrap_or(0),
                cache_reported: cached_opt.is_some(),
                output_tokens: p["usage"]["output_tokens"].as_u64().unwrap_or(0),
                duration_ms: 0,
                context_tokens: None,
            },
            truncated, incomplete,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn call_anthropic(&self, session_id: &str, system: &str, history: &[Value], effort: Option<&str>, fast_failover: bool, tools_enabled: bool, cancelled: Option<&AtomicBool>) -> Result<ModelReply> {
        fn mark_last_cacheable(blocks: &mut [Value]) {
            if let Some(b) = blocks.iter_mut().rev().find(|x| !matches!(x["type"].as_str(), Some("thinking" | "redacted_thinking"))) {
                b["cache_control"] = json!({"type": "ephemeral"});
            }
        }
        let mut messages = to_anthropic_msgs(history);
        if let Some(arr) = messages.last_mut().and_then(|m| m["content"].as_array_mut()) {
            let last_is_transient = arr.last().and_then(|b| b["text"].as_str()).is_some_and(|t| t.starts_with("[harness:") || t.starts_with("[harness]") || t.starts_with("[truncated:"));
            if last_is_transient && arr.len() >= 2 {
                let before_last = arr.len() - 1;
                mark_last_cacheable(&mut arr[..before_last]);
            }
        }
        let tail_blocks: usize = messages.iter().rev().take(2).filter_map(|m| m["content"].as_array().map(Vec::len)).sum();
        if tail_blocks >= 16 {
            let anchor = if messages.len() >= 3 { Some(messages.len() - 3) } else if messages.len() == 2 { Some(0) } else { None };
            if let Some(idx) = anchor {
                if let Some(arr) = messages[idx]["content"].as_array_mut() { mark_last_cacheable(arr); }
            }
        }
        if let Some(arr) = messages.last_mut().and_then(|m| m["content"].as_array_mut()) { mark_last_cacheable(arr); }
        let raw_budget = effort.and_then(|e| match e {
            "minimal" => Some(1024u64), "low" => Some(2048), "medium" => Some(8192), "high" => Some(16384), "xhigh" | "max" => Some(32768), _ => None,
        });
        let (max_tok, budget) = match max_output_tokens() {
            Some(explicit) => {
                let clamped_b = raw_budget.and_then(|b| (explicit >= 2048).then(|| b.min(explicit - 1024)).filter(|&b| b >= 1024));
                (explicit, clamped_b)
            }
            None => (8192u64.max(raw_budget.map_or(0, |b| b + 4096)), raw_budget),
        };
        let mut body = json!({"model": self.config.model, "max_tokens": max_tok, "system": [{"type": "text", "text": system, "cache_control": {"type": "ephemeral"}}], "messages": messages});
        if tools_enabled {
            body["tools"] = json!([{"name": "bash", "description": "Run bash in YOHAKU_WORKSPACE.", "input_schema": bash_schema()}]);
        }
        if let Some(b) = budget { body["thinking"] = json!({"type": "enabled", "budget_tokens": b}); }
        let p = self.post(session_id, &body, true, None, fast_failover, cancelled)?;
        let mut b = OrderedReplyBuilder::default();
        for block in p["content"].as_array().into_iter().flatten() {
            match block["type"].as_str() {
                Some("thinking" | "redacted_thinking") => b.push_reasoning(block),
                Some("text") => {
                    let had = block["text"].as_str().map(|t| { b.text.push(t); !t.is_empty() }).unwrap_or(false);
                    b.push_text_group(had);
                }
                Some("tool_use") => b.push_call(str_or_uuid(&block["id"]), block["name"].as_str().unwrap_or("").into(), block["input"].clone(), None),
                _ => {}
            }
        }
        let (text, calls, reasoning) = b.finish();
        let cache_read_opt = p["usage"]["cache_read_input_tokens"].as_u64();
        let (input, cache_create, cached) = (
            p["usage"]["input_tokens"].as_u64().unwrap_or(0),
            p["usage"]["cache_creation_input_tokens"].as_u64().unwrap_or(0),
            cache_read_opt.unwrap_or(0),
        );
        let stop = p["stop_reason"].as_str();
        let truncated = stop == Some("max_tokens");
        let incomplete = truncated || stop.is_some_and(|s| !matches!(s, "end_turn" | "tool_use" | "stop_sequence"));
        Ok(ModelReply {
            text, tool_calls: calls, reasoning,
            usage: Usage {
                input_tokens: input.saturating_add(cache_create).saturating_add(cached),
                cache_creation_tokens: cache_create, cached_tokens: cached,
                cache_reported: cache_read_opt.is_some() || p["usage"]["cache_creation_input_tokens"].as_u64().is_some(),
                output_tokens: p["usage"]["output_tokens"].as_u64().unwrap_or(0), duration_ms: 0, context_tokens: None,
            },
            truncated, incomplete,
        })
    }
}
