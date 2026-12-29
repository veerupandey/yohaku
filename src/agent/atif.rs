use crate::{memory, model, secrets, session::{self, Meter}};
use serde_json::{json, Value};
use std::{fs, path::PathBuf, sync::Arc};

pub(super) struct AtifWriter { path: PathBuf, session_id: String, model_name: String, start_meter: Meter, steps: Vec<Value> }

impl AtifWriter {
    pub(super) fn new(path: Option<PathBuf>, session_id: &str, model_name: &str, system: &str, user: &str, meter: &Meter) -> Option<Self> {
        let w = Self { path: path?, session_id: session_id.to_owned(), model_name: model_name.to_owned(), start_meter: meter.clone(), steps: vec![json!({"step_id": 1, "source": "system", "message": system}), json!({"step_id": 2, "source": "user", "message": user})] };
        w.flush(meter);
        Some(w)
    }

    pub(super) fn push_user(&mut self, msg: &str, meter: &Meter) {
        let id = self.steps.len() + 1;
        self.steps.push(json!({"step_id": id, "source": "user", "message": msg}));
        self.flush(meter);
    }

    pub(super) fn record_agent(&mut self, reply: &model::ModelReply, reasoning: Option<&str>, msg: &str, results: Option<&[(String, String)]>, redactor: &Arc<secrets::Redactor>, meter: &Meter) {
        let mut step = json!({"step_id": self.steps.len() + 1, "source": "agent", "model_name": self.model_name, "message": msg, "metrics": {"prompt_tokens": reply.usage.input_tokens, "completion_tokens": reply.usage.output_tokens, "cached_tokens": reply.usage.cached_tokens}});
        if let Some(r) = reasoning.filter(|s| !s.is_empty()) { step["reasoning_content"] = json!(redactor.redact_str(r)); }
        if let Some(res) = results.filter(|_| !reply.tool_calls.is_empty()) {
            step["tool_calls"] = json!(reply.tool_calls.iter().map(|tc| {
                let mut args = if tc.arguments.is_object() { tc.arguments.clone() } else { json!({}) };
                memory::redact_history_with_redactor(std::slice::from_mut(&mut args), redactor);
                json!({"tool_call_id": tc.id, "function_name": tc.name, "arguments": args})
            }).collect::<Vec<_>>());
            step["observation"] = json!({"results": res.iter().map(|(cid, out)| json!({"source_call_id": cid, "content": redactor.redact_str(out)})).collect::<Vec<_>>()});
        }
        self.steps.push(step);
        self.flush(meter);
    }

    fn flush(&self, meter: &Meter) {
        let d_in = meter.input_tokens.saturating_sub(self.start_meter.input_tokens);
        let d_out = meter.output_tokens.saturating_sub(self.start_meter.output_tokens);
        let d_cached = meter.cached_tokens.saturating_sub(self.start_meter.cached_tokens);
        let cost = if meter.pricing_configured { json!((meter.estimated_cost_usd - self.start_meter.estimated_cost_usd).max(0.0)) } else { Value::Null };
        let doc = json!({
            "schema_version": "ATIF-v1.6", "session_id": self.session_id,
            "agent": {"name": "yohaku", "version": env!("CARGO_PKG_VERSION"), "model_name": self.model_name}, "steps": self.steps,
            "final_metrics": {"total_prompt_tokens": d_in, "total_completion_tokens": d_out, "total_cached_tokens": d_cached, "total_cost_usd": cost, "total_steps": self.steps.len()},
        });
        if let Some(parent) = self.path.parent().filter(|p| !p.as_os_str().is_empty()) { let _ = fs::create_dir_all(parent); }
        let _ = session::write_json(&self.path, &doc, false);
    }
}

pub(super) fn extract_reasoning_text(items: &[Value]) -> Option<String> {
    fn collect(item: &Value, parts: &mut Vec<String>) {
        if let Some(s) = item["reasoning_content"].as_str().filter(|s| !s.is_empty()).or_else(|| item["thinking"].as_str().filter(|s| !s.is_empty())) { parts.push(s.to_owned()); }
        if let Some(arr) = item["reasoning_details"].as_array() {
            for d in arr {
                if let Some(s) = d["text"].as_str().filter(|s| !s.is_empty()).or_else(|| d["summary"].as_str().filter(|s| !s.is_empty())) { parts.push(s.to_owned()); }
            }
        }
        if let Some(arr) = item["_order"].as_array() {
            for entry in arr {
                if entry["k"].as_str() == Some("r") { collect(&entry["v"], parts); }
            }
        }
        for s in item["summary"].as_array().into_iter().flatten().filter_map(|p| p["text"].as_str()).filter(|s| !s.is_empty()) { parts.push(s.to_owned()); }
    }
    let mut parts = Vec::new();
    for item in items { collect(item, &mut parts); }
    (!parts.is_empty()).then(|| parts.join("\n"))
}
