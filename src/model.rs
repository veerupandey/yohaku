use anyhow::{bail, ensure, Context, Result};
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    thread,
    time::{Duration, Instant},
};

const DEFAULT_OPENAI_MODEL: &str = "gpt-5.4";
const DEFAULT_ANTHROPIC_MODEL: &str = "claude-sonnet-4-6";
const MAX_HTTP_ATTEMPTS: u32 = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Protocol {
    OpenAiResponses,
    OpenAiCompat,
    Anthropic,
}

#[derive(Debug, Clone)]
pub struct ProviderConfig {
    pub protocol: Protocol,
    pub url: String,
    pub api_key: String,
    pub model: String,
}

impl ProviderConfig {
    pub fn from_env() -> Result<Self> {
        Self::from_lookup(|k| std::env::var(k).ok().filter(|v| !v.trim().is_empty()))
    }

    pub fn from_lookup(env: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let explicit_url = env("YOHAKU_MODEL_URL");
        let openai_base = env("OPENAI_BASE_URL");
        let anthropic_base = env("ANTHROPIC_BASE_URL");
        let openai_key = env("OPENAI_API_KEY");
        let anthropic_key = env("ANTHROPIC_API_KEY");
        let key_override = env("YOHAKU_MODEL_KEY");
        let model_override = env("YOHAKU_MODEL_NAME");

        let protocol = match env("YOHAKU_MODEL_PROTOCOL").as_deref() {
            Some("openai_responses") => Protocol::OpenAiResponses,
            Some("openai_compat") => Protocol::OpenAiCompat,
            Some("anthropic_compat" | "anthropic") => Protocol::Anthropic,
            Some(other) => bail!("Unsupported YOHAKU_MODEL_PROTOCOL: {other}"),
            None if explicit_url.is_some() || openai_base.is_some() => Protocol::OpenAiCompat,
            None if openai_key.is_some() => Protocol::OpenAiResponses,
            None if anthropic_key.is_some() => Protocol::Anthropic,
            None => bail!("Set OPENAI_API_KEY, ANTHROPIC_API_KEY, or OPENAI_BASE_URL + OPENAI_MODEL."),
        };

        let (url, api_key, model) = match protocol {
            Protocol::OpenAiResponses => {
                let base = openai_base.as_deref().unwrap_or("https://api.openai.com/v1").trim_end_matches('/');
                let url = explicit_url.unwrap_or_else(|| format!("{base}/responses"));
                let key = key_override.or(openai_key).unwrap_or_default();
                ensure!(!key.is_empty() || !url.contains("api.openai.com"), "Set OPENAI_API_KEY");
                let model = model_override.or_else(|| env("OPENAI_MODEL")).unwrap_or_else(|| DEFAULT_OPENAI_MODEL.into());
                (url, key, model)
            }
            Protocol::OpenAiCompat => {
                let base = openai_base.as_deref().unwrap_or("https://api.openai.com/v1").trim_end_matches('/');
                let url = explicit_url.unwrap_or_else(|| format!("{base}/chat/completions"));
                let key = key_override.or(openai_key).unwrap_or_default();
                let model = model_override.or_else(|| env("OPENAI_MODEL")).context("Set OPENAI_MODEL for openai_compat")?;
                (url, key, model)
            }
            Protocol::Anthropic => {
                let base = anthropic_base.as_deref().unwrap_or("https://api.anthropic.com/v1").trim_end_matches('/');
                let url = explicit_url.unwrap_or_else(|| format!("{base}/messages"));
                let key = key_override.or(anthropic_key).unwrap_or_default();
                ensure!(!key.is_empty() || !url.contains("api.anthropic.com"), "Set ANTHROPIC_API_KEY");
                let model = model_override.or_else(|| env("ANTHROPIC_MODEL")).unwrap_or_else(|| DEFAULT_ANTHROPIC_MODEL.into());
                (url, key, model)
            }
        };

        Ok(Self { protocol, url, api_key, model })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

#[derive(Debug, Clone, Default)]
pub struct Usage {
    pub input_tokens: u64,
    pub cached_tokens: u64,
    pub output_tokens: u64,
    pub duration_ms: u64,
}

#[derive(Debug, Clone)]
pub struct ModelReply {
    pub text: String,
    pub tool_calls: Vec<ToolCall>,
    pub usage: Usage,
}

pub struct ModelClient {
    config: ProviderConfig,
    http: Client,
}

impl ModelClient {
    pub fn new(config: ProviderConfig) -> Result<Self> {
        let http = Client::builder().timeout(Duration::from_secs(300)).build()?;
        Ok(Self { config, http })
    }

    pub fn complete(&self, session_id: &str, system: &str, history: &[Value]) -> Result<ModelReply> {
        let start = Instant::now();
        let mut reply = match self.config.protocol {
            Protocol::OpenAiResponses => self.call_responses(session_id, system, history)?,
            Protocol::OpenAiCompat => self.call_compat(system, history)?,
            Protocol::Anthropic => self.call_anthropic(system, history)?,
        };
        reply.usage.duration_ms = start.elapsed().as_millis() as u64;
        Ok(reply)
    }

    fn post_json(&self, body: &Value, anthropic: bool) -> Result<Value> {
        let mut last_err = None;
        for attempt in 1..=MAX_HTTP_ATTEMPTS {
            let mut req = self.http.post(&self.config.url).json(body);
            if anthropic {
                req = req
                    .header("x-api-key", &self.config.api_key)
                    .header("anthropic-version", "2023-06-01");
            } else if !self.config.api_key.is_empty() {
                req = req.bearer_auth(&self.config.api_key);
            }
            match req.send() {
                Ok(resp) => {
                    let status = resp.status();
                    let text = resp.text().unwrap_or_default();
                    if status.is_success() {
                        return serde_json::from_str(&text)
                            .with_context(|| format!("invalid model JSON: {}", &text[..text.len().min(300)]));
                    }
                    let retryable = matches!(status.as_u16(), 408 | 429 | 500 | 502 | 503 | 504);
                    let err = anyhow::anyhow!("Model API error ({status}): {text}");
                    if !retryable || attempt == MAX_HTTP_ATTEMPTS {
                        return Err(err);
                    }
                    last_err = Some(err);
                }
                Err(err) => {
                    if attempt == MAX_HTTP_ATTEMPTS {
                        return Err(err).context("model HTTP request failed");
                    }
                    last_err = Some(err.into());
                }
            }
            thread::sleep(Duration::from_secs(u64::from(attempt)));
        }
        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("model HTTP request failed")))
    }

