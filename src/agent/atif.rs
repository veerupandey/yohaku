use crate::{
    memory, model, secrets,
    session::{self, Meter},
};
use serde_json::{json, Value};
use std::{collections::BTreeMap, fs, path::PathBuf};

pub(super) struct AtifWriter { path: PathBuf, session_id: String, model_name: String, steps: Vec<Value> }

impl AtifWriter {
    pub(super) fn new(path: Option<PathBuf>, session_id: &str, model_name: &str, system: &str, user: &str, meter: &Meter) -> Option<Self> {
        let path = path?;
        let w = Self {
            path,
            session_id: session_id.to_owned(),
            model_name: model_name.to_owned(),
            steps: vec![
                json!({"step_id": 1, "source": "system", "message": system}),
                json!({"step_id": 2, "source": "user", "message": user}),
            ],
        };
        w.flush(meter);
        Some(w)
    }

    pub(super) fn push_user(&mut self, msg: &str, meter: &Meter) {
        let id = self.steps.len() + 1;
        self.steps.push(json!({"step_id": id, "source": "user", "message": msg}));
        self.flush(meter);
    }

    pub(super) fn record_agent(
        &mut self, reply: &model::ModelReply, reasoning: Option<&str>, msg: &str,
        results: Option<&[(String, String)]>, secret_map: &BTreeMap<String, String>, meter: &Meter,
    ) {
        let id = self.steps.len() + 1;
        let mut step = json!({
            "step_id": id, "source": "agent", "model_name": self.model_name, "message": msg,
            "metrics": {"prompt_tokens": reply.usage.input_tokens, "completion_tokens": reply.usage.output_tokens, "cached_tokens": reply.usage.cached_tokens},
        });
        if let Some(r) = reasoning.filter(|s| !s.is_empty()) { step["reasoning_content"] = json!(secrets::redact(r, secret_map)); }
        if let Some(res) = results.filter(|_| !reply.tool_calls.is_empty()) {
            step["tool_calls"] = json!(reply.tool_calls.iter().map(|tc| {
                let mut args = if tc.arguments.is_object() { tc.arguments.clone() } else { json!({}) };
                memory::redact_history_value(std::slice::from_mut(&mut args), secret_map);
                json!({"tool_call_id": tc.id, "function_name": tc.name, "arguments": args})
            }).collect::<Vec<_>>());
            step["observation"] = json!({"results": res.iter().map(|(cid, out)| json!({"source_call_id": cid, "content": secrets::redact(out, secret_map)})).collect::<Vec<_>>()});
        }
        self.steps.push(step);
        self.flush(meter);
    }

    fn flush(&self, meter: &Meter) {
        let doc = json!({
            "schema_version": "ATIF-v1.6",
            "session_id": self.session_id,
            "agent": {"name": "yohaku", "version": env!("CARGO_PKG_VERSION"), "model_name": self.model_name},
            "steps": self.steps,
            "final_metrics": {
                "total_prompt_tokens": meter.input_tokens, "total_completion_tokens": meter.output_tokens,
                "total_cached_tokens": meter.cached_tokens, "total_cost_usd": meter.estimated_cost_usd,
                "total_steps": self.steps.len(),
            },
        });
        if let Some(parent) = self.path.parent().filter(|p| !p.as_os_str().is_empty()) { let _ = fs::create_dir_all(parent); }
        if let Ok(bytes) = serde_json::to_vec_pretty(&doc) { let _ = session::write_atomic(&self.path, &bytes, false); }
    }
}

pub(super) fn extract_reasoning_text(items: &[Value]) -> Option<String> {
    let mut parts = Vec::new();
    for item in items {
        if let Some(s) = item["reasoning_content"].as_str().or_else(|| item["thinking"].as_str()).filter(|s| !s.is_empty()) { parts.push(s.to_owned()); }
        for s in item["summary"].as_array().into_iter().flatten().filter_map(|p| p["text"].as_str()).filter(|s| !s.is_empty()) { parts.push(s.to_owned()); }
    }
    (!parts.is_empty()).then(|| parts.join("\n"))
}
