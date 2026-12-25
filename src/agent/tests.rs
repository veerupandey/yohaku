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

#[test]
fn completes_over_100_tool_rounds_with_soft_checkpoints_and_turn_meter() {
    let dir = TempDir::new("yh-101");
    let paths = SessionPaths::from_root(&dir, "long-run");
    paths.ensure_dirs().unwrap();
    let first_cmd = if cfg!(windows) { "Write-Output ok" } else { "echo ok" }.to_owned();
    let seen_msgs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let sm = seen_msgs.clone();
    let url = spawn_mock_http(move |step, req| {
        if let Some(last) = req["messages"].as_array().and_then(|a| a.last()).and_then(|m| m["content"].as_str()) {
            sm.lock().unwrap().push(last.to_owned());
        }
        if step < 101 {
            // Execute a real shell command on round 0; fast in-process tool validation on remaining rounds keeps CI snappy across platforms.
            let args = if step == 0 { json!({"command": first_cmd}).to_string() } else { "{}".into() };
            (200, json!({"choices": [{"message": {"role": "assistant", "content": null, "tool_calls": [{"id": format!("c_{step}"), "type": "function", "function": {"name": "bash", "arguments": args}}]}}], "usage": {"prompt_tokens": 10, "completion_tokens": 5}}))
        } else {
            (200, json!({"choices": [{"message": {"role": "assistant", "content": "FINISHED_101"}}], "usage": {"prompt_tokens": 10, "completion_tokens": 5}}))
        }
    });
    let model = ModelClient::new(mock_provider(url, "mock")).unwrap();
    let opts = AgentOptions { max_rounds: DEFAULT_MAX_ROUNDS, checkpoint_rounds: DEFAULT_CHECKPOINT_ROUNDS, ..AgentOptions::default() };
    let mut events_seen = Vec::new();
    let out = run_turn(&model, &paths, &opts, "build reel", &[], &Arc::new(AtomicBool::new(false)), |e| events_seen.push(e.to_owned())).unwrap();
    assert_eq!(out.reply, "FINISHED_101");
    assert_eq!(out.stopped_reason, None);
    assert_eq!(out.meter.model_calls, 102, "checkpoints must not trigger extra inference");
    assert_eq!(out.meter.tool_calls, 101);
    let msgs = seen_msgs.lock().unwrap();
    assert!(msgs[50].contains("round=50/1000 remaining=950 turn_tools=50 turn_elapsed="));
    assert!(msgs[50].contains("[harness] Checkpoint: 50 rounds") && !msgs[50].contains("yohaku notify") && !msgs[50].contains("handoff ask"));
    assert!(msgs[100].contains("round=100/1000 remaining=900 turn_tools=100"));
    assert!(msgs[100].contains("[harness] Checkpoint: 100 rounds"));
    assert!(!msgs[51].contains("[harness] Checkpoint:"));
    assert_eq!(events_seen.iter().filter(|e| e.starts_with("checkpoint (")).count(), 2);
}

