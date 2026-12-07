use crate::{
    bash, chrome_cdp,
    model::{ModelClient, ToolCall},
    prompt, secrets,
    session::{Meter, SessionPaths},
};
use anyhow::{bail, Result};
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

const MAX_TOOL_ROUNDS: usize = 100;

#[derive(Debug, Clone)]
pub struct AgentOptions {
    pub chrome_cdp: Option<String>,
    pub chrome_data_dir: Option<PathBuf>,
    pub max_rounds: usize,
}

impl Default for AgentOptions {
    fn default() -> Self {
        Self {
            chrome_cdp: None,
            chrome_data_dir: None,
            max_rounds: MAX_TOOL_ROUNDS,
        }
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

/// Run one conversational turn in a persistent Freehand session.
/// Background processes (such as Chromium/Playwright) and session files remain
/// alive after this function returns so multi-turn flows resume seamlessly.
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

    let mut history = repair_orphaned_tool_calls(paths.load_history()?);
    let mut user_msg = json!({
        "role": "user",
        "content": user_text,
    });
    if !images.is_empty() {
        user_msg["images"] = json!(images);
    }
    history.push(user_msg);
    paths.save_history(&history)?;

    let mut meter = paths.load_meter();
    meter.turns += 1;
    paths.save_meter(&meter)?;

    // Snapshot system prompt once per turn so KV prompt cache stays intact across
    // all tool rounds even if the agent updates memory.md or $YOHAKU_SKILLS mid-turn.
    let global_mem = paths.read_global_memory();
    let session_mem = paths.read_session_memory();
    let skills = paths.list_skill_names();
    let secret_names = secrets::list_names(&paths.root);
    let initial_chrome = chrome_cdp::discover(
        Some(&paths.root),
        options.chrome_cdp.as_deref(),
        options.chrome_data_dir.as_deref(),
    );
    let sys = prompt::system_prompt(
        paths,
        initial_chrome.as_ref(),
        &global_mem,
        &session_mem,
        &skills,
        &secret_names,
    );

    for round in 0..options.max_rounds {
        if cancelled.load(Ordering::Relaxed) {
            return Ok(TurnOutput {
                session: paths.session_id.clone(),
                reply: "Stopped.".into(),
                files: Vec::new(),
                meter,
                cancelled: true,
            });
        }

        // Reload self-managed history every round so agent edits take effect immediately.
        if let Ok(reloaded) = paths.load_history() {
            history = reloaded;
        }
        let chrome = chrome_cdp::discover(
            Some(&paths.root),
            options.chrome_cdp.as_deref(),
            options.chrome_data_dir.as_deref(),
        );

        on_event(&format!("thinking (round {})", round + 1));

        let reply = model.complete(&paths.session_id, &sys, &history)?;
        meter.record_model_call(
            reply.usage.input_tokens,
            reply.usage.cached_tokens,
            reply.usage.output_tokens,
            reply.usage.duration_ms,
        );
        paths.save_meter(&meter)?;

        if reply.tool_calls.is_empty() {
            let final_text = if reply.text.trim().is_empty() {
                "Done.".to_owned()
            } else {
                reply.text
            };
            history.push(json!({
                "role": "assistant",
                "content": final_text,
            }));
            paths.save_history(&history)?;

            let delivered = paths
                .drain_outbox()?
                .into_iter()
                .map(|p| p.display().to_string())
                .collect();

            return Ok(TurnOutput {
                session: paths.session_id.clone(),
                reply: final_text,
                files: delivered,
                meter,
                cancelled: false,
            });
        }

        history.push(json!({
            "role": "assistant",
            "content": reply.text,
            "tool_calls": reply.tool_calls,
        }));
        paths.save_history(&history)?;

        // Execute bash tool calls (concurrently if the model emitted multiple in one turn)
        let results: Vec<(String, String)> = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(reply.tool_calls.len());
            for call in &reply.tool_calls {
                let chrome_ref = chrome.clone();
                handles.push(scope.spawn(move || execute_call(paths, chrome_ref.as_ref(), call, cancelled)));
            }
            handles
                .into_iter()
                .zip(&reply.tool_calls)
                .map(|(h, call)| {
                    let body = h
                        .join()
                        .unwrap_or_else(|_| json!({"error": "tool thread panicked"}).to_string());
                    (call.id.clone(), body)
                })
                .collect()
        });