    fn call_compat(&self, system: &str, history: &[Value]) -> Result<ModelReply> {
        let mut messages = vec![json!({"role": "system", "content": system})];
        messages.extend(history.iter().map(to_compat_msg));
        let body = json!({
            "model": self.config.model,
            "messages": messages,
            "tools": [{"type": "function", "function": {"name": "bash", "description": "Run bash in YOHAKU_WORKSPACE.", "parameters": bash_schema()}}],
        });
        let p = self.post_json(&body, false)?;
        let msg = &p["choices"].get(0).context("missing choices[0]")?["message"];
        let calls = msg["tool_calls"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|c| ToolCall {
                id: str_or_uuid(&c["id"]),
                name: c["function"]["name"].as_str().unwrap_or("").into(),
                arguments: parse_json_str(c["function"]["arguments"].as_str()),
            })
            .collect();
        Ok(ModelReply {
            text: msg["content"].as_str().unwrap_or("").into(),
            tool_calls: calls,
            usage: Usage {
                input_tokens: p["usage"]["prompt_tokens"].as_u64().unwrap_or(0),
                cached_tokens: p["usage"]["prompt_tokens_details"]["cached_tokens"].as_u64().unwrap_or(0),
                output_tokens: p["usage"]["completion_tokens"].as_u64().unwrap_or(0),
                duration_ms: 0,
            },
        })
    }