#[test]
fn wraps_up_cleanly_at_hard_cap_and_rejects_rogue_wrap_up_calls() {
    // 1. Model sees verified tool output and transient WRAP_UP_NOTE (never persisted to history.json).
    let dir = TempDir::new("yh-wrap");
    let paths = SessionPaths::from_root(&dir, "wrap");
    paths.ensure_dirs().unwrap();
    let cmd = if cfg!(windows) { "Write-Output step-one-ok" } else { "echo step-one-ok" }.to_owned();
    let reqs: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let r2 = reqs.clone();
    let hist_path = paths.history.clone();
    let disk_clean_during_wrap = Arc::new(AtomicBool::new(false));
    let dc = disk_clean_during_wrap.clone();
    let url = spawn_mock_http(move |step, req| {
        r2.lock().unwrap().push(req);
        if step == 0 {
            (200, json!({"choices": [{"message": {"role": "assistant", "content": null, "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "bash", "arguments": json!({"command": cmd}).to_string()}}]}}], "usage": {"prompt_tokens": 20, "completion_tokens": 5}}))
        } else {
            let on_disk = fs::read_to_string(&hist_path).unwrap_or_default();
            dc.store(!on_disk.contains("Tool execution has ended") && !on_disk.contains("Last tool round (1/1)"), Ordering::SeqCst);
            (200, json!({"choices": [{"message": {"role": "assistant", "content": "Step one finished; reply continue for step two."}}], "usage": {"prompt_tokens": 30, "completion_tokens": 12}}))
        }
    });
    let model = ModelClient::new(mock_provider(url, "mock")).unwrap();
    let opts = AgentOptions { max_rounds: 1, checkpoint_rounds: 0, ..AgentOptions::default() };
    let out = run_turn(&model, &paths, &opts, "do work", &[], &Arc::new(AtomicBool::new(false)), |_| {}).unwrap();
    assert_eq!(out.reply, "Step one finished; reply continue for step two.");
    assert_eq!(out.stopped_reason.as_deref(), Some("max_rounds"));
    assert_eq!(out.meter.model_calls, 2);
    assert_eq!(out.meter.tool_calls, 1);
    assert!(disk_clean_during_wrap.load(Ordering::SeqCst), "transient harness notes must never be written to history.json");
    let final_disk = fs::read_to_string(&paths.history).unwrap();
    assert!(!final_disk.contains("Tool execution has ended") && !final_disk.contains("Last tool round (1/1)"));
    let captured = reqs.lock().unwrap();
    assert!(serde_json::to_string(&captured[0]).unwrap().contains("Last tool round (1/1)"));
    let wrap_msgs = captured[1]["messages"].as_array().unwrap();
    let tool_msg = wrap_msgs.iter().find(|m| m["role"] == "tool" && m["tool_call_id"] == "c1").expect("tool output");
    let tool_json: Value = serde_json::from_str(tool_msg["content"].as_str().unwrap().split("\n[meter]").next().unwrap()).unwrap();
    assert_eq!(tool_json["exit_code"], 0);
    assert!(tool_json["output"].as_str().unwrap().contains("step-one-ok"));
    assert_eq!(wrap_msgs.last().unwrap()["role"], "user");
    assert!(wrap_msgs.last().unwrap()["content"].as_str().unwrap().contains("Tool execution has ended for this turn"));

    // 2. Rogue tool call during wrap-up is never executed and never persisted anywhere in history.
    let paths2 = SessionPaths::from_root(&dir, "rogue");
    paths2.ensure_dirs().unwrap();
    let forbidden = paths2.workspace.join("must-not-run");
    let c_first = if cfg!(windows) { "Write-Output ok" } else { "echo ok" }.to_owned();
    let c_rogue = if cfg!(windows) { format!("Set-Content -Path '{}' -Value x", forbidden.display()) } else { format!("touch '{}'", forbidden.display()) };
    let url2 = spawn_mock_http(move |step, _| {
        let c = if step == 0 { c_first.clone() } else { c_rogue.clone() };
        (200, json!({"choices": [{"message": {"role": "assistant", "content": "trying one more", "tool_calls": [{"id": format!("c_{step}"), "type": "function", "function": {"name": "bash", "arguments": json!({"command": c}).to_string()}}]}}], "usage": {"prompt_tokens": 10, "completion_tokens": 5}}))
    });
    let out2 = run_turn(&ModelClient::new(mock_provider(url2, "mock")).unwrap(), &paths2, &opts, "go", &[], &Arc::new(AtomicBool::new(false)), |_| {}).unwrap();
    assert!(!forbidden.exists(), "wrap-up must never execute returned tool calls");
    assert_eq!(out2.reply, WRAP_UP_FALLBACK);
    assert_eq!(out2.stopped_reason.as_deref(), Some("max_rounds"));
    assert_eq!((out2.meter.tool_calls, out2.meter.model_calls), (1, 2));
    assert!(!fs::read_to_string(&paths2.history).unwrap().contains("\"c_1\""), "rogue tool call ID must never appear in history");

    // 3. Truncated, empty, and failed wrap-ups all produce the friendly fallback and drain outbox.
    for (idx, mode) in ["truncated", "empty", "http_err"].into_iter().enumerate() {
        let p = SessionPaths::from_root(&dir, &format!("fb-{idx}"));
        p.ensure_dirs().unwrap();
        fs::write(p.outbox.join("art.txt"), b"ok").unwrap();
        let c = if cfg!(windows) { "Write-Output ok" } else { "echo ok" }.to_owned();
        let url_fb = spawn_mock_http(move |step, _| {
            if step == 0 {
                (200, json!({"choices": [{"message": {"role": "assistant", "content": null, "tool_calls": [{"id": "c0", "type": "function", "function": {"name": "bash", "arguments": json!({"command": c}).to_string()}}]}}], "usage": {"prompt_tokens": 10, "completion_tokens": 5}}))
            } else {
                match mode {
                    "truncated" => (200, json!({"choices": [{"message": {"role": "assistant", "content": "Halfway through"}, "finish_reason": "length"}], "usage": {"prompt_tokens": 10, "completion_tokens": 5}})),
                    "empty" => (200, json!({"choices": [{"message": {"role": "assistant", "content": "   "}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 10, "completion_tokens": 1}})),
                    _ => (400, json!({"error": {"message": "bad request"}})),
                }
            }
        });
        let o = run_turn(&ModelClient::new(mock_provider(url_fb, "mock")).unwrap(), &p, &opts, "run", &[], &Arc::new(AtomicBool::new(false)), |_| {}).unwrap();
        assert_eq!(o.reply, WRAP_UP_FALLBACK, "{mode}");
        assert_eq!(o.stopped_reason.as_deref(), Some("max_rounds"), "{mode}");
        assert_eq!(o.files.len(), 1, "{mode}");
    }
}

#[test]
fn parallel_calls_warnings_rollback_cancel_overflow_and_truncation_exhaustion() {
    let dir = TempDir::new("yh-edge");
    let paths = SessionPaths::from_root(&dir, "par");
    paths.ensure_dirs().unwrap();
    let cmd = if cfg!(windows) { "Write-Output p" } else { "echo p" }.to_owned();
    let reqs: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let r2 = reqs.clone();
    let steer: SteerQueue = Arc::new(Mutex::new(VecDeque::new()));
    let st_cb = steer.clone();
    let url = spawn_mock_http(move |step, req| {
        r2.lock().unwrap().push(req);
        if step < 6 {
            if step == 5 {
                st_cb.lock().unwrap().push_back(SteerMessage { text: "late user follow-up".into(), images: vec![], ack_items: vec![], adopted: None });
            }
            (200, json!({"choices": [{"message": {"role": "assistant", "content": null, "tool_calls": [
                {"id": format!("a_{step}"), "type": "function", "function": {"name": "bash", "arguments": json!({"command": cmd}).to_string()}},
                {"id": format!("b_{step}"), "type": "function", "function": {"name": "bash", "arguments": json!({"command": cmd}).to_string()}}
            ]}}], "usage": {"prompt_tokens": 10, "completion_tokens": 5}}))
        } else {
            (200, json!({"choices": [{"message": {"role": "assistant", "content": "Wrapped up after 6 parallel rounds."}}], "usage": {"prompt_tokens": 10, "completion_tokens": 5}}))
        }
    });
    let opts = AgentOptions { max_rounds: 6, checkpoint_rounds: 0, steer_queue: Some(steer.clone()), ..AgentOptions::default() };
    let out = run_turn(&ModelClient::new(mock_provider(url, "mock")).unwrap(), &paths, &opts, "parallel test", &[], &Arc::new(AtomicBool::new(false)), |_| {}).unwrap();
    assert_eq!(out.reply, "Wrapped up after 6 parallel rounds.");
    assert_eq!(out.stopped_reason.as_deref(), Some("max_rounds"));
    assert_eq!(out.meter.tool_calls, 12);
    assert_eq!(steer.lock().unwrap().len(), 1);
    let captured = reqs.lock().unwrap();
    let r1_msgs = captured[1]["messages"].as_array().unwrap();
    let tool_msgs_r1: Vec<&str> = r1_msgs.iter().filter(|m| m["role"] == "tool").filter_map(|m| m["content"].as_str()).collect();
    assert_eq!(tool_msgs_r1.len(), 2);
    assert!(!tool_msgs_r1[0].contains("5 tool rounds remain"));
    assert!(tool_msgs_r1[1].contains("5 tool rounds remain") && tool_msgs_r1[1].contains("round=1/6 remaining=5 turn_tools=2"));
    let r5_last = captured[5]["messages"].as_array().unwrap().last().unwrap()["content"].as_str().unwrap();
    assert!(r5_last.contains("Last tool round remaining"));

    // Rejected history edit on round 1 rolls back while preserving transient wrap-up note (never persisted on disk).
    let p_rb = SessionPaths::from_root(&dir, "rb");
    p_rb.ensure_dirs().unwrap();
    let edit_cmd = if cfg!(windows) {
        r#"Set-Content -Path $env:YOHAKU_HISTORY -Value '[{"role":"user","content":"corrupted"}]'"#
    } else {
        r#"printf '[{"role":"user","content":"corrupted"}]' > "$YOHAKU_HISTORY""#
    }.to_owned();
    let rb_reqs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let rb2 = rb_reqs.clone();
    let url_rb = spawn_mock_http(move |step, req| {
        rb2.lock().unwrap().push(serde_json::to_string(&req).unwrap());
        match step {
            0 => (200, json!({"choices": [{"message": {"role": "assistant", "content": null, "tool_calls": [{"id": "c_ed", "type": "function", "function": {"name": "bash", "arguments": json!({"command": edit_cmd}).to_string()}}]}}], "usage": {"prompt_tokens": 10, "completion_tokens": 5}})),
            1 => (400, json!({"error": {"message": "invalid transcript"}})),
            _ => (200, json!({"choices": [{"message": {"role": "assistant", "content": "ROLLBACK_WRAPPED"}}], "usage": {"prompt_tokens": 10, "completion_tokens": 5}})),
        }
    });
    let out_rb = run_turn(&ModelClient::new(mock_provider(url_rb, "mock")).unwrap(), &p_rb, &AgentOptions { max_rounds: 1, checkpoint_rounds: 0, ..AgentOptions::default() }, "edit", &[], &Arc::new(AtomicBool::new(false)), |_| {}).unwrap();
    assert_eq!(out_rb.reply, "ROLLBACK_WRAPPED");
    assert_eq!(rb_reqs.lock().unwrap()[2].matches("Tool execution has ended for this turn").count(), 1);
    assert!(!fs::read_to_string(&p_rb.history).unwrap().contains("Tool execution has ended"));

    // Context overflow during wrap-up preserves exactly one transient WRAP_UP_NOTE on retry.
    let p_ov = SessionPaths::from_root(&dir, "ov");
    p_ov.ensure_dirs().unwrap();
    p_ov.save_history(&[
        json!({"role": "user", "content": "A".repeat(45_000)}),
        json!({"role": "assistant", "content": "B".repeat(45_000)}),
    ]).unwrap();
    let ov_reqs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let ov2 = ov_reqs.clone();
    let ok_cmd = if cfg!(windows) { "Write-Output ok" } else { "echo ok" }.to_owned();
    let ok_cmd2 = ok_cmd.clone();
    let url_ov = spawn_mock_http(move |step, req| {
        ov2.lock().unwrap().push(serde_json::to_string(&req).unwrap());
        match step {
            0 => (200, json!({"choices": [{"message": {"role": "assistant", "content": null, "tool_calls": [{"id": "c_ov", "type": "function", "function": {"name": "bash", "arguments": json!({"command": ok_cmd2}).to_string()}}]}}], "usage": {"prompt_tokens": 10, "completion_tokens": 5}})),
            1 => (400, json!({"error": {"message": "context_length_exceeded"}})),
            _ => (200, json!({"choices": [{"message": {"role": "assistant", "content": "OVERFLOW_WRAPPED"}}], "usage": {"prompt_tokens": 10, "completion_tokens": 5}})),
        }
    });
    let out_ov = run_turn(&ModelClient::new(mock_provider(url_ov, "mock")).unwrap(), &p_ov, &AgentOptions { max_rounds: 1, checkpoint_rounds: 0, ..AgentOptions::default() }, "go", &[], &Arc::new(AtomicBool::new(false)), |_| {}).unwrap();
    assert_eq!(out_ov.reply, "OVERFLOW_WRAPPED");
    assert_eq!(ov_reqs.lock().unwrap()[2].matches("Tool execution has ended for this turn").count(), 1);
    assert!(!fs::read_to_string(&p_ov.history).unwrap().contains("Tool execution has ended"));

    // Cancellation during recovery aborts immediately (no extra retry) AND leaves no WRAP_UP_NOTE on subsequent "continue".
    let p_can = SessionPaths::from_root(&dir, "can");
    p_can.ensure_dirs().unwrap();
    let cancel = Arc::new(AtomicBool::new(false));
    let c2 = cancel.clone();
    let can_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let cc = can_calls.clone();
    let cont_body = Arc::new(Mutex::new(String::new()));
    let cb = cont_body.clone();
    let url_can = spawn_mock_http(move |step, req| {
        cc.fetch_add(1, Ordering::SeqCst);
        match step {
            0 => (200, json!({"choices": [{"message": {"role": "assistant", "content": null, "tool_calls": [{"id": "c_0", "type": "function", "function": {"name": "bash", "arguments": json!({"command": ok_cmd}).to_string()}}]}}], "usage": {"prompt_tokens": 10, "completion_tokens": 5}})),
            1 => { c2.store(true, Ordering::SeqCst); (400, json!({"error": {"message": "invalid_image"}})) }
            _ => { *cb.lock().unwrap() = serde_json::to_string(&req).unwrap(); (200, json!({"choices": [{"message": {"role": "assistant", "content": "CONTINUED_OK"}}], "usage": {"prompt_tokens": 10, "completion_tokens": 5}})) }
        }
    });
    let m_can = ModelClient::new(mock_provider(url_can, "mock")).unwrap();
    let out_can = run_turn(&m_can, &p_can, &AgentOptions { max_rounds: 1, checkpoint_rounds: 0, ..AgentOptions::default() }, "go", &[], &cancel, |_| {}).unwrap();
    assert!(out_can.cancelled && out_can.stopped_reason.as_deref() == Some("cancelled"));
    assert_eq!(can_calls.load(Ordering::SeqCst), 2, "cancelled wrap-up must not perform extra recovery retries");
    let out_cont = run_turn(&m_can, &p_can, &AgentOptions::default(), "continue", &[], &Arc::new(AtomicBool::new(false)), |_| {}).unwrap();
    assert_eq!(out_cont.reply, "CONTINUED_OK");
    assert!(!cont_body.lock().unwrap().contains("Tool execution has ended"), "next turn must not inherit stale WRAP_UP_NOTE");

    // Exhausted truncation retries (4 consecutive finish_reason="length") must fail rather than returning "Done." / success.
    for (idx, txt) in ["", "partial answer"].into_iter().enumerate() {
        let p_tr = SessionPaths::from_root(&dir, &format!("trunc-{idx}"));
        p_tr.ensure_dirs().unwrap();
        let t = txt.to_owned();
        let url_tr = spawn_mock_http(move |_, _| {
            (200, json!({"choices": [{"message": {"role": "assistant", "content": t}, "finish_reason": "length"}], "usage": {"prompt_tokens": 10, "completion_tokens": 5}}))
        });
        let err = run_turn(&ModelClient::new(mock_provider(url_tr, "mock")).unwrap(), &p_tr, &AgentOptions { max_rounds: 6, checkpoint_rounds: 0, ..AgentOptions::default() }, "write essay", &[], &Arc::new(AtomicBool::new(false)), |_| {}).unwrap_err();
        assert!(format!("{err:#}").contains("truncated"), "{err:#}");
        let ts: Value = session::read_json(&p_tr.turn_state_path()).unwrap();
        assert_eq!(ts["state"], "failed");
    }
}

#[test]
fn strips_images_on_generic_400_invalid_request_error() {
    let dir = TempDir::new("yh-gen400-img");
    let paths = SessionPaths::from_root(&dir, "img-400");
    paths.ensure_dirs().unwrap();
    let img_url = "data:image/png;base64,iVBORw0KGgo=";
    paths.save_history(&[json!({"role": "user", "content": "look", "images": [img_url]})]).unwrap();
    let url = spawn_mock_http(|_, req| {
        if serde_json::to_string(&req).unwrap().contains("image_url") {
            (400, json!({"error": {"message": "The provider rejected this request (type: invalid_request_error, param: messages).", "type": "invalid_request_error"}}))
        } else {
            (200, json!({"choices": [{"message": {"role": "assistant", "content": "RECOVERED_NO_IMAGES"}}], "usage": {"prompt_tokens": 20, "completion_tokens": 5}}))
        }
    });
    let out = run_turn(&ModelClient::new(mock_provider(url, "mock")).unwrap(), &paths, &AgentOptions::default(), "are you having issues?", &[], &Arc::new(AtomicBool::new(false)), |_| {}).unwrap();
    assert_eq!(out.reply, "RECOVERED_NO_IMAGES");
    assert!(paths.load_history().unwrap().iter().all(|m| m.get("images").is_none()));
}