        meter.tool_calls += reply.tool_calls.len() as u64;
        paths.save_meter(&meter)?;

        // Reload history in case bash edited history.json directly; recover safely if malformed.
        let mut history_warning = None;
        match paths.load_history() {
            Ok(reloaded) => history = reloaded,
            Err(err) => {
                history_warning = Some(format!(
                    "[note] history.json was invalid JSON ({err}); restored previous history."
                ));
            }
        }
        let meter_line = meter.summary_line();
        let ctx_hint = context_hint(meter.last_context_tokens, context_warn_tokens());
        for (idx, (call_id, content)) in results.into_iter().enumerate() {
            let mut body = format!("{content}\n[meter] {meter_line}");
            if idx == 0 {
                if let Some(hint) = &ctx_hint {
                    body.push('\n');
                    body.push_str(hint);
                }
                if let Some(warn) = &history_warning {
                    body.push('\n');
                    body.push_str(warn);
                }
            }
            history.push(json!({
                "role": "tool",
                "tool_call_id": call_id,
                "content": body,
            }));
        }
        paths.save_history(&history)?;
    }

    bail!("Reached max tool rounds ({}) in one turn", options.max_rounds)
}

fn execute_call(
    paths: &SessionPaths,
    chrome: Option<&chrome_cdp::ChromeEndpoints>,
    call: &ToolCall,
    cancelled: &Arc<AtomicBool>,
) -> String {
    if call.name != "bash" {
        return json!({"error": format!("unknown tool '{}'; only 'bash' is available", call.name)})
            .to_string();
    }
    let Some(command) = call.arguments["command"].as_str() else {
        return json!({"error": "missing required string argument 'command'"}).to_string();
    };
    let timeout_s = call.arguments["timeout_s"].as_u64().unwrap_or(120);
    match bash::run(paths, chrome, command, timeout_s, cancelled) {
        Ok(res) => serde_json::to_string(&res).unwrap_or_else(|_| res.output),
        Err(err) => json!({"error": format!("{err:#}")}).to_string(),
    }
}

/// If a previous turn was interrupted mid-tool-call (e.g. service restart or crash),
/// `history.json` can contain an assistant `tool_call` with no matching `tool` result,
/// which OpenAI/Anthropic reject with HTTP 400. Insert synthetic interrupted results so
/// sessions self-heal automatically on the next turn.
pub fn repair_orphaned_tool_calls(history: Vec<Value>) -> Vec<Value> {
    let answered: HashSet<String> = history
        .iter()
        .filter(|m| m["role"].as_str() == Some("tool"))
        .filter_map(|m| m["tool_call_id"].as_str().map(str::to_owned))
        .collect();

    let mut repaired = Vec::with_capacity(history.len());
    for msg in history {
        let missing: Vec<String> = if msg["role"].as_str() == Some("assistant") {
            msg["tool_calls"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|c| c["id"].as_str())
                .filter(|id| !answered.contains(*id))
                .map(str::to_owned)
                .collect()
        } else {
            Vec::new()
        };
        repaired.push(msg);
        for id in missing {
            repaired.push(json!({
                "role": "tool",
                "tool_call_id": id,
                "content": "{\"error\":\"interrupted before tool completed (daemon restarted)\"}",
            }));
        }
    }
    repaired
}

fn context_warn_tokens() -> u64 {
    std::env::var("YOHAKU_CONTEXT_WARN_TOKENS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(180_000)
}

pub fn context_hint(last_context_tokens: u64, threshold: u64) -> Option<String> {
    if threshold == 0 || last_context_tokens < threshold {
        return None;
    }
    Some(format!(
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
        assert!(hint.contains("185k tokens"));
        assert!(hint.contains("$YOHAKU_HISTORY"));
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
        assert_eq!(fixed[2]["role"], "tool");
        assert_eq!(fixed[2]["tool_call_id"], "call_1");
    }
}
