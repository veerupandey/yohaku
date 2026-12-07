use crate::{
    bash, chrome_cdp,
    model::{ModelClient, ToolCall},
    prompt, secrets,
    session::{self, Meter, SessionPaths},
};
use anyhow::{bail, Result};
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    fs,
    path::PathBuf,
    sync::{atomic::{AtomicBool, Ordering}, Arc},
};

#[derive(Debug, Clone)]
pub struct AgentOptions {
    pub chrome_cdp: Option<String>,
    pub chrome_data_dir: Option<PathBuf>,
    pub max_rounds: usize,
}

impl Default for AgentOptions {
    fn default() -> Self {
        Self { chrome_cdp: None, chrome_data_dir: None, max_rounds: 100 }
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
    paths.save_history(&history)?;

    let mut meter = paths.load_meter();
    meter.turns += 1;

    let global_mem = fs::read_to_string(&paths.global_memory).unwrap_or_default();
    let session_mem = fs::read_to_string(&paths.memory).unwrap_or_default();
    let skills = session::list_skills(&paths.root);
    let secret_names = secrets::list_names(&paths.root);
    let mut chrome = chrome_cdp::discover(Some(&paths.root), options.chrome_cdp.as_deref(), options.chrome_data_dir.as_deref());
    let sys = prompt::system_prompt(paths, chrome.as_ref(), &global_mem, &session_mem, &skills, &secret_names);

    for round in 0..options.max_rounds {
        if cancelled.load(Ordering::Relaxed) {
            let _ = paths.save_meter(&meter);
            return Ok(TurnOutput { session: paths.session_id.clone(), reply: "Stopped.".into(), files: Vec::new(), meter, cancelled: true });
        }

        on_event(&format!("thinking (round {})", round + 1));
        let reply = model.complete(&paths.session_id, &sys, &history)?;
        meter.record_model_call(reply.usage.input_tokens, reply.usage.cached_tokens, reply.usage.output_tokens, reply.usage.duration_ms);

        if reply.tool_calls.is_empty() {
            let final_text = if reply.text.trim().is_empty() { "Done.".into() } else { reply.text };
            history.push(json!({"role": "assistant", "content": final_text}));
            paths.save_history(&history)?;
            paths.save_meter(&meter)?;
            let files = paths.drain_outbox()?.into_iter().map(|p| p.display().to_string()).collect();
            return Ok(TurnOutput { session: paths.session_id.clone(), reply: final_text, files, meter, cancelled: false });
        }

        history.push(json!({"role": "assistant", "content": reply.text, "tool_calls": reply.tool_calls}));
        paths.save_history(&history)?;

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
        paths.save_meter(&meter)?;

        let mut history_warning = None;
        match paths.load_history() {
            Ok(reloaded) => history = reloaded,
            Err(err) => history_warning = Some(format!("[note] history.json was invalid JSON ({err}); restored previous history.")),
        }
        let meter_line = meter.summary_line();
        let ctx_hint = context_hint(meter.last_context_tokens, std::env::var("YOHAKU_CONTEXT_WARN_TOKENS").ok().and_then(|v| v.parse().ok()).unwrap_or(180_000));
        for (idx, (call_id, content)) in results.into_iter().enumerate() {
            let mut body = format!("{content}\n[meter] {meter_line}");
            if idx == 0 {
                if let Some(h) = &ctx_hint { body.push('\n'); body.push_str(h); }
                if let Some(w) = &history_warning { body.push('\n'); body.push_str(w); }
            }
            history.push(json!({"role": "tool", "tool_call_id": call_id, "content": body}));
        }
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

pub fn context_hint(last_context_tokens: u64, threshold: u64) -> Option<String> {
    (threshold > 0 && last_context_tokens >= threshold).then(|| format!(
        "[context-hint] Context is {}k tokens; consider pruning verbose old tool outputs in $YOHAKU_HISTORY to stay fast and avoid context limits.",
        last_context_tokens / 1000
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emits_context_hint_when_threshold_exceeded() {
        assert!(context_hint(120_000, 180_000).is_none());
        let hint = context_hint(185_000, 180_000).unwrap();
        assert!(hint.contains("185k tokens") && hint.contains("$YOHAKU_HISTORY"));
    }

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
        let model = ModelClient::new(ProviderConfig { protocol: Protocol::OpenAiCompat, url: format!("http://127.0.0.1:{port}/v1/chat/completions"), api_key: String::new(), model: "mock".into() }).unwrap();
        let out = run_turn(&model, &paths, &AgentOptions::default(), "hello", vec![], &Arc::new(AtomicBool::new(false)), |_| {}).unwrap();
        assert_eq!(out.reply, "RECOVERED");
        assert_eq!(paths.load_history().unwrap().len(), 2);
        assert_eq!(fs::read_dir(&paths.session_dir).unwrap().filter_map(Result::ok).filter(|e| e.file_name().to_string_lossy().starts_with("history.corrupt.")).count(), 1);
        let _ = fs::remove_dir_all(&dir);
    }
}
