use crate::{
    bash, chrome_cdp, memory,
    model::{self, ModelApiError, ModelClient, ToolCall},
    prompt, secrets,
    session::{self, Meter, SessionPaths},
};
use anyhow::{anyhow, bail, Result};
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs,
    path::PathBuf,
    sync::{atomic::{AtomicBool, Ordering}, Arc, Mutex},
};

#[derive(Debug, Clone)]
pub struct SteerMessage {
    pub text: String,
    pub images: Vec<String>,
}

pub type SteerQueue = Arc<Mutex<VecDeque<SteerMessage>>>;

#[derive(Debug, Clone)]
pub struct AgentOptions {
    pub chrome_cdp: Option<String>,
    pub chrome_data_dir: Option<PathBuf>,
    pub max_rounds: usize,
    pub steer_queue: Option<SteerQueue>,
    pub atif_path: Option<PathBuf>,
}

impl Default for AgentOptions {
    fn default() -> Self {
        Self { chrome_cdp: None, chrome_data_dir: None, max_rounds: 100, steer_queue: None, atif_path: None }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct TurnOutput {
    pub session: String,
    pub reply: String,
    pub files: Vec<String>,
    pub meter: Meter,
    pub cancelled: bool,
}

pub fn run_turn(
    model: &ModelClient,
    paths: &SessionPaths,
    options: &AgentOptions,
    user_text: &str,
    images: Vec<String>,
    cancelled: &Arc<AtomicBool>,
    mut on_event: impl FnMut(&str),
) -> Result<TurnOutput> {
    paths.ensure_dirs()?;

    let secret_map = secrets::resolve_all(&paths.root);
    let (mut history, corrupt_note) = match paths.load_history() {
        Ok(h) => (repair_orphaned_tool_calls(h), None),
        Err(err) => {
            let backup = paths.session_dir.join(format!("history.corrupt.{}.json", session::now_ms()));
            let _ = fs::rename(&paths.history, &backup);
            let _ = paths.save_history(&[]);
            (Vec::new(), Some(format!("[note] Previous history.json was corrupted ({err}); backed up to {} and reset.\n\n", backup.display())))
        }
    };
    let mut user_msg = json!({"role": "user", "content": match corrupt_note { Some(n) => format!("{n}{user_text}"), None => user_text.to_owned() }});
    if !images.is_empty() { user_msg["images"] = json!(images); }
    history.push(user_msg);
    memory::redact_history_value(&mut history, &secret_map);
    paths.save_history(&history)?;
    let mut last_good_history = history.clone();

    let mut meter = paths.load_meter();
    meter.turns += 1;

    let global_mem = memory::load_bounded_memory(&paths.global_memory, memory::MEMORY_MAX_BYTES, &secret_map);
    let session_mem = memory::load_bounded_memory(&paths.memory, memory::MEMORY_MAX_BYTES, &secret_map);
    let (memory_files, memory_omitted) = memory::list_memory_files(&paths.root, 30);
    let skills = session::list_skills(&paths.root);
    let secret_names = secrets::list_names(&paths.root);
    let mut chrome = chrome_cdp::discover(Some(&paths.root), options.chrome_cdp.as_deref(), options.chrome_data_dir.as_deref());
    let sys = prompt::system_prompt(paths, chrome.as_ref(), &global_mem, &session_mem, &memory_files, memory_omitted, &skills, &secret_names);

    let ctx_window = memory::context_window_for_model(model.model_name());
    let atif_user = history.last().and_then(|m| m["content"].as_str()).unwrap_or("");
    let mut atif = AtifWriter::new(
        options.atif_path.clone().or_else(|| session::env_str("YOHAKU_ATIF_PATH").map(PathBuf::from)),
        &paths.session_id,
        model.model_name(),
        &sys,
        atif_user,
        &meter,
    );
    let mut edited_pending = false;
    let mut overflow_trims = 0u8;
    let mut trunc_retries = 0u8;
    let mut in_turn_reasoning: HashMap<String, Vec<Value>> = HashMap::new();

    for round in 0..options.max_rounds {
        if cancelled.load(Ordering::Relaxed) {
            let _ = paths.save_meter(&meter);
            return Ok(TurnOutput { session: paths.session_id.clone(), reply: "Stopped.".into(), files: Vec::new(), meter, cancelled: true });
        }

        if let Some(q) = &options.steer_queue {
            let drained: Vec<SteerMessage> = q.lock().map(|mut g| g.drain(..).collect()).unwrap_or_default();
            if !drained.is_empty() {
                for item in drained {
                    let text = secrets::redact(&item.text, &secret_map);
                    if let Some(w) = &mut atif { w.push_user(&text, &meter); }
                    let mut m = json!({"role": "user", "content": text});
                    if !item.images.is_empty() { m["images"] = json!(item.images); }
                    history.push(m.clone());
                    // Keep last_good_history valid without absorbing unaccepted edits
                    last_good_history.push(m);
                }
                paths.save_history(&history)?;
            }
        }

        on_event(&format!("thinking (round {})", round + 1));
        let mut reply_opt = None;
        let (mut reverted, mut stripped_imgs) = (false, false);
        for _attempt in 0..5 {
            let outbound = attach_in_turn_reasoning(&history, &in_turn_reasoning);
            match model.complete_with_workspace(&paths.session_id, &sys, outbound.as_deref().unwrap_or(&history), Some(&paths.workspace)) {
                Ok(r) => {
                    edited_pending = false;
                    overflow_trims = 0;
                    last_good_history = history.clone();
                    reply_opt = Some(r);
                    break;
                }
                Err(err) => {
                    if let Some(api_err) = err.downcast_ref::<ModelApiError>() {
                        if !in_turn_reasoning.is_empty() && api_err.is_reasoning_error() {
                            in_turn_reasoning.clear();
                            continue;
                        }
                        if !stripped_imgs && api_err.is_image_error() && model::strip_images_from_history(&mut history) > 0 {
                            stripped_imgs = true;
                            paths.save_history(&history)?;
                            continue;
                        }
                        if edited_pending && !reverted && api_err.is_transcript_rejection() {
                            reverted = true;
                            edited_pending = false;
                            in_turn_reasoning.clear();
                            history = last_good_history.clone();
                            let snippet = &api_err.body[..session::floor_char_boundary(&api_err.body, 600)];
                            history.push(json!({"role": "user", "content": format!("[harness] the API rejected your edited history.json (HTTP {}); restored last accepted history. Error: {snippet}", api_err.status)}));
                            paths.save_history(&history)?;
                            continue;
                        }
                        let high_ctx_400 = api_err.is_transcript_rejection() && meter.last_context_tokens >= 128_000.min(ctx_window / 2);
                        if overflow_trims < 2 && (api_err.is_context_overflow() || high_ctx_400) && memory::archive_and_trim_history(paths, &mut history, &mut meter, &secret_map).unwrap_or(false) {
                            overflow_trims += 1;
                            edited_pending = false;
                            in_turn_reasoning.clear();
                            last_good_history = history.clone();
                            paths.save_history(&history)?;
                            paths.save_meter(&meter)?;
                            continue;
                        }
                    }
                    return Err(err);
                }
            }
        }
        let reply = reply_opt.ok_or_else(|| anyhow!("model call failed after recovery attempts"))?;
        meter.record_model_call(reply.usage.input_tokens, reply.usage.cached_tokens, reply.usage.output_tokens, reply.usage.duration_ms);

        if reply.tool_calls.is_empty() {
            let reason_txt = extract_reasoning_text(&reply.reasoning);
            if reply.truncated && trunc_retries < 3 {
                trunc_retries += 1;
                let partial_text = if reply.text.trim().is_empty() { String::new() } else { secrets::redact(&reply.text, &secret_map) };
                if let Some(w) = &mut atif {
                    w.record_agent(&reply, reason_txt.as_deref(), &partial_text, None, &secret_map, &meter);
                    w.push_user("[truncated: max_tokens]", &meter);
                }
                if !partial_text.is_empty() {
                    let partial = json!({"role": "assistant", "content": partial_text});
                    history.push(partial.clone());
                    last_good_history.push(partial);
                }
                let signal = json!({"role": "user", "content": "[truncated: max_tokens]"});
                history.push(signal.clone());
                last_good_history.push(signal);
                paths.save_history(&history)?;
                paths.save_meter(&meter)?;
                continue;
            }
            let final_text = if reply.text.trim().is_empty() { "Done.".into() } else { secrets::redact(&reply.text, &secret_map) };
            if let Some(w) = &mut atif { w.record_agent(&reply, reason_txt.as_deref(), &final_text, None, &secret_map, &meter); }
            history.push(json!({"role": "assistant", "content": final_text}));
            paths.save_history(&history)?;
            if options.steer_queue.as_ref().is_some_and(|q| q.lock().ok().is_some_and(|g| !g.is_empty())) {
                last_good_history = history.clone();
                continue;
            }
            paths.save_meter(&meter)?;
            let files = paths.drain_outbox()?.into_iter().map(|p| p.display().to_string()).collect();
            return Ok(TurnOutput { session: paths.session_id.clone(), reply: final_text, files, meter, cancelled: false });
        }
        trunc_retries = 0;

        let reason_txt = extract_reasoning_text(&reply.reasoning);
        if !reply.reasoning.is_empty() {
            in_turn_reasoning.insert(reply.tool_calls[0].id.clone(), reply.reasoning.clone());
        }
        let mut in_flight_assistant = json!({"role": "assistant", "content": reply.text, "tool_calls": reply.tool_calls});
        memory::redact_history_value(std::slice::from_mut(&mut in_flight_assistant), &secret_map);
        history.push(in_flight_assistant.clone());
        last_good_history.push(in_flight_assistant.clone());
        let saved_bytes = serde_json::to_vec_pretty(&history)?;
        let saved_hash = memory::fnv1a_64(&saved_bytes);
        let before_len = history.len();
        session::write_atomic(&paths.history, &saved_bytes, false)?;

        if chrome.is_none() {
            chrome = chrome_cdp::discover(Some(&paths.root), options.chrome_cdp.as_deref(), options.chrome_data_dir.as_deref());
        }

        let results: Vec<(String, String)> = std::thread::scope(|scope| {
            let handles: Vec<_> = reply.tool_calls.iter().map(|call| {
                let c = chrome.clone();
                scope.spawn(move || execute_call(paths, c.as_ref(), call, cancelled))
            }).collect();
            handles.into_iter().zip(&reply.tool_calls).map(|(h, call)| {
                (call.id.clone(), h.join().unwrap_or_else(|_| json!({"error": "tool thread panicked"}).to_string()))
            }).collect()
        });

        meter.tool_calls += reply.tool_calls.len() as u64;
        if let Some(w) = &mut atif {
            let msg_text = secrets::redact(&reply.text, &secret_map);
            w.record_agent(&reply, reason_txt.as_deref(), &msg_text, Some(&results), &secret_map, &meter);
        }

        let (edit_note, extra_after) = adopt_history_edit(paths, &mut history, saved_hash, saved_bytes.len(), before_len, in_flight_assistant, &results, &secret_map, &mut edited_pending, &mut meter);
        paths.save_meter(&meter)?;

        let meter_line = meter.summary_line_with_window(ctx_window, history.len() + results.len() + extra_after.len());
        for (idx, (call_id, content)) in results.into_iter().enumerate() {
            let base_body = format!("{content}\n[meter] {meter_line}");
            last_good_history.push(json!({"role": "tool", "tool_call_id": call_id, "content": base_body}));
            let body = if idx == 0 {
                match &edit_note { Some(n) => format!("{base_body}\n{n}"), None => base_body }
            } else { base_body };
            history.push(json!({"role": "tool", "tool_call_id": call_id, "content": body}));
        }
        history.extend(extra_after);
        paths.save_history(&history)?;
    }

    let _ = paths.save_meter(&meter);
    bail!("Reached max tool rounds ({}) in one turn", options.max_rounds)
}

fn execute_call(paths: &SessionPaths, chrome: Option<&chrome_cdp::ChromeEndpoints>, call: &ToolCall, cancelled: &Arc<AtomicBool>) -> String {
    if call.name != "bash" {
        return json!({"error": format!("unknown tool '{}'; only 'bash' is available", call.name)}).to_string();
    }
    let Some(command) = call.arguments["command"].as_str() else {
        return json!({"error": "missing required string argument 'command'"}).to_string();
    };
    let timeout_s = call.arguments["timeout_s"].as_u64().unwrap_or(120);
    match bash::run(paths, chrome, command, timeout_s, cancelled) {
        Ok(res) => serde_json::to_string(&res).unwrap_or(res.output),
        Err(err) => json!({"error": format!("{err:#}")}).to_string(),
    }
}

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

fn attach_in_turn_reasoning(history: &[Value], reasoning: &HashMap<String, Vec<Value>>) -> Option<Vec<Value>> {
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
fn adopt_history_edit(
    paths: &SessionPaths, history: &mut Vec<Value>, saved_hash: u64, before_bytes: usize, before_len: usize,
    in_flight: Value, results: &[(String, String)], secret_map: &std::collections::BTreeMap<String, String>,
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

struct AtifWriter { path: PathBuf, session_id: String, model_name: String, steps: Vec<Value> }

impl AtifWriter {
    fn new(path: Option<PathBuf>, session_id: &str, model_name: &str, system: &str, user: &str, meter: &Meter) -> Option<Self> {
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

    fn push_user(&mut self, msg: &str, meter: &Meter) {
        let id = self.steps.len() + 1;
        self.steps.push(json!({"step_id": id, "source": "user", "message": msg}));
        self.flush(meter);
    }

    fn record_agent(
        &mut self, reply: &model::ModelReply, reasoning: Option<&str>, msg: &str,
        results: Option<&[(String, String)]>, secret_map: &std::collections::BTreeMap<String, String>, meter: &Meter,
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

fn extract_reasoning_text(items: &[Value]) -> Option<String> {
    let mut parts = Vec::new();
    for item in items {
        if let Some(s) = item["reasoning_content"].as_str().or_else(|| item["thinking"].as_str()).filter(|s| !s.is_empty()) { parts.push(s.to_owned()); }
        for s in item["summary"].as_array().into_iter().flatten().filter_map(|p| p["text"].as_str()).filter(|s| !s.is_empty()) { parts.push(s.to_owned()); }
    }
    (!parts.is_empty()).then(|| parts.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repairs_orphaned_tool_calls_after_interruption() {
        let broken = vec![
            json!({"role": "user", "content": "hi"}),
            json!({"role": "assistant", "content": "", "tool_calls": [{"id": "call_1", "name": "bash", "arguments": {"command": "sleep 5"}}]}),
            json!({"role": "user", "content": "are you there?"}),
        ];
        let fixed = repair_orphaned_tool_calls(broken);
        assert_eq!(fixed.len(), 4);
        assert_eq!(fixed[2]["tool_call_id"], "call_1");
    }

    #[test]
    fn auto_recovers_from_corrupt_history_file() {
        use crate::model::{Protocol, ProviderConfig};
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;

        let dir = std::env::temp_dir().join(format!("yh-corrupt-{}", uuid::Uuid::new_v4().simple()));
        let paths = SessionPaths::from_root(&dir, "broken");
        paths.ensure_dirs().unwrap();
        fs::write(&paths.history, "{not valid json array").unwrap();

        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let mut r = BufReader::new(s.try_clone().unwrap());
                let (mut l, mut cl) = (String::new(), 0usize);
                while r.read_line(&mut l).unwrap_or(0) > 0 && !l.trim().is_empty() {
                    if let Some((k, v)) = l.trim().split_once(':') {
                        if k.eq_ignore_ascii_case("content-length") { cl = v.trim().parse().unwrap_or(0); }
                    }
                    l.clear();
                }
                let mut b = vec![0u8; cl];
                let _ = r.read_exact(&mut b);
                let resp = br#"{"choices":[{"message":{"role":"assistant","content":"RECOVERED"}}],"usage":{"prompt_tokens":10,"completion_tokens":2}}"#;
                let _ = s.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", resp.len()).as_bytes());
                let _ = s.write_all(resp);
            }
        });
        let model = ModelClient::new(ProviderConfig { protocol: Protocol::OpenAiCompat, url: format!("http://127.0.0.1:{port}/v1/chat/completions"), api_key: String::new(), model: "mock".into(), effort: None }).unwrap();
        let out = run_turn(&model, &paths, &AgentOptions::default(), "hello", vec![], &Arc::new(AtomicBool::new(false)), |_| {}).unwrap();
        assert_eq!(out.reply, "RECOVERED");
        assert_eq!(paths.load_history().unwrap().len(), 2);
        assert_eq!(fs::read_dir(&paths.session_dir).unwrap().filter_map(Result::ok).filter(|e| e.file_name().to_string_lossy().starts_with("history.corrupt.")).count(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    fn spawn_seq_mock(handler: impl Fn(usize, Value) -> (u16, Value) + Send + Sync + 'static) -> String {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;
        use std::sync::atomic::AtomicUsize;

        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let step = Arc::new(AtomicUsize::new(0));
        let handler = Arc::new(handler);
        std::thread::spawn(move || {
            for mut s in listener.incoming().flatten() {
                let n = step.fetch_add(1, Ordering::SeqCst);
                let mut r = BufReader::new(s.try_clone().unwrap());
                let (mut l, mut cl) = (String::new(), 0usize);
                while r.read_line(&mut l).unwrap_or(0) > 0 && !l.trim().is_empty() {
                    if let Some((k, v)) = l.trim().split_once(':') {
                        if k.eq_ignore_ascii_case("content-length") { cl = v.trim().parse().unwrap_or(0); }
                    }
                    l.clear();
                }
                let mut b = vec![0u8; cl];
                let _ = r.read_exact(&mut b);
                let req: Value = serde_json::from_slice(&b).unwrap_or(Value::Null);
                let (status, body) = handler(n, req);
                let resp = serde_json::to_vec(&body).unwrap();
                let reason = if status == 200 { "OK" } else { "Bad Request" };
                let _ = s.write_all(format!("HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", resp.len()).as_bytes());
                let _ = s.write_all(&resp);
            }
        });
        format!("http://127.0.0.1:{port}/v1/chat/completions")
    }

    #[test]
    fn adopts_mid_turn_history_edit_and_resolves_local_images() {
        use crate::model::{Protocol, ProviderConfig};
        use std::sync::Mutex;

        let dir = std::env::temp_dir().join(format!("yh-edit-{}", uuid::Uuid::new_v4().simple()));
        let paths = SessionPaths::from_root(&dir, "edit-img");
        paths.ensure_dirs().unwrap();
        // Seed old noisy history + a tiny PNG header in workspace
        paths.save_history(&[
            json!({"role": "user", "content": "old noisy turn"}),
            json!({"role": "assistant", "content": "huge old reply"}),
        ]).unwrap();
        fs::write(paths.workspace.join("shot.png"), [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]).unwrap();

        let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let cap2 = captured.clone();
        let edit_cmd = if cfg!(windows) {
            r#"python -c "import json,os; p=os.environ['YOHAKU_HISTORY']; h=json.load(open(p)); h=[m for m in h if m.get('content')!='huge old reply']; h.append({'role':'user','content':'inspect','images':['shot.png']}); json.dump(h,open(p,'w'))""#
        } else {
            r#"python3 -c 'import json,os; p=os.environ["YOHAKU_HISTORY"]; h=json.load(open(p)); h=[m for m in h if m.get("content")!="huge old reply"]; h.append({"role":"user","content":"inspect","images":["shot.png"]}); json.dump(h,open(p,"w"))'"#
        }.to_owned();

        let url = spawn_seq_mock(move |step, req| {
            cap2.lock().unwrap().push(req);
            if step == 0 {
                (200, json!({"choices": [{"message": {"role": "assistant", "content": null, "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "bash", "arguments": json!({"command": edit_cmd, "timeout_s": 10}).to_string()}}]}}], "usage": {"prompt_tokens": 100, "completion_tokens": 20}}))
            } else {
                (200, json!({"choices": [{"message": {"role": "assistant", "content": "SAW_IMAGE_AND_PRUNED"}}], "usage": {"prompt_tokens": 80, "completion_tokens": 10}}))
            }
        });

        let model = ModelClient::new(ProviderConfig { protocol: Protocol::OpenAiCompat, url, api_key: String::new(), model: "mock".into(), effort: None }).unwrap();
        let out = run_turn(&model, &paths, &AgentOptions::default(), "prune and inspect", vec![], &Arc::new(AtomicBool::new(false)), |_| {}).unwrap();
        assert_eq!(out.reply, "SAW_IMAGE_AND_PRUNED");
        assert_eq!(out.meter.context_edits, 1);

        let second_msgs = captured.lock().unwrap()[1]["messages"].as_array().unwrap().clone();
        let serialized = serde_json::to_string(&second_msgs).unwrap();
        assert!(!second_msgs.iter().any(|m| m["role"] == "assistant" && m["content"] == "huge old reply"));
        assert!(serialized.contains("loaded your edited history.json"));
        assert!(serialized.contains("data:image/png;base64,"));
        // Verify tool result precedes the appended image user message
        let tool_idx = second_msgs.iter().position(|m| m["role"] == "tool").unwrap();
        let img_idx = second_msgs.iter().rposition(|m| m["role"] == "user").unwrap();
        assert!(tool_idx < img_idx);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rolls_back_history_when_api_rejects_agent_edit() {
        use crate::model::{Protocol, ProviderConfig};
        use std::sync::Mutex;

        let dir = std::env::temp_dir().join(format!("yh-rb-{}", uuid::Uuid::new_v4().simple()));
        let paths = SessionPaths::from_root(&dir, "rollback");
        paths.ensure_dirs().unwrap();

        let bad_edit_cmd = if cfg!(windows) {
            r#"python -c "import json,os; json.dump([{'role':'bogus','content':'bad'}], open(os.environ['YOHAKU_HISTORY'],'w'))""#
        } else {
            r#"python3 -c 'import json,os; json.dump([{"role":"bogus","content":"bad"}], open(os.environ["YOHAKU_HISTORY"],"w"))'"#
        }.to_owned();

        let seen: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        let url = spawn_seq_mock(move |step, req| {
            seen2.lock().unwrap().push(req);
            match step {
                0 => (200, json!({"choices": [{"message": {"role": "assistant", "content": null, "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "bash", "arguments": json!({"command": bad_edit_cmd, "timeout_s": 10}).to_string()}}]}}], "usage": {"prompt_tokens": 50, "completion_tokens": 10}})),
                1 => (400, json!({"error": {"message": "invalid role 'bogus' in messages"}})),
                _ => (200, json!({"choices": [{"message": {"role": "assistant", "content": "RECOVERED_AFTER_ROLLBACK"}}], "usage": {"prompt_tokens": 60, "completion_tokens": 10}})),
            }
        });

        let model = ModelClient::new(ProviderConfig { protocol: Protocol::OpenAiCompat, url, api_key: String::new(), model: "mock".into(), effort: None }).unwrap();
        let out = run_turn(&model, &paths, &AgentOptions::default(), "test rollback", vec![], &Arc::new(AtomicBool::new(false)), |_| {}).unwrap();
        assert_eq!(out.reply, "RECOVERED_AFTER_ROLLBACK");
        let retry_req = seen.lock().unwrap()[2].clone();
        let retry_payload = serde_json::to_string(&retry_req).unwrap();
        assert!(retry_payload.contains("API rejected your edited history.json"));
        assert!(!retry_req["messages"].as_array().unwrap().iter().any(|m| m["role"] == "bogus"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reactive_archive_and_trim_recovers_from_context_length_exceeded() {
        use crate::model::{Protocol, ProviderConfig};

        let dir = std::env::temp_dir().join(format!("yh-ovf-{}", uuid::Uuid::new_v4().simple()));
        let paths = SessionPaths::from_root(&dir, "overflow");
        paths.ensure_dirs().unwrap();
        paths.save_history(&[
            json!({"role": "user", "content": "a".repeat(45_000)}),
            json!({"role": "assistant", "content": "b".repeat(45_000)}),
            json!({"role": "user", "content": "earlier follow up"}),
            json!({"role": "assistant", "content": "earlier reply"}),
        ]).unwrap();

        let url = spawn_seq_mock(move |step, _req| match step {
            0 => (400, json!({"error": {"code": "context_length_exceeded", "message": "maximum context length exceeded"}})),
            _ => (200, json!({"choices": [{"message": {"role": "assistant", "content": "TRIMMED_AND_SUCCEEDED"}}], "usage": {"prompt_tokens": 120, "completion_tokens": 10}})),
        });

        let model = ModelClient::new(ProviderConfig { protocol: Protocol::OpenAiCompat, url, api_key: String::new(), model: "mock".into(), effort: None }).unwrap();
        let out = run_turn(&model, &paths, &AgentOptions::default(), "continue", vec![], &Arc::new(AtomicBool::new(false)), |_| {}).unwrap();
        assert_eq!(out.reply, "TRIMMED_AND_SUCCEEDED");
        assert_eq!(out.meter.compactions, 1);
        assert_eq!(fs::read_dir(&paths.session_dir).unwrap().filter_map(Result::ok).filter(|e| e.file_name().to_string_lossy().starts_with("history.archive.")).count(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn preserves_in_turn_reasoning_without_polluting_history_json() {
        use crate::model::{Protocol, ProviderConfig};

        let dir = std::env::temp_dir().join(format!("yh-rsn-{}", uuid::Uuid::new_v4().simple()));
        let paths = SessionPaths::from_root(&dir, "reasoning");
        paths.ensure_dirs().unwrap();

        let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let cap2 = captured.clone();
        let cmd = if cfg!(windows) { "Write-Output ok" } else { "echo ok" }.to_owned();

        let url = spawn_seq_mock(move |step, req| {
            cap2.lock().unwrap().push(req);
            if step == 0 {
                (200, json!({
                    "output": [
                        {"type": "reasoning", "id": "rs_1", "encrypted_content": "opaque_blob_xyz"},
                        {"type": "function_call", "call_id": "call_r1", "name": "bash", "arguments": json!({"command": cmd}).to_string()}
                    ],
                    "usage": {"input_tokens": 50, "output_tokens": 20}
                }))
            } else {
                (200, json!({
                    "output": [{"type": "message", "content": [{"type": "output_text", "text": "REASONING_KEPT"}]}],
                    "usage": {"input_tokens": 80, "output_tokens": 10}
                }))
            }
        });

        let model = ModelClient::new(ProviderConfig {
            protocol: Protocol::OpenAiResponses,
            url: url.replace("/v1/chat/completions", "/v1/responses"),
            api_key: String::new(),
            model: "gpt-5.4".into(),
            effort: None,
        }).unwrap();
        let out = run_turn(&model, &paths, &AgentOptions::default(), "think and run", vec![], &Arc::new(AtomicBool::new(false)), |_| {}).unwrap();
        assert_eq!(out.reply, "REASONING_KEPT");

        // Second outbound API request MUST include the reasoning item for continuity
        let req2 = serde_json::to_string(&captured.lock().unwrap()[1]).unwrap();
        assert!(req2.contains("opaque_blob_xyz"));

        // Persisted history.json MUST stay clean (no encrypted reasoning blobs)
        let on_disk = fs::read_to_string(&paths.history).unwrap();
        assert!(!on_disk.contains("opaque_blob_xyz"));
        assert!(!on_disk.contains("\"reasoning\""));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn mid_turn_history_edit_scales_meter_estimate_and_reports_msgs() {
        use crate::model::{Protocol, ProviderConfig};

        let dir = std::env::temp_dir().join(format!("yh-scale-{}", uuid::Uuid::new_v4().simple()));
        let paths = SessionPaths::from_root(&dir, "scale");
        paths.ensure_dirs().unwrap();
        paths.save_history(&[
            json!({"role": "user", "content": "old task"}),
            json!({"role": "assistant", "content": "x".repeat(12_000)}),
        ]).unwrap();

        let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let cap2 = captured.clone();
        let prune_cmd = if cfg!(windows) {
            r#"Set-Content -Path $env:YOHAKU_HISTORY -Value '[{"role":"user","content":"kept"}]'"#
        } else {
            r#"printf '[{"role":"user","content":"kept"}]' > "$YOHAKU_HISTORY""#
        }.to_owned();

        let url = spawn_seq_mock(move |step, req| {
            cap2.lock().unwrap().push(req);
            if step == 0 {
                (200, json!({"choices": [{"message": {"role": "assistant", "content": null, "tool_calls": [{"id": "c_prune", "type": "function", "function": {"name": "bash", "arguments": json!({"command": prune_cmd}).to_string()}}]}}], "usage": {"prompt_tokens": 200_000, "completion_tokens": 20}}))
            } else {
                (200, json!({"choices": [{"message": {"role": "assistant", "content": "SCALED_OK"}}], "usage": {"prompt_tokens": 25_000, "completion_tokens": 10}}))
            }
        });

        let model = ModelClient::new(ProviderConfig { protocol: Protocol::OpenAiCompat, url, api_key: String::new(), model: "gpt-6.1-terra".into(), effort: None }).unwrap();
        let out = run_turn(&model, &paths, &AgentOptions::default(), "prune old output", vec![], &Arc::new(AtomicBool::new(false)), |_| {}).unwrap();
        assert_eq!(out.reply, "SCALED_OK");
        assert_eq!(out.meter.context_edits, 1);

        let tool_msg = captured.lock().unwrap()[1]["messages"].as_array().unwrap().iter()
            .find(|m| m["role"] == "tool").unwrap()["content"].as_str().unwrap().to_owned();
        assert!(tool_msg.contains("[meter]") && tool_msg.contains("msgs="), "missing meter/msgs: {tool_msg}");
        assert!(!tool_msg.contains("ctx=200k/272k"), "expected scaled-down context estimate, got: {tool_msg}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn continues_on_truncated_reply_and_replays_compat_reasoning_content() {
        use crate::model::{Protocol, ProviderConfig};

        let dir = std::env::temp_dir().join(format!("yh-nudge-{}", uuid::Uuid::new_v4().simple()));
        let paths = SessionPaths::from_root(&dir, "nudge");
        paths.ensure_dirs().unwrap();

        let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let cap2 = captured.clone();
        let url = spawn_seq_mock(move |step, req| {
            cap2.lock().unwrap().push(req);
            match step {
                0 => (200, json!({"choices": [{"message": {"role": "assistant", "content": ""}, "finish_reason": "length"}], "usage": {"prompt_tokens": 50, "completion_tokens": 100}})),
                1 => (200, json!({"choices": [{"message": {"role": "assistant", "content": "", "reasoning_content": "deep_cot_step", "tool_calls": [{"id": "c_nudge", "type": "function", "function": {"name": "bash", "arguments": "{\"command\":\"echo ok\"}"}}]}, "finish_reason": "tool_calls"}], "usage": {"prompt_tokens": 80, "completion_tokens": 25}})),
                _ => (200, json!({"choices": [{"message": {"role": "assistant", "content": "RECOVERED_AFTER_NUDGE"}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 110, "completion_tokens": 10}})),
            }
        });

        let model = ModelClient::new(ProviderConfig { protocol: Protocol::OpenAiCompat, url, api_key: String::new(), model: "deepseek/deepseek-v4.1-flash".into(), effort: None }).unwrap();
        let out = run_turn(&model, &paths, &AgentOptions::default(), "solve task", vec![], &Arc::new(AtomicBool::new(false)), |_| {}).unwrap();
        assert_eq!(out.reply, "RECOVERED_AFTER_NUDGE");

        let reqs = captured.lock().unwrap();
        assert_eq!(reqs.len(), 3);
        let req3 = serde_json::to_string(&reqs[2]).unwrap();
        assert!(req3.contains("deep_cot_step"), "expected in-turn reasoning_content replay in step 2: {req3}");

        let on_disk = fs::read_to_string(&paths.history).unwrap();
        assert!(!on_disk.contains("deep_cot_step"), "reasoning_content must not pollute history.json");
        assert!(on_disk.contains("[truncated: max_tokens]"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn high_context_generic_400_triggers_archive_and_trim() {
        use crate::model::{Protocol, ProviderConfig};

        let dir = std::env::temp_dir().join(format!("yh-ovf400-{}", uuid::Uuid::new_v4().simple()));
        let paths = SessionPaths::from_root(&dir, "ovf400");
        paths.ensure_dirs().unwrap();
        paths.save_history(&[
            json!({"role": "user", "content": "q1"}),
            json!({"role": "assistant", "content": "a1"}),
            json!({"role": "user", "content": "q2"}),
            json!({"role": "assistant", "content": "a2"}),
        ]).unwrap();
        paths.save_meter(&Meter { last_context_tokens: 200_000, ..Meter::default() }).unwrap();

        let url = spawn_seq_mock(|step, _| match step {
            0 => (400, json!({"error": {"message": "The provider rejected this request (code: 400).", "type": "invalid_request_error"}})),
            _ => (200, json!({"choices": [{"message": {"role": "assistant", "content": "TRIMMED_OK"}}], "usage": {"prompt_tokens": 50_000, "completion_tokens": 5}})),
        });
        let model = ModelClient::new(ProviderConfig { protocol: Protocol::OpenAiCompat, url, api_key: String::new(), model: "thinkingmachines/inkling-2-mini".into(), effort: None }).unwrap();
        let out = run_turn(&model, &paths, &AgentOptions::default(), "next", vec![], &Arc::new(AtomicBool::new(false)), |_| {}).unwrap();
        assert_eq!(out.reply, "TRIMMED_OK");
        assert_eq!(out.meter.compactions, 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn writes_valid_atif_trajectory_with_redaction() {
        use crate::model::{Protocol, ProviderConfig};

        std::env::set_var("YOHAKU_SECRET_BACKEND", "file");
        let dir = std::env::temp_dir().join(format!("yh-atif-{}", uuid::Uuid::new_v4().simple()));
        let paths = SessionPaths::from_root(&dir, "atif");
        paths.ensure_dirs().unwrap();
        secrets::set(&dir, "my_tok", "super_secret_val_999").unwrap();
        let atif_file = dir.join("trajectory.json");

        let cmd = "echo ATIF_OUT_super_secret_val_999".to_owned();
        let url = spawn_seq_mock(move |step, _| match step {
            0 => (200, json!({"choices": [{"message": {"role": "assistant", "content": "Running check", "reasoning_content": "plan step", "tool_calls": [{"id": "c_atif", "type": "function", "function": {"name": "bash", "arguments": json!({"command": cmd}).to_string()}}]}}], "usage": {"prompt_tokens": 100, "prompt_tokens_details": {"cached_tokens": 20}, "completion_tokens": 15}})),
            _ => (200, json!({"choices": [{"message": {"role": "assistant", "content": "ALL_DONE"}}], "usage": {"prompt_tokens": 150, "prompt_tokens_details": {"cached_tokens": 80}, "completion_tokens": 10}})),
        });
        let model = ModelClient::new(ProviderConfig { protocol: Protocol::OpenAiCompat, url, api_key: String::new(), model: "mock-model".into(), effort: None }).unwrap();
        let opts = AgentOptions { atif_path: Some(atif_file.clone()), ..AgentOptions::default() };
        let out = run_turn(&model, &paths, &opts, "run check super_secret_val_999", vec![], &Arc::new(AtomicBool::new(false)), |_| {}).unwrap();
        assert_eq!(out.reply, "ALL_DONE");

        let traj: Value = serde_json::from_str(&fs::read_to_string(&atif_file).unwrap()).unwrap();
        assert_eq!(traj["schema_version"], "ATIF-v1.6");
        let steps = traj["steps"].as_array().unwrap();
        assert_eq!(steps.len(), 4);
        for (i, st) in steps.iter().enumerate() { assert_eq!(st["step_id"], i + 1); }
        assert_eq!(steps[2]["tool_calls"][0]["tool_call_id"], "c_atif");
        assert_eq!(steps[2]["observation"]["results"][0]["source_call_id"], "c_atif");
        assert_eq!(steps[2]["reasoning_content"], "plan step");
        assert_eq!(traj["final_metrics"]["total_steps"], 4);
        assert!(!serde_json::to_string(&traj).unwrap().contains("super_secret_val_999"));
        let _ = fs::remove_dir_all(&dir);
    }
}
