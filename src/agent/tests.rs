use super::*;
use crate::{
    model::{Protocol, ProviderConfig},
    test_util::{mock_provider, spawn_mock_http, TempDir},
};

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
    let dir = TempDir::new("yh-corrupt");
    let paths = SessionPaths::from_root(&dir, "broken");
    paths.ensure_dirs().unwrap();
    fs::write(&paths.history, "{not valid json array").unwrap();

    let url = spawn_mock_http(|_, _| (200, json!({"choices":[{"message":{"role":"assistant","content":"RECOVERED"}}],"usage":{"prompt_tokens":10,"completion_tokens":2}})));
    let model = ModelClient::new(mock_provider(url, "mock")).unwrap();
    let out = run_turn(&model, &paths, &AgentOptions::default(), "hello", &[], &Arc::new(AtomicBool::new(false)), |_| {}).unwrap();
    assert_eq!(out.reply, "RECOVERED");
    assert_eq!(paths.load_history().unwrap().len(), 2);
    assert_eq!(fs::read_dir(&paths.session_dir).unwrap().filter_map(Result::ok).filter(|e| e.file_name().to_string_lossy().starts_with("history.corrupt.")).count(), 1);
}

#[test]
fn adopts_mid_turn_history_edit_and_resolves_local_images() {
    let dir = TempDir::new("yh-edit");
    let paths = SessionPaths::from_root(&dir, "edit-img");
    paths.ensure_dirs().unwrap();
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

    let url = spawn_mock_http(move |step, req| {
        cap2.lock().unwrap().push(req);
        if step == 0 {
            (200, json!({"choices": [{"message": {"role": "assistant", "content": null, "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "bash", "arguments": json!({"command": edit_cmd, "timeout_s": 10}).to_string()}}]}}], "usage": {"prompt_tokens": 100, "completion_tokens": 20}}))
        } else {
            (200, json!({"choices": [{"message": {"role": "assistant", "content": "SAW_IMAGE_AND_PRUNED"}}], "usage": {"prompt_tokens": 80, "completion_tokens": 10}}))
        }
    });

    let model = ModelClient::new(mock_provider(url, "mock")).unwrap();
    let out = run_turn(&model, &paths, &AgentOptions::default(), "prune and inspect", &[], &Arc::new(AtomicBool::new(false)), |_| {}).unwrap();
    assert_eq!(out.reply, "SAW_IMAGE_AND_PRUNED");
    assert_eq!(out.meter.context_edits, 1);

    let second_msgs = captured.lock().unwrap()[1]["messages"].as_array().unwrap().clone();
    let serialized = serde_json::to_string(&second_msgs).unwrap();
    assert!(!second_msgs.iter().any(|m| m["role"] == "assistant" && m["content"] == "huge old reply"));
    assert!(serialized.contains("loaded your edited history.json"));
    assert!(serialized.contains("data:image/png;base64,"));
    let tool_idx = second_msgs.iter().position(|m| m["role"] == "tool").unwrap();
    let img_idx = second_msgs.iter().rposition(|m| m["role"] == "user").unwrap();
    assert!(tool_idx < img_idx);
}

#[test]
fn rolls_back_history_when_api_rejects_agent_edit() {
    let dir = TempDir::new("yh-rb");
    let paths = SessionPaths::from_root(&dir, "rollback");
    paths.ensure_dirs().unwrap();

    let bad_edit_cmd = if cfg!(windows) {
        r#"python -c "import json,os; json.dump([{'role':'bogus','content':'bad'}], open(os.environ['YOHAKU_HISTORY'],'w'))""#
    } else {
        r#"python3 -c 'import json,os; json.dump([{"role":"bogus","content":"bad"}], open(os.environ["YOHAKU_HISTORY"],"w"))'"#
    }.to_owned();

    let seen: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let seen2 = seen.clone();
    let url = spawn_mock_http(move |step, req| {
        seen2.lock().unwrap().push(req);
        match step {
            0 => (200, json!({"choices": [{"message": {"role": "assistant", "content": null, "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "bash", "arguments": json!({"command": bad_edit_cmd, "timeout_s": 10}).to_string()}}]}}], "usage": {"prompt_tokens": 50, "completion_tokens": 10}})),
            1 => (400, json!({"error": {"message": "invalid role 'bogus' in messages"}})),
            _ => (200, json!({"choices": [{"message": {"role": "assistant", "content": "RECOVERED_AFTER_ROLLBACK"}}], "usage": {"prompt_tokens": 60, "completion_tokens": 10}})),
        }
    });

    let model = ModelClient::new(mock_provider(url, "mock")).unwrap();
    let out = run_turn(&model, &paths, &AgentOptions::default(), "test rollback", &[], &Arc::new(AtomicBool::new(false)), |_| {}).unwrap();
    assert_eq!(out.reply, "RECOVERED_AFTER_ROLLBACK");
    let retry_req = seen.lock().unwrap()[2].clone();
    let retry_payload = serde_json::to_string(&retry_req).unwrap();
    assert!(retry_payload.contains("API rejected your edited history.json"));
    assert!(!retry_req["messages"].as_array().unwrap().iter().any(|m| m["role"] == "bogus"));
}

#[test]
fn reactive_archive_and_trim_recovers_from_context_length_exceeded() {
    let dir = TempDir::new("yh-ovf");
    let paths = SessionPaths::from_root(&dir, "overflow");
    paths.ensure_dirs().unwrap();
    paths.save_history(&[
        json!({"role": "user", "content": "a".repeat(45_000)}),
        json!({"role": "assistant", "content": "b".repeat(45_000)}),
        json!({"role": "user", "content": "earlier follow up"}),
        json!({"role": "assistant", "content": "earlier reply"}),
    ]).unwrap();

    let url = spawn_mock_http(move |step, _req| match step {
        0 => (400, json!({"error": {"code": "context_length_exceeded", "message": "maximum context length exceeded"}})),
        _ => (200, json!({"choices": [{"message": {"role": "assistant", "content": "TRIMMED_AND_SUCCEEDED"}}], "usage": {"prompt_tokens": 120, "completion_tokens": 10}})),
    });

    let model = ModelClient::new(mock_provider(url, "mock")).unwrap();
    let out = run_turn(&model, &paths, &AgentOptions::default(), "continue", &[], &Arc::new(AtomicBool::new(false)), |_| {}).unwrap();
    assert_eq!(out.reply, "TRIMMED_AND_SUCCEEDED");
    assert_eq!(out.meter.compactions, 1);
    assert_eq!(fs::read_dir(&paths.session_dir).unwrap().filter_map(Result::ok).filter(|e| e.file_name().to_string_lossy().starts_with("history.archive.")).count(), 1);
}

#[test]
fn preserves_in_turn_reasoning_without_polluting_history_json() {
    let dir = TempDir::new("yh-rsn");
    let paths = SessionPaths::from_root(&dir, "reasoning");
    paths.ensure_dirs().unwrap();

    let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let cap2 = captured.clone();
    let cmd = if cfg!(windows) { "Write-Output ok" } else { "echo ok" }.to_owned();

    let url = spawn_mock_http(move |step, req| {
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
        model: "test-model".into(),
        effort: None,
        context_window: None,
        pricing: session::Pricing::default(),
    }).unwrap();
    let out = run_turn(&model, &paths, &AgentOptions::default(), "think and run", &[], &Arc::new(AtomicBool::new(false)), |_| {}).unwrap();
    assert_eq!(out.reply, "REASONING_KEPT");

    let req2 = serde_json::to_string(&captured.lock().unwrap()[1]).unwrap();
    assert!(req2.contains("opaque_blob_xyz"));

    let on_disk = fs::read_to_string(&paths.history).unwrap();
    assert!(!on_disk.contains("opaque_blob_xyz"));
    assert!(!on_disk.contains("\"reasoning\""));
}

#[test]
fn mid_turn_history_edit_scales_meter_estimate_and_reports_msgs() {
    let dir = TempDir::new("yh-scale");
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

    let url = spawn_mock_http(move |step, req| {
        cap2.lock().unwrap().push(req);
        if step == 0 {
            (200, json!({"choices": [{"message": {"role": "assistant", "content": null, "tool_calls": [{"id": "c_prune", "type": "function", "function": {"name": "bash", "arguments": json!({"command": prune_cmd}).to_string()}}]}}], "usage": {"prompt_tokens": 200_000, "completion_tokens": 20}}))
        } else {
            (200, json!({"choices": [{"message": {"role": "assistant", "content": "SCALED_OK"}}], "usage": {"prompt_tokens": 25_000, "completion_tokens": 10}}))
        }
    });

    let model = ModelClient::new(mock_provider(url, "test-model")).unwrap();
    let out = run_turn(&model, &paths, &AgentOptions::default(), "prune old output", &[], &Arc::new(AtomicBool::new(false)), |_| {}).unwrap();
    assert_eq!(out.reply, "SCALED_OK");
    assert_eq!(out.meter.context_edits, 1);

    let tool_msg = captured.lock().unwrap()[1]["messages"].as_array().unwrap().iter()
        .find(|m| m["role"] == "tool").unwrap()["content"].as_str().unwrap().to_owned();
    assert!(tool_msg.contains("[meter]") && tool_msg.contains("msgs="), "missing meter/msgs: {tool_msg}");
    assert!(!tool_msg.contains("ctx=200k/200k"), "expected scaled-down context estimate, got: {tool_msg}");
}

#[test]
fn continues_on_truncated_reply_and_replays_compat_reasoning_content() {
    let dir = TempDir::new("yh-nudge");
    let paths = SessionPaths::from_root(&dir, "nudge");
    paths.ensure_dirs().unwrap();

    let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let cap2 = captured.clone();
    let url = spawn_mock_http(move |step, req| {
        cap2.lock().unwrap().push(req);
        match step {
            0 => (200, json!({"choices": [{"message": {"role": "assistant", "content": ""}, "finish_reason": "length"}], "usage": {"prompt_tokens": 50, "completion_tokens": 100}})),
            1 => (200, json!({"choices": [{"message": {"role": "assistant", "content": "", "reasoning_content": "deep_cot_step", "tool_calls": [{"id": "c_nudge", "type": "function", "function": {"name": "bash", "arguments": "{\"command\":\"echo ok\"}"}}]}, "finish_reason": "tool_calls"}], "usage": {"prompt_tokens": 80, "completion_tokens": 25}})),
            _ => (200, json!({"choices": [{"message": {"role": "assistant", "content": "RECOVERED_AFTER_NUDGE"}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 110, "completion_tokens": 10}})),
        }
    });

    let model = ModelClient::new(mock_provider(url, "test-model")).unwrap();
    let out = run_turn(&model, &paths, &AgentOptions::default(), "solve task", &[], &Arc::new(AtomicBool::new(false)), |_| {}).unwrap();
    assert_eq!(out.reply, "RECOVERED_AFTER_NUDGE");

    let reqs = captured.lock().unwrap();
    assert_eq!(reqs.len(), 3);
    let req3 = serde_json::to_string(&reqs[2]).unwrap();
    assert!(req3.contains("deep_cot_step"), "expected in-turn reasoning_content replay in step 2: {req3}");

    let on_disk = fs::read_to_string(&paths.history).unwrap();
    assert!(!on_disk.contains("deep_cot_step"), "reasoning_content must not pollute history.json");
    assert!(on_disk.contains("[truncated: max_tokens]"));
}

#[test]
fn high_context_generic_400_triggers_archive_and_trim() {
    let dir = TempDir::new("yh-ovf400");
    let paths = SessionPaths::from_root(&dir, "ovf400");
    paths.ensure_dirs().unwrap();
    paths.save_history(&[
        json!({"role": "user", "content": "q1"}),
        json!({"role": "assistant", "content": "a1"}),
        json!({"role": "user", "content": "q2"}),
        json!({"role": "assistant", "content": "a2"}),
    ]).unwrap();
    paths.save_meter(&Meter { last_context_tokens: 200_000, ..Meter::default() }).unwrap();

    let url = spawn_mock_http(|step, _| match step {
        0 => (400, json!({"error": {"message": "The provider rejected this request (code: 400).", "type": "invalid_request_error"}})),
        _ => (200, json!({"choices": [{"message": {"role": "assistant", "content": "TRIMMED_OK"}}], "usage": {"prompt_tokens": 50_000, "completion_tokens": 5}})),
    });
    let model = ModelClient::new(mock_provider(url, "test-model")).unwrap();
    let out = run_turn(&model, &paths, &AgentOptions::default(), "next", &[], &Arc::new(AtomicBool::new(false)), |_| {}).unwrap();
    assert_eq!(out.reply, "TRIMMED_OK");
    assert_eq!(out.meter.compactions, 1);
}

#[test]
fn writes_valid_atif_trajectory_with_redaction() {
    std::env::set_var("YOHAKU_SECRET_BACKEND", "file");
    let dir = TempDir::new("yh-atif");
    let paths = SessionPaths::from_root(&dir, "atif");
    paths.ensure_dirs().unwrap();
    secrets::set(&dir, "my_tok", "super_secret_val_999").unwrap();
    let atif_file = dir.join("trajectory.json");

    let cmd = "echo ATIF_OUT_super_secret_val_999".to_owned();
    let url = spawn_mock_http(move |step, _| match step {
        0 => (200, json!({"choices": [{"message": {"role": "assistant", "content": "Running check", "reasoning_content": "plan step", "tool_calls": [{"id": "c_atif", "type": "function", "function": {"name": "bash", "arguments": json!({"command": cmd}).to_string()}}]}}], "usage": {"prompt_tokens": 100, "prompt_tokens_details": {"cached_tokens": 20}, "completion_tokens": 15}})),
        _ => (200, json!({"choices": [{"message": {"role": "assistant", "content": "ALL_DONE"}}], "usage": {"prompt_tokens": 150, "prompt_tokens_details": {"cached_tokens": 80}, "completion_tokens": 10}})),
    });
    let model = ModelClient::new(mock_provider(url, "mock-model")).unwrap();
    let opts = AgentOptions { atif_path: Some(atif_file.clone()), ..AgentOptions::default() };
    let out = run_turn(&model, &paths, &opts, "run check super_secret_val_999", &[], &Arc::new(AtomicBool::new(false)), |_| {}).unwrap();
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
}

#[test]
fn yohaku_see_snapshots_media_survives_source_deletion_and_redacts_notes() {
    std::env::set_var("YOHAKU_SECRET_BACKEND", "file");
    let dir = TempDir::new("yh-see");
    let paths = SessionPaths::from_root(&dir, "see-img");
    paths.ensure_dirs().unwrap();
    secrets::set(&dir, "frame_tok", "super_secret_frame_tok").unwrap();
    let src_png = paths.workspace.join("temp_shot.png");
    fs::write(&src_png, [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]).unwrap();
    let bad_txt = paths.workspace.join("notes.txt");
    fs::write(&bad_txt, b"not an image").unwrap();
    assert!(record_observation(&paths, &[bad_txt], None, None).is_err());

    let run_dir = bash::run_dir_for(&paths, "c_see");
    let rec = record_observation(&paths, std::slice::from_ref(&src_png), Some("Inspect super_secret_frame_tok"), Some(&run_dir)).unwrap();
    assert_eq!(rec["media"].as_array().unwrap().len(), 1);
    // Delete original file BEFORE the model turn inspects it; immutable media snapshot must survive.
    fs::remove_file(&src_png).unwrap();

    let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let cap2 = captured.clone();
    let cmd = if cfg!(windows) { "Write-Output ok" } else { "echo ok" }.to_owned();
    let url = spawn_mock_http(move |step, req| {
        cap2.lock().unwrap().push(req);
        let msg = match step {
            0 => json!({"role": "assistant", "content": null, "tool_calls": [{"id": "c_see", "type": "function", "function": {"name": "bash", "arguments": json!({"command": cmd}).to_string()}}]}),
            _ => json!({"role": "assistant", "content": "SAW_IMMUTABLE_SNAPSHOT"}),
        };
        (200, json!({"choices": [{"message": msg}], "usage": {"prompt_tokens": 50, "completion_tokens": 10}}))
    });

    let model = ModelClient::new(mock_provider(url, "mock")).unwrap();
    let out = run_turn(&model, &paths, &AgentOptions::default(), "check screenshot", &[], &Arc::new(AtomicBool::new(false)), |_| {}).unwrap();
    assert_eq!(out.reply, "SAW_IMMUTABLE_SNAPSHOT");
    let req2 = serde_json::to_string(&captured.lock().unwrap()[1]).unwrap();
    assert!(req2.contains("data:image/png;base64,") && !req2.contains("super_secret_frame_tok") && req2.contains("[REDACTED]"));
    assert_eq!(fs::read_dir(&run_dir).unwrap().filter_map(Result::ok).filter(|e| e.file_name().to_string_lossy().starts_with("observe")).count(), 0);
}

#[test]
fn recovers_completed_run_receipt_and_pauses_gracefully_on_max_rounds() {
    let dir = TempDir::new("yh-rec");
    let paths = SessionPaths::from_root(&dir, "rec");
    paths.ensure_dirs().unwrap();
    let r = bash::run_call(&paths, None, "call_done", if cfg!(windows) { "Write-Output done-receipt" } else { "echo done-receipt" }, 10, &Arc::new(AtomicBool::new(false))).unwrap();
    assert_eq!(r.exit_code, 0);

    let broken = vec![
        json!({"role": "user", "content": "run two"}),
        json!({"role": "assistant", "content": "", "tool_calls": [
            {"id": "call_done", "name": "bash", "arguments": {"command": "echo done-receipt"}},
            {"id": "call_lost", "name": "bash", "arguments": {"command": "sleep 99"}}
        ]}),
    ];
    let fixed = repair_orphaned_tool_calls_with_runs(&paths, broken);
    assert_eq!(fixed.len(), 4);
    assert!(fixed[2]["content"].as_str().unwrap().contains("recovered_from_run") && fixed[2]["content"].as_str().unwrap().contains("done-receipt"));
    assert!(fixed[3]["content"].as_str().unwrap().contains("uncertain side effects"));

    // Graceful max_rounds pause drains outbox instead of bailing.
    fs::write(paths.outbox.join("partial.txt"), b"partial").unwrap();
    let cmd = if cfg!(windows) { "Write-Output step" } else { "echo step" }.to_owned();
    let url = spawn_mock_http(move |_, _| {
        (200, json!({"choices": [{"message": {"role": "assistant", "content": null, "tool_calls": [{"id": "c_loop", "type": "function", "function": {"name": "bash", "arguments": json!({"command": cmd}).to_string()}}]}}], "usage": {"prompt_tokens": 20, "completion_tokens": 5}}))
    });
    let model = ModelClient::new(mock_provider(url, "mock")).unwrap();
    let opts = AgentOptions { max_rounds: 1, ..AgentOptions::default() };
    let out = run_turn(&model, &paths, &opts, "keep going", &[], &Arc::new(AtomicBool::new(false)), |_| {}).unwrap();
    assert_eq!(out.stopped_reason.as_deref(), Some("max_rounds"));
    assert_eq!(out.files.len(), 1);
    let ts: Value = session::read_json(&paths.turn_state_path()).unwrap();
    assert_eq!(ts["state"], "paused");
}

#[test]
fn cancellation_during_inference_skips_tool_execution_and_long_call_ids_never_collide() {
    let dir = TempDir::new("yh-cancel-id");
    let paths = SessionPaths::from_root(&dir, "ci");
    paths.ensure_dirs().unwrap();
    let marker = paths.workspace.join("must-not-exist");
    let cmd = if cfg!(windows) {
        format!("Set-Content -Path '{}' -Value x", marker.display())
    } else {
        format!("touch '{}'", marker.display())
    };
    let cancel = Arc::new(AtomicBool::new(false));
    let c2 = cancel.clone();
    let url = spawn_mock_http(move |_, _| {
        // Cancel arrives while model inference is in-flight.
        c2.store(true, Ordering::SeqCst);
        (200, json!({"choices": [{"message": {"role": "assistant", "content": null, "tool_calls": [{"id": "c_after_stop", "type": "function", "function": {"name": "bash", "arguments": json!({"command": cmd}).to_string()}}]}}], "usage": {"prompt_tokens": 10, "completion_tokens": 5}}))
    });
    let model = ModelClient::new(mock_provider(url, "mock")).unwrap();
    let out = run_turn(&model, &paths, &AgentOptions::default(), "run", &[], &cancel, |_| {}).unwrap();
    assert!(out.cancelled && !marker.exists(), "cancelled inference must never launch shell command");

    // Identical provider call IDs across turns OR across rounds within the same turn must stay isolated.
    let prefix = "call_".to_owned() + &"a".repeat(65);
    let (id1, id2) = (format!("{prefix}_one"), format!("{prefix}_two"));
    assert_ne!(bash::run_dir_for(&paths, &id1), bash::run_dir_for(&paths, &id2));
    assert_ne!(bash::run_dir_for_turn(&paths, Some("t-1-r1-i0"), "call_1"), bash::run_dir_for_turn(&paths, Some("t-1-r2-i0"), "call_1"));
    let _ = bash::run_call_in_turn(&paths, None, Some("t-1-r1-i0"), "call_1", if cfg!(windows) { "Write-Output round1" } else { "echo round1" }, 10, &Arc::new(AtomicBool::new(false))).unwrap();
    let orphan = vec![json!({"role": "assistant", "content": "", "tool_calls": [{"id": "call_1", "name": "bash", "arguments": {"command": "x"}}]})];
    let repaired_r2 = history::repair_orphaned_tool_calls_for_turn(&paths, Some(("t-1", 2)), orphan);
    assert!(repaired_r2[1]["content"].as_str().unwrap().contains("uncertain side effects"), "round 2 must not attach round 1 receipt");

    // Conversation ID stays stable across reads and rotates on reset(), clearing turn-state.json & cursor too.
    let cid_before = paths.conversation_id();
    assert_eq!(paths.conversation_id(), cid_before);
    fs::write(paths.turn_state_path(), r#"{"state":"running","turn_id":"t-old"}"#).unwrap();
    paths.save_meter(&session::Meter { turns: 50, ..session::Meter::default() }).unwrap();
    fs::write(dir.join("memory-state.json"), r#"{"cursors":{"ci":50},"backoff":{}}"#).unwrap();
    paths.reset().unwrap();
    assert!(!paths.turn_state_path().exists(), "reset() must clear stale turn-state.json");
    assert_ne!(paths.conversation_id(), cid_before, "reset() must rotate conversation_id");
    paths.save_history(&[json!({"role": "user", "content": "fresh"})]).unwrap();
    paths.save_meter(&session::Meter { turns: 2, ..session::Meter::default() }).unwrap();
    assert_eq!(memory::find_eligible_sessions(&dir, &[], 0, 2, session::now_ms()), vec!["ci"]);
}

#[test]
fn recovers_out_of_order_parallel_observation_manifest_and_history_event_ids() {
    let dir = TempDir::new("yh-ooo-obs");
    let paths = SessionPaths::from_root(&dir, "ooo");
    paths.ensure_dirs().unwrap();
    let conv_id = paths.conversation_id();
    let img = paths.workspace.join("frame.png");
    fs::write(&img, b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01").unwrap();

    // Simulate interrupted round where call index 1 ("call_b") finished BEFORE call index 0 ("call_a")
    // and wrote an observation manifest in call index 1's ordinal directory.
    let run_dir_b = bash::run_dir_for_turn(&paths, Some("t-int-r1-i1"), "call_b");
    record_observation(&paths, std::slice::from_ref(&img), Some("from call_b idx 1"), Some(&run_dir_b)).unwrap();
    paths.save_history(&[
        json!({"role": "user", "content": "check both", "event_ids": ["ev-atomic-1"]}),
        json!({"role": "assistant", "content": "", "tool_calls": [
            {"id": "call_a", "name": "bash", "arguments": {"command": "a"}},
            {"id": "call_b", "name": "bash", "arguments": {"command": "b"}}
        ]}),
    ]).unwrap();
    // Note completed=["call_b"] (completion order) vs calls=["call_a", "call_b"] (original ordinals).
    fs::write(paths.turn_state_path(), serde_json::to_vec(&json!({
        "conversation_id": conv_id, "turn_id": "t-int", "state": "running", "round": 1,
        "calls": ["call_a", "call_b"], "completed": ["call_b"], "in_flight": ["call_a"]
    })).unwrap()).unwrap();

    // Atomic event_ids persisted inside history.json must be recognized even without adopted-events.json.
    assert!(events::adopted_ids(&dir, "ooo").iter().any(|id| id == "ev-atomic-1"));

    let seen: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let s2 = seen.clone();
    let url = spawn_mock_http(move |_, req| {
        *s2.lock().unwrap() = serde_json::to_string(&req).unwrap();
        (200, json!({"choices": [{"message": {"role": "assistant", "content": "RECOVERED_OBS"}}], "usage": {"prompt_tokens": 10, "completion_tokens": 5}}))
    });
    let model = ModelClient::new(mock_provider(url, "mock")).unwrap();
    let out = run_turn(&model, &paths, &AgentOptions::default(), "resume", &[], &Arc::new(AtomicBool::new(false)), |_| {}).unwrap();
    assert_eq!(out.reply, "RECOVERED_OBS");
    let body = seen.lock().unwrap().clone();
    assert!(body.contains("from call_b idx 1") && body.contains("data:image/png;base64,"), "missing recovered call_b observation: {body}");
}