    fn call_responses(&self, session_id: &str, system: &str, history: &[Value]) -> Result<ModelReply> {
        let mut input = Vec::new();
        for msg in history {
            to_responses_items(msg, &mut input);
        }
        let body = json!({
            "model": self.config.model,
            "instructions": system,
            "prompt_cache_key": format!("yohaku-{session_id}"),
            "input": input,
            "tools": [{"type": "function", "name": "bash", "description": "Run bash in YOHAKU_WORKSPACE.", "parameters": bash_schema()}],
        });
        let p = self.post_json(&body, false)?;
        let mut text = Vec::new();
        let mut calls = Vec::new();
        for item in p["output"].as_array().into_iter().flatten() {
            match item["type"].as_str() {
                Some("message") => {
                    for part in item["content"].as_array().into_iter().flatten() {
                        if let Some(t) = part["text"].as_str() {
                            text.push(t);
                        }
                    }
                }
                Some("function_call") => calls.push(ToolCall {
                    id: str_or_uuid(if item["call_id"].is_string() { &item["call_id"] } else { &item["id"] }),
                    name: item["name"].as_str().unwrap_or("").into(),
                    arguments: parse_json_str(item["arguments"].as_str()),
                }),
                _ => {}
            }
        }
        Ok(ModelReply {
            text: text.join("\n"),
            tool_calls: calls,
            usage: Usage {
                input_tokens: p["usage"]["input_tokens"].as_u64().unwrap_or(0),
                cached_tokens: p["usage"]["input_tokens_details"]["cached_tokens"].as_u64().unwrap_or(0),
                output_tokens: p["usage"]["output_tokens"].as_u64().unwrap_or(0),
                duration_ms: 0,
            },
        })
    }

    fn call_anthropic(&self, system: &str, history: &[Value]) -> Result<ModelReply> {
        let mut messages = to_anthropic_msgs(history);
        // Mark the latest message for prompt caching so multi-round history hits Anthropic's prefix cache.
        if let Some(last) = messages.last_mut() {
            if let Some(arr) = last["content"].as_array_mut() {
                if let Some(block) = arr.last_mut() {
                    block["cache_control"] = json!({"type": "ephemeral"});
                }
            }
        }
        let body = json!({
            "model": self.config.model,
            "max_tokens": 8192,
            "system": [{"type": "text", "text": system, "cache_control": {"type": "ephemeral"}}],
            "messages": messages,
            "tools": [{"name": "bash", "description": "Run bash in YOHAKU_WORKSPACE.", "input_schema": bash_schema()}],
        });
        let p = self.post_json(&body, true)?;
        let mut text = Vec::new();
        let mut calls = Vec::new();
        for block in p["content"].as_array().into_iter().flatten() {
            match block["type"].as_str() {
                Some("text") => if let Some(t) = block["text"].as_str() { text.push(t); },
                Some("tool_use") => calls.push(ToolCall {
                    id: str_or_uuid(&block["id"]),
                    name: block["name"].as_str().unwrap_or("").into(),
                    arguments: block["input"].clone(),
                }),
                _ => {}
            }
        }
        let input = p["usage"]["input_tokens"].as_u64().unwrap_or(0);
        let cached = p["usage"]["cache_read_input_tokens"].as_u64().unwrap_or(0);
        Ok(ModelReply {
            text: text.join("\n"),
            tool_calls: calls,
            usage: Usage {
                input_tokens: input + cached,
                cached_tokens: cached,
                output_tokens: p["usage"]["output_tokens"].as_u64().unwrap_or(0),
                duration_ms: 0,
            },
        })
    }
}

fn bash_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "command": {"type": "string"},
            "timeout_s": {"type": "integer", "minimum": 1, "maximum": 3600}
        },
        "required": ["command"],
        "additionalProperties": false
    })
}

fn str_or_uuid(v: &Value) -> String {
    v.as_str().map(str::to_owned).unwrap_or_else(|| format!("call_{}", uuid::Uuid::new_v4().simple()))
}

fn parse_json_str(s: Option<&str>) -> Value {
    s.and_then(|raw| serde_json::from_str(raw).ok()).unwrap_or_else(|| json!({}))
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
            if let Some(calls) = msg["tool_calls"].as_array().filter(|a| !a.is_empty()) {
                out["tool_calls"] = json!(calls.iter().map(|c| json!({
                    "id": c["id"], "type": "function",
                    "function": {"name": c["name"], "arguments": c["arguments"].to_string()}
                })).collect::<Vec<_>>());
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
            for u in msg["images"].as_array().into_iter().flatten().filter_map(Value::as_str) {
                parts.push(json!({"type": "input_image", "image_url": u}));
            }
            out.push(json!({"role": "user", "content": parts}));
        }
        Some("assistant") => {
            if let Some(t) = msg["content"].as_str().filter(|s| !s.is_empty()) {
                out.push(json!({"role": "assistant", "content": [{"type": "output_text", "text": t}]}));
            }
            for c in msg["tool_calls"].as_array().into_iter().flatten() {
                out.push(json!({"type": "function_call", "call_id": c["id"], "name": c["name"], "arguments": c["arguments"].to_string()}));
            }
        }
        Some("tool") => out.push(json!({"type": "function_call_output", "call_id": msg["tool_call_id"], "output": msg["content"].as_str().unwrap_or("")})),
        _ => {}
    }
}

fn to_anthropic_msgs(history: &[Value]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    let push = |out: &mut Vec<Value>, role: &str, mut blocks: Vec<Value>| {
        if let Some(last) = out.last_mut().filter(|m| m["role"].as_str() == Some(role)) {
            if let Some(arr) = last["content"].as_array_mut() {
                arr.append(&mut blocks);
                return;
            }
        }
        out.push(json!({"role": role, "content": blocks}));
    };
    for msg in history {
        match msg["role"].as_str() {
            Some("user") => {
                let mut blocks = Vec::new();
                for url in msg["images"].as_array().into_iter().flatten().filter_map(Value::as_str) {
                    if let Some((meta, data)) = url.strip_prefix("data:").and_then(|s| s.split_once(',')) {
                        if let Some(media_type) = meta.strip_suffix(";base64") {
                            blocks.push(json!({"type": "image", "source": {"type": "base64", "media_type": media_type, "data": data}}));
                        }
                    }
                }
                let text = msg["content"].as_str().unwrap_or("");
                if !text.is_empty() || blocks.is_empty() {
                    blocks.push(json!({"type": "text", "text": text}));
                }
                push(&mut out, "user", blocks);
            }
            Some("assistant") => {
                let mut blocks = Vec::new();
                if let Some(t) = msg["content"].as_str().filter(|s| !s.is_empty()) {
                    blocks.push(json!({"type": "text", "text": t}));
                }
                for c in msg["tool_calls"].as_array().into_iter().flatten() {
                    blocks.push(json!({"type": "tool_use", "id": c["id"], "name": c["name"], "input": c["arguments"]}));
                }
                if !blocks.is_empty() {
                    push(&mut out, "assistant", blocks);
                }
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
        let cfg = ProviderConfig::from_lookup(|k| (k == "OPENAI_API_KEY").then(|| "sk-t".into())).unwrap();
        assert_eq!(cfg.protocol, Protocol::OpenAiResponses);

        let cfg = ProviderConfig::from_lookup(|k| (k == "ANTHROPIC_API_KEY").then(|| "sk-a".into())).unwrap();
        assert_eq!(cfg.protocol, Protocol::Anthropic);

        let cfg = ProviderConfig::from_lookup(|k| match k {
            "OPENAI_BASE_URL" => Some("http://127.0.0.1:8080/v1".into()),
            "OPENAI_MODEL" => Some("qwen3".into()),
            _ => None,
        }).unwrap();
        assert_eq!(cfg.protocol, Protocol::OpenAiCompat);
        assert_eq!(cfg.url, "http://127.0.0.1:8080/v1/chat/completions");
    }
}
