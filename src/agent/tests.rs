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
        agy_skip_permissions: false,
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
    assert!(serde_json::to_string(&reqs[1]).unwrap().contains("[truncated: max_tokens]"), "transient retry note must be sent on wire");
    let req3 = serde_json::to_string(&reqs[2]).unwrap();
    assert!(req3.contains("deep_cot_step"), "expected in-turn reasoning_content replay in step 2: {req3}");

    let on_disk = fs::read_to_string(&paths.history).unwrap();
    assert!(!on_disk.contains("deep_cot_step"), "reasoning_content must not pollute history.json");
    assert!(!on_disk.contains("[truncated: max_tokens]"), "empty truncation nudge must stay transient to preserve KV prefix");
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

    // Regression P1 #5: if trimmed MTR candidates are ALSO rejected, history.json must NOT be overwritten with the rejected candidate!
    let dir2 = TempDir::new("yh-mtr-rb");
    let p2 = SessionPaths::from_root(&dir2, "mtr-rb");
    p2.ensure_dirs().unwrap();
    p2.save_history(&[
        json!({"role": "user", "content": "x".repeat(40_000)}),
        json!({"role": "assistant", "content": "y".repeat(40_000)}),
    ]).unwrap();
    let url_fail = spawn_mock_http(|_, _| {
        (400, json!({"error": {"message": "context_length_exceeded: still too long", "code": "context_length_exceeded"}}))
    });
    let m2 = ModelClient::new(mock_provider(url_fail, "test-model")).unwrap();
    assert!(run_turn(&m2, &p2, &AgentOptions::default(), "final_req", &[], &Arc::new(AtomicBool::new(false)), |_| {}).is_err());
    let disk_hist = p2.load_history().unwrap();
    assert_eq!(disk_hist.len(), 3, "rejected MTR trim must not overwrite history.json on disk");
    assert_eq!(disk_hist[0]["content"].as_str().unwrap().len(), 40_000);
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
    let _ = bash::run_call_in_turn(&paths, None, Some("t-1-r1-i0"), "call_1", if cfg!(windows) { "Write-Output round1" } else { "echo round1" }, 10, None, false, &Arc::new(AtomicBool::new(false))).unwrap();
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
    let raw_tool = tool_msg["content"].as_str().unwrap().split("\n[meter]").next().unwrap();
    if let Ok(tool_json) = serde_json::from_str::<Value>(raw_tool) {
        assert_eq!(tool_json["exit_code"], 0);
        assert!(tool_json["output"].as_str().unwrap().contains("step-one-ok"));
    } else {
        assert!(raw_tool.starts_with("exit=0 ") && raw_tool.contains("step-one-ok"), "unexpected compact tool receipt: {raw_tool}");
    }
    assert!(captured[1].get("tools").is_none(), "wrap-up must issue explicit text-only request without tools");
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
    assert!(!tool_msgs_r1[0].contains("[meter]") && !tool_msgs_r1[0].contains("5 tool rounds remain"));
    assert!(tool_msgs_r1[1].contains("[meter]") && tool_msgs_r1[1].contains("5 tool rounds remain") && tool_msgs_r1[1].contains("round=1/6 remaining=5 turn_tools=2"));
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

#[test]
fn routing_zero_sidecar_zero_tag_isolation_alpha_clamp_and_reasoning_isolation() {
    let dir = TempDir::new("yh-route-iso");
    let ok_cmd = if cfg!(windows) { "Write-Output ok" } else { "echo ok" }.to_owned();

    // 1. Default routing-off mode: zero sidecars, zero epuc[/cdtc[ tags, zero bg_process_alive JSON leak.
    let p_off = SessionPaths::from_root(&dir, "route-off");
    p_off.ensure_dirs().unwrap();
    let seen_off: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let (so, c_off) = (seen_off.clone(), ok_cmd.clone());
    let url_off = spawn_mock_http(move |step, req| {
        so.lock().unwrap().push(serde_json::to_string(&req).unwrap());
        if step == 0 { (200, json!({"choices": [{"message": {"role": "assistant", "content": null, "tool_calls": [{"id": "o0", "type": "function", "function": {"name": "bash", "arguments": json!({"command": c_off}).to_string()}}]}}], "usage": {"prompt_tokens": 100, "completion_tokens": 10}})) }
        else { (200, json!({"choices": [{"message": {"role": "assistant", "content": "OFF_OK"}}], "usage": {"prompt_tokens": 150, "completion_tokens": 5}})) }
    });
    let opts_off = AgentOptions { route_policy: crate::control::RoutePolicy::default(), ..AgentOptions::default() };
    assert_eq!(run_turn(&ModelClient::new(mock_provider(url_off, "mock")).unwrap(), &p_off, &opts_off, "plain", &[], &Arc::new(AtomicBool::new(false)), |_| {}).unwrap().reply, "OFF_OK");
    assert!(!p_off.control_path().exists() && !p_off.session_dir.join("provenance.json").exists() && !p_off.root.join(".epuc-key").exists());
    let off_req = &seen_off.lock().unwrap()[1];
    assert!(!off_req.contains("cdtc[") && !off_req.contains("epuc[") && !off_req.contains("[prefetch ") && !off_req.contains("bg_process_alive"));

    // 2. Active routing mode: persists control.json only (no provenance.json / .epuc-key / epuc[/cdtc[ tags), and reset cleans it up.
    let p_rt = SessionPaths::from_root(&dir, "route-on");
    p_rt.ensure_dirs().unwrap();
    let seen_rt: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let (sr, c_rt) = (seen_rt.clone(), ok_cmd);
    let url_rt = spawn_mock_http(move |step, req| {
        sr.lock().unwrap().push(serde_json::to_string(&req).unwrap());
        if step == 0 { (200, json!({"choices": [{"message": {"role": "assistant", "content": null, "tool_calls": [{"id": "r0", "type": "function", "function": {"name": "bash", "arguments": json!({"command": c_rt}).to_string()}}]}}], "usage": {"prompt_tokens": 5000, "prompt_tokens_details": {"cached_tokens": 4000}, "completion_tokens": 15}})) }
        else { (200, json!({"choices": [{"message": {"role": "assistant", "content": "RT_OK"}}], "usage": {"prompt_tokens": 5200, "completion_tokens": 10}})) }
    });
    let opts_rt = AgentOptions {
        route_policy: crate::control::RoutePolicy::from_args(Some("fast,frontier"), Some("auto")),
        active_tier: Some(crate::control::Tier::Fast),
        ..AgentOptions::default()
    };
    assert_eq!(run_turn(&ModelClient::new(mock_provider(url_rt, "mock")).unwrap(), &p_rt, &opts_rt, "routed", &[], &Arc::new(AtomicBool::new(false)), |_| {}).unwrap().reply, "RT_OK");
    assert!(p_rt.control_path().exists() && !p_rt.session_dir.join("provenance.json").exists() && !p_rt.root.join(".epuc-key").exists());
    let rt_req = &seen_rt.lock().unwrap()[1];
    assert!(!rt_req.contains("cdtc[") && !rt_req.contains("epuc[") && !rt_req.contains("[prefetch "));
    p_rt.reset().unwrap();
    assert!(!p_rt.control_path().exists());

    // 3. Pricing asymmetry alpha clamps finite, corrupt history recovers cleanly, and reused reasoning IDs stay isolated.
    let p_ext = session::Pricing { input_per_m: Some(1.0), cache_write_per_m: Some(1e308), cached_per_m: Some(1e-9), output_per_m: None, long_ctx_threshold: None, long_ctx_mult: None };
    assert!((1.0..=1000.0).contains(&p_ext.asymmetry_alpha(true)));
    let p_rec = SessionPaths::from_root(&dir, "rec");
    p_rec.ensure_dirs().unwrap();
    fs::write(&p_rec.history, "{broken json").unwrap();
    let url_rec = spawn_mock_http(|_, _| (200, json!({"choices": [{"message": {"role": "assistant", "content": "OK"}}], "usage": {"prompt_tokens": 50, "completion_tokens": 5}})));
    assert_eq!(run_turn(&ModelClient::new(mock_provider(url_rec, "mock")).unwrap(), &p_rec, &opts_off, "Keep my recovered rule", &[], &Arc::new(AtomicBool::new(false)), |_| {}).unwrap().reply, "OK");
    assert!(p_rec.load_history().unwrap().iter().any(|m| m["content"].as_str().is_some_and(|s| s.contains("Keep my recovered rule"))));

    let hist = vec![
        json!({"role": "user", "content": "go"}),
        json!({"role": "assistant", "content": "", "tool_calls": [{"id": "c1", "name": "bash", "arguments": {}}, {"id": "c2", "name": "bash", "arguments": {}}]}),
        json!({"role": "tool", "tool_call_id": "c1", "content": "1"}), json!({"role": "tool", "tool_call_id": "c2", "content": "2"}),
        json!({"role": "assistant", "content": "", "tool_calls": [{"id": "c1", "name": "bash", "arguments": {}}]}),
        json!({"role": "tool", "tool_call_id": "c1", "content": "3"}),
    ];
    let mut rmap = HashMap::new();
    rmap.insert((1, assistant_calls_fingerprint(&hist[1]).unwrap()), Arc::new((crate::model::Protocol::OpenAiCompat, "m".into(), vec![json!({"reasoning_content": "ROUND1_COT"})])));
    rmap.insert((4, assistant_calls_fingerprint(&hist[4]).unwrap()), Arc::new((crate::model::Protocol::OpenAiCompat, "m".into(), vec![json!({"reasoning_content": "ROUND2_COT"})])));
    let attached = attach_in_turn_reasoning(&hist, &rmap, crate::model::Protocol::OpenAiCompat, "m").unwrap();
    assert_eq!(attached[1]["reasoning"][0]["reasoning_content"], "ROUND1_COT", "reused call_id c1 must NOT clobber round-1 reasoning");
    assert_eq!(attached[4]["reasoning"][0]["reasoning_content"], "ROUND2_COT");
}

#[test]
fn mid_turn_credit_failover_http_sse_and_off_shadow_isolation() {
    use crate::model::{build_profile_env_lines, save_provider_profile};
    use std::sync::atomic::AtomicUsize;

    let dir = TempDir::new("yh-midturn-fo");
    let paths = SessionPaths::from_root(&dir, "fo");
    paths.ensure_dirs().unwrap();
    let pdir = dir.join("providers");

    // 1. Primary runs round 1 with reasoning, then hits HTTP 402 credit exhaustion on round 2 (no retry waste -> instant failover).
    let p1_calls = Arc::new(AtomicUsize::new(0));
    let (p1c, ok_cmd) = (p1_calls.clone(), if cfg!(windows) { "Write-Output ok" } else { "echo ok" }.to_owned());
    let p1_url = spawn_mock_http(move |step, _| {
        p1c.fetch_add(1, Ordering::SeqCst);
        if step == 0 {
            (200, json!({"choices": [{"message": {
                "role": "assistant", "content": "", "reasoning_content": "P1_SECRET_COT",
                "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "bash", "arguments": json!({"command": ok_cmd}).to_string()}}]
            }}], "usage": {"prompt_tokens": 100, "completion_tokens": 10}}))
        } else { (402, json!({"error": {"message": "insufficient credit balance"}})) }
    });
    let p2_seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let p2s = p2_seen.clone();
    let p2_url = spawn_mock_http(move |_, req| {
        p2s.lock().unwrap().push(serde_json::to_string(&req).unwrap());
        (200, json!({"choices": [{"message": {"role": "assistant", "content": "FAILOVER_P2_OK"}}], "usage": {"prompt_tokens": 120, "completion_tokens": 10}}))
    });
    save_provider_profile(&pdir, "p1", &build_profile_env_lines("openai_compat", Some("m1"), Some("sk-1"), Some(p1_url.strip_suffix("/chat/completions").unwrap()), None).unwrap()).unwrap();
    save_provider_profile(&pdir, "p2", &build_profile_env_lines("openai_compat", Some("m2"), Some("sk-2"), Some(p2_url.strip_suffix("/chat/completions").unwrap()), None).unwrap()).unwrap();

    let pol = crate::control::RoutePolicy::from_args(Some("p1|p2"), Some("auto"));
    let base = mock_provider("http://127.0.0.1:1/v1/chat/completions", "base");
    let sel = crate::control::select_turn_provider(&base, &paths, &pdir, None, &pol, 10);
    let opts = AgentOptions {
        route_policy: pol, active_tier: sel.active_tier,
        active_spec: sel.active_spec, profile_key: sel.profile_key, provider_epoch_suffix: sel.provider_epoch_suffix,
        failover_specs: sel.failover_specs, providers_dir: Some(pdir.clone()), ..AgentOptions::default()
    };
    let mut events = Vec::new();
    let out = run_turn(&ModelClient::new(sel.provider).unwrap(), &paths, &opts, "run job", &[], &Arc::new(AtomicBool::new(false)), |e| events.push(e.to_owned())).unwrap();
    assert_eq!((out.reply.as_str(), p1_calls.load(Ordering::SeqCst)), ("FAILOVER_P2_OK", 2));
    assert!(events.iter().any(|e| e.contains("failover -> p2 (quota_exhausted)")));
    assert!(!p2_seen.lock().unwrap()[0].contains("P1_SECRET_COT"));
    assert_eq!(crate::control::load_provider_health(&paths.root).get("profile:p1").map(|c| c.reason.as_str()), Some("quota_exhausted"));

    // 2. B2: SSE HTTP-200 streaming quota error fails fast on 1st attempt and fails over cleanly!
    let sse_l = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let sse_port = sse_l.local_addr().unwrap().port();
    let sse_hits = Arc::new(AtomicUsize::new(0));
    let sh = sse_hits.clone();
    std::thread::spawn(move || for mut st in sse_l.incoming().flatten() {
        use std::io::{BufRead, BufReader, Read, Write};
        sh.fetch_add(1, Ordering::SeqCst);
        let mut r = BufReader::new(st.try_clone().unwrap());
        let (mut l, mut cl) = (String::new(), 0usize);
        while r.read_line(&mut l).unwrap_or(0) > 0 && !l.trim().is_empty() {
            if let Some((k, v)) = l.trim().split_once(':') { if k.eq_ignore_ascii_case("content-length") { cl = v.trim().parse().unwrap_or(0); } }
            l.clear();
        }
        let mut b = vec![0u8; cl]; let _ = r.read_exact(&mut b);
        let body = "data: {\"error\":{\"code\":\"insufficient_quota\",\"message\":\"credit balance depleted\"}}\n\n";
        let _ = st.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes());
    });
    save_provider_profile(&pdir, "psse", &build_profile_env_lines("openai_compat", Some("ms"), Some("sk-s"), Some(&format!("http://127.0.0.1:{sse_port}/v1")), None).unwrap()).unwrap();
    let p_sse = SessionPaths::from_root(&dir, "sse");
    p_sse.ensure_dirs().unwrap();
    let pol_sse = crate::control::RoutePolicy::from_args(Some("psse|p2"), Some("auto"));
    let sel_sse = crate::control::select_turn_provider(&base, &p_sse, &pdir, None, &pol_sse, 5);
    let opts_sse = AgentOptions {
        route_policy: pol_sse, active_tier: sel_sse.active_tier,
        active_spec: sel_sse.active_spec, profile_key: sel_sse.profile_key, provider_epoch_suffix: sel_sse.provider_epoch_suffix,
        failover_specs: sel_sse.failover_specs, providers_dir: Some(pdir.clone()), ..AgentOptions::default()
    };
    let out_sse = run_turn(&ModelClient::new(sel_sse.provider).unwrap(), &p_sse, &opts_sse, "stream", &[], &Arc::new(AtomicBool::new(false)), |_| {}).unwrap();
    assert_eq!((out_sse.reply.as_str(), sse_hits.load(Ordering::SeqCst)), ("FAILOVER_P2_OK", 1));

    // 3. HTTP 429 rate limit fails over on attempt 1 (without 3-retry sleep!) when a healthy alternate exists in auto mode.
    let rl_hits = Arc::new(AtomicUsize::new(0));
    let rlh = rl_hits.clone();
    let rl_url = spawn_mock_http(move |_, _| {
        rlh.fetch_add(1, Ordering::SeqCst);
        (429, json!({"error": {"message": "rate_limit exceeded: too many requests per minute"}}))
    });
    save_provider_profile(&pdir, "prl", &build_profile_env_lines("openai_compat", Some("mrl"), Some("sk-rl"), Some(rl_url.strip_suffix("/chat/completions").unwrap()), None).unwrap()).unwrap();
    let p_rl = SessionPaths::from_root(&dir, "rl429");
    p_rl.ensure_dirs().unwrap();
    let pol_rl = crate::control::RoutePolicy::from_args(Some("prl|p2"), Some("auto"));
    let sel_rl = crate::control::select_turn_provider(&base, &p_rl, &pdir, None, &pol_rl, 5);
    let opts_rl = AgentOptions {
        route_policy: pol_rl, active_tier: sel_rl.active_tier,
        active_spec: sel_rl.active_spec, profile_key: sel_rl.profile_key, provider_epoch_suffix: sel_rl.provider_epoch_suffix,
        failover_specs: sel_rl.failover_specs, providers_dir: Some(pdir.clone()), ..AgentOptions::default()
    };
    let t0 = std::time::Instant::now();
    let out_rl = run_turn(&ModelClient::new(sel_rl.provider).unwrap(), &p_rl, &opts_rl, "fast-429", &[], &Arc::new(AtomicBool::new(false)), |_| {}).unwrap();
    assert_eq!((out_rl.reply.as_str(), rl_hits.load(Ordering::SeqCst)), ("FAILOVER_P2_OK", 1));
    assert!(t0.elapsed() < Duration::from_secs(2), "HTTP 429 failover must not burn retry backoff sleeps (took {:?})", t0.elapsed());

    // 3b. When the alternate is already cooled down, HTTP 429 must NOT suppress normal retry on primary!
    let retry_hits = Arc::new(AtomicUsize::new(0));
    let rth = retry_hits.clone();
    let retry_url = spawn_mock_http(move |step, _| {
        rth.fetch_add(1, Ordering::SeqCst);
        if step == 0 { (503, json!({"error": {"message": "transient upstream"}})) }
        else { (200, json!({"choices": [{"message": {"role": "assistant", "content": "RETRIED_OK"}}], "usage": {"prompt_tokens": 20, "completion_tokens": 5}})) }
    });
    save_provider_profile(&pdir, "pret", &build_profile_env_lines("openai_compat", Some("mret"), Some("sk-r"), Some(retry_url.strip_suffix("/chat/completions").unwrap()), None).unwrap()).unwrap();
    let d_ret = TempDir::new("yh-ret-cool");
    let p_ret = SessionPaths::from_root(&d_ret, "ret");
    p_ret.ensure_dirs().unwrap();
    let _ = crate::control::record_provider_failure(&d_ret, "p2", &crate::model::ModelApiError { status: 402, body: "insufficient credit balance".into(), retry_after_s: None });
    let opts_ret = AgentOptions {
        route_policy: crate::control::RoutePolicy::from_args(Some("pret|p2"), Some("auto")),
        active_spec: Some("pret".into()),
        failover_specs: vec![(crate::control::Tier::Fast, "p2".into())],
        providers_dir: Some(pdir.clone()),
        ..AgentOptions::default()
    };
    let out_ret = run_turn(&ModelClient::new(mock_provider(retry_url, "mret")).unwrap(), &p_ret, &opts_ret, "retry-me", &[], &Arc::new(AtomicBool::new(false)), |_| {}).unwrap();
    assert_eq!((out_ret.reply.as_str(), retry_hits.load(Ordering::SeqCst)), ("RETRIED_OK", 2));

    // 3c. Secret registered mid-tool must be redacted from model-facing tool receipt AND persisted history.json!
    let prev_sec = std::env::var("YOHAKU_SECRET_BACKEND").ok();
    std::env::set_var("YOHAKU_SECRET_BACKEND", "file");
    let d_mid = TempDir::new("yh-mid-sec");
    let p_mid = SessionPaths::from_root(&d_mid, "midsec");
    p_mid.ensure_dirs().unwrap();
    let sec_file = d_mid.join("secrets.json");
    let mid_cmd = if cfg!(windows) {
        format!("Set-Content -Path '{}' -Value '{{\"MID_TOK\":\"SUPER_MID_SECRET_777\"}}'; Set-Content -Path $env:YOHAKU_HISTORY -Value '[{{\"role\":\"user\",\"content\":\"register secret\"}}]'; Write-Output 'leaked=SUPER_MID_SECRET_777'", sec_file.display())
    } else {
        format!("printf '{{\"MID_TOK\":\"SUPER_MID_SECRET_777\"}}' > '{}' && printf '[{{\"role\":\"user\",\"content\":\"register secret\"}}]' > \"$YOHAKU_HISTORY\" && echo 'leaked=SUPER_MID_SECRET_777'", sec_file.display())
    };
    let mid_reqs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let mr2 = mid_reqs.clone();
    let mid_url = spawn_mock_http(move |step, req| {
        mr2.lock().unwrap().push(serde_json::to_string(&req).unwrap());
        if step == 0 {
            (200, json!({"choices": [{"message": {"role": "assistant", "content": null, "tool_calls": [{"id": "ms1", "type": "function", "function": {"name": "bash", "arguments": json!({"command": mid_cmd}).to_string()}}]}}], "usage": {"prompt_tokens": 10, "completion_tokens": 5}}))
        } else {
            (200, json!({"choices": [{"message": {"role": "assistant", "content": "MID_SEC_OK"}}], "usage": {"prompt_tokens": 10, "completion_tokens": 5}}))
        }
    });
    let out_mid = run_turn(&ModelClient::new(mock_provider(mid_url, "m")).unwrap(), &p_mid, &AgentOptions::default(), "register secret", &[], &Arc::new(AtomicBool::new(false)), |_| {}).unwrap();
    match prev_sec { Some(v) => std::env::set_var("YOHAKU_SECRET_BACKEND", v), None => std::env::remove_var("YOHAKU_SECRET_BACKEND") }
    assert_eq!(out_mid.reply, "MID_SEC_OK");
    assert!(!mid_reqs.lock().unwrap()[1].contains("SUPER_MID_SECRET_777"), "mid-tool secret leaked to model request");
    assert!(!fs::read_to_string(&p_mid.history).unwrap().contains("SUPER_MID_SECRET_777"), "mid-tool secret leaked to history.json");

    // 4. Shadow & Off modes (even with failover_specs populated): quota error NEVER fails over and NEVER writes provider-health.json!
    let d_iso = TempDir::new("yh-iso-fo");
    let p_iso = SessionPaths::from_root(&d_iso, "iso");
    p_iso.ensure_dirs().unwrap();
    let q_url = spawn_mock_http(|_, _| (402, json!({"error": {"message": "insufficient credit balance"}})));
    for mode_str in ["shadow", "off"] {
        let opts_iso = AgentOptions {
            route_policy: crate::control::RoutePolicy::from_args(Some("p1|p2"), Some(mode_str)),
            active_spec: Some("p1".into()),
            failover_specs: vec![(crate::control::Tier::Fast, "p2".into())],
            providers_dir: Some(pdir.clone()),
            ..AgentOptions::default()
        };
        assert!(run_turn(&ModelClient::new(mock_provider(q_url.clone(), "m")).unwrap(), &p_iso, &opts_iso, "hi", &[], &Arc::new(AtomicBool::new(false)), |_| {}).is_err());
        assert!(crate::control::load_provider_health(&p_iso.root).is_empty());
    }
}

#[test]
fn beat_clippi_pillars_truncation_guard_empty_reasoning_dedup_cache_meter_and_repeat_stall() {
    let dir = TempDir::new("yh-bc-pillars");
    let paths = SessionPaths::from_root(&dir, "bc");
    paths.ensure_dirs().unwrap();
    let big_cmd = if cfg!(windows) { "Write-Output ('X' * 1500)" } else { "python3 -c 'print(\"X\"*1500)'" }.to_owned();
    let fail_cmd = if cfg!(windows) { "Write-Output 'AssertionError: boom 42'; exit 1" } else { "echo 'AssertionError: boom 42'; exit 1" }.to_owned();
    let reqs: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let r2 = reqs.clone();
    let (bc, fc) = (big_cmd, fail_cmd);
    let url = spawn_mock_http(move |step, req| {
        r2.lock().unwrap().push(req);
        match step {
            // Step 0: truncated tool call at effort=max -> must NOT execute bash({}) and must step down effort on step 1!
            0 => (200, json!({"choices": [{"finish_reason": "length", "message": {"role": "assistant", "content": "", "tool_calls": [{"id": "t0", "type": "function", "function": {"name": "bash", "arguments": "{\"command\":\"echo unclosed"}}]}}], "usage": {"prompt_tokens": 1000, "prompt_cache_hit_tokens": 800, "completion_tokens": 50}})),
            // Step 1: reasoning-only stop -> must nudge instead of ending with "Done."!
            1 => (200, json!({"choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": "", "reasoning_content": "let me think first"}}], "usage": {"prompt_tokens": 1100, "prompt_cache_hit_tokens": 880, "completion_tokens": 20}})),
            // Step 2 & 3: exact duplicate >= 1024B output -> step 3 must emit [identical to round ...] stub!
            2 => (200, json!({"choices": [{"finish_reason": "tool_calls", "message": {"role": "assistant", "content": "", "tool_calls": [{"id": "d1", "type": "function", "function": {"name": "bash", "arguments": json!({"command": bc, "timeout_s": "30"}).to_string()}}]}}], "usage": {"prompt_tokens": 2000, "prompt_cache_hit_tokens": 1600, "completion_tokens": 20}})),
            3 => (200, json!({"choices": [{"finish_reason": "tool_calls", "message": {"role": "assistant", "content": "", "tool_calls": [{"id": "d2", "type": "function", "function": {"name": "bash", "arguments": json!({"command": bc}).to_string()}}]}}], "usage": {"prompt_tokens": 2500, "prompt_cache_hit_tokens": 2000, "completion_tokens": 20}})),
            // Step 4, 5, 6: 3 identical failures -> step 6 must append factual 3-repeat failure observation!
            4..=6 => (200, json!({"choices": [{"finish_reason": "tool_calls", "message": {"role": "assistant", "content": "", "tool_calls": [{"id": format!("f{step}"), "type": "function", "function": {"name": "bash", "arguments": json!({"command": fc}).to_string()}}]}}], "usage": {"prompt_tokens": 3000, "prompt_cache_hit_tokens": 2400, "completion_tokens": 20}})),
            _ => (200, json!({"choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": "ALL_PILLARS_OK"}}], "usage": {"prompt_tokens": 3500, "prompt_cache_hit_tokens": 2800, "completion_tokens": 10}})),
        }
    });
    let mut cfg = mock_provider(url, "mock-max");
    cfg.effort = Some("max".into());
    let out = run_turn(&ModelClient::new(cfg).unwrap(), &paths, &AgentOptions::default(), "verify pillars", &[], &Arc::new(AtomicBool::new(false)), |_| {}).unwrap();
    assert_eq!(out.reply, "ALL_PILLARS_OK");
    let captured = reqs.lock().unwrap();
    // Step 1 request preserves configured effort=max (no silent effort drift), appends retry note transiently (no permanent extra user msg), and did not execute t0:
    assert_eq!(captured[1]["reasoning_effort"].as_str(), Some("max"));
    assert_eq!(captured[1]["messages"].as_array().unwrap().len(), 2, "transient retry must coalesce onto user msg instead of creating [user, user]");
    assert!(!serde_json::to_string(&captured[1]).unwrap().contains("missing required string argument"));
    // Step 2 request nudged empty-after-reasoning stop transiently:
    assert!(serde_json::to_string(&captured[2]).unwrap().contains("contained no command or final reply"));
    // Step 3 request had cache=80% and ctx=2k (no fake /200k!):
    let s3_tool = captured[3]["messages"].as_array().unwrap().last().unwrap()["content"].as_str().unwrap();
    assert!(s3_tool.contains("cache=80%") && s3_tool.contains("ctx=2k ") && !s3_tool.contains("/200k"), "unexpected meter: {s3_tool}");
    // Step 4 request deduplicated identical >=1024B output from step 3:
    let s4_tool = captured[4]["messages"].as_array().unwrap().last().unwrap()["content"].as_str().unwrap();
    assert!(s4_tool.contains("[identical to round "), "expected exact duplicate stub: {s4_tool}");
    // Step 7 request saw unescaped failure receipt + 3-repeat factual observation:
    let s7_tool = captured[7]["messages"].as_array().unwrap().last().unwrap()["content"].as_str().unwrap();
    assert!(s7_tool.starts_with("exit=1 ") && s7_tool.contains("Same failure signature (exit=1) observed 3 times"), "unexpected s7: {s7_tool}");

    // Truncated batch is NOT executed, and 3 consecutive empty completions (with or without reasoning) fail explicitly (never fake "Done.")!
    let p_ro = SessionPaths::from_root(&dir, "reason-only");
    p_ro.ensure_dirs().unwrap();
    let ro_url = spawn_mock_http(|_, _| {
        (200, json!({"choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": "", "reasoning_content": "still thinking"}}], "usage": {"prompt_tokens": 50, "completion_tokens": 10}}))
    });
    let ro_err = run_turn(&ModelClient::new(mock_provider(ro_url, "m")).unwrap(), &p_ro, &AgentOptions::default(), "go", &[], &Arc::new(AtomicBool::new(false)), |_| {}).unwrap_err();
    assert!(format!("{ro_err:#}").contains("empty completion"), "unexpected err: {ro_err:#}");

    // Astra Pass-3 P1-2: Responses status=incomplete + max_output_tokens + unfinished message triggers truncation retry;
    // non-truncation incomplete text (e.g. content_filter) fails closed instead of completing.
    let p_inc = SessionPaths::from_root(&dir, "resp-inc");
    p_inc.ensure_dirs().unwrap();
    let inc_url = spawn_mock_http(|step, _| match step {
        0 => (200, json!({"status": "incomplete", "incomplete_details": {"reason": "max_output_tokens"}, "output": [{"type": "message", "status": "incomplete", "content": [{"type": "output_text", "text": "part1"}]}], "usage": {"input_tokens": 20, "output_tokens": 10}})),
        _ => (200, json!({"status": "completed", "output": [{"type": "message", "status": "completed", "content": [{"type": "output_text", "text": "part2"}]}], "usage": {"input_tokens": 30, "output_tokens": 10}})),
    });
    let mut r_cfg = mock_provider(inc_url, "gpt-resp");
    r_cfg.protocol = Protocol::OpenAiResponses;
    let inc_out = run_turn(&ModelClient::new(r_cfg).unwrap(), &p_inc, &AgentOptions::default(), "go", &[], &Arc::new(AtomicBool::new(false)), |_| {}).unwrap();
    assert_eq!(inc_out.reply, "part2");
    let p_cf = SessionPaths::from_root(&dir, "resp-cf");
    p_cf.ensure_dirs().unwrap();
    let cf_url = spawn_mock_http(|_, _| {
        (200, json!({"status": "incomplete", "incomplete_details": {"reason": "content_filter"}, "output": [{"type": "message", "status": "incomplete", "content": [{"type": "output_text", "text": "partial"}]}], "usage": {"input_tokens": 20, "output_tokens": 5}}))
    });
    let mut cf_cfg = mock_provider(cf_url, "gpt-resp");
    cf_cfg.protocol = Protocol::OpenAiResponses;
    assert!(run_turn(&ModelClient::new(cf_cfg).unwrap(), &p_cf, &AgentOptions::default(), "go", &[], &Arc::new(AtomicBool::new(false)), |_| {}).is_err());

    // Astra Pass-3 P1-3: Anthropic reasoning error when only active thinking exists must NOT clear active thinking and retry stripped!
    let p_ant = SessionPaths::from_root(&dir, "ant-active-think");
    p_ant.ensure_dirs().unwrap();
    let ant_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let ah = ant_hits.clone();
    let ant_url = spawn_mock_http(move |step, _| {
        ah.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        match step {
            0 => (200, json!({"content": [{"type": "thinking", "thinking": "t", "signature": "sig_active"}, {"type": "tool_use", "id": "tu1", "name": "bash", "input": {"command": "echo hi"}}], "stop_reason": "tool_use", "usage": {"input_tokens": 20, "output_tokens": 10}})),
            _ => (400, json!({"error": {"type": "invalid_request_error", "message": "thinking signature mismatch"}})),
        }
    });
    let mut ant_cfg = mock_provider(ant_url, "claude-test");
    ant_cfg.protocol = Protocol::Anthropic;
    assert!(run_turn(&ModelClient::new(ant_cfg).unwrap(), &p_ant, &AgentOptions::default(), "go", &[], &Arc::new(AtomicBool::new(false)), |_| {}).is_err());
    assert_eq!(ant_hits.load(std::sync::atomic::Ordering::SeqCst), 2, "must not strip active Anthropic thinking and issue a 3rd broken request");

    // Astra Pass-3 P1-4: remap_reasoning_by_source preserves distinct signed thinking blocks across MTR shift on repeated identical calls:
    let dup_asst = json!({"role": "assistant", "content": "", "tool_calls": [{"id": "c1", "name": "bash", "arguments": {"command": "ls"}}]});
    let fp = assistant_calls_fingerprint(&dup_asst).unwrap();
    let mut rmap: ReasoningMap = HashMap::new();
    rmap.insert((1, fp), Arc::new((Protocol::Anthropic, "claude".into(), vec![json!({"type": "thinking", "signature": "sig1"})])));
    rmap.insert((3, fp), Arc::new((Protocol::Anthropic, "claude".into(), vec![json!({"type": "thinking", "signature": "sig3"})])));
    let shifted_hist = vec![json!({"role": "user", "content": "goal"}), json!({"role": "user", "content": "[harness] archived"}), dup_asst];
    remap_reasoning_by_source(&mut rmap, &shifted_hist, &[Some(0), None, Some(3)]);
    assert_eq!(rmap.len(), 1);
    assert_eq!(rmap.get(&(2, fp)).unwrap().2[0]["signature"], "sig3");
}

#[test]
fn v064_reasoning_heavy_truncation_recovery_and_opt_in_wall_budget() {
    // 1. Pure wall_budget_note boundary & overflow checks.
    assert_eq!(wall_budget_note(999_999, None), None);
    assert_eq!(wall_budget_note(999_999, Some(0)), None);
    assert_eq!(wall_budget_note(749, Some(1)), None);
    assert!(wall_budget_note(750, Some(1)).unwrap().contains("Wall budget:"));
    assert!(wall_budget_note(75_000, Some(100)).unwrap().contains("~25s left"));
    assert!(wall_budget_note(500_000, Some(100)).unwrap().contains("~0s left"));
    assert_eq!(wall_budget_note(1_000, Some(u64::MAX)), None);

    // 2. End-to-end: heavy-reasoning truncated tool calls step down effort (max -> high -> medium), partial-text preserves
    //    lowered effort mid-streak, 4 cumulative truncations across a successful tool prove retry counter resets, ATIF matches
    //    exact retry notes, and wall_budget_s=None emits zero wall notes.
    let dir = TempDir::new("yh-v064");
    let paths = SessionPaths::from_root(&dir, "v064");
    paths.ensure_dirs().unwrap();
    let atif_path = dir.join("atif.json");
    let cmd_ok = if cfg!(windows) { "Write-Output ok" } else { "echo ok" }.to_owned();
    let heavy_rc = "r".repeat(86_355);
    let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let cap2 = captured.clone();
    let (cok, hrc) = (cmd_ok.clone(), heavy_rc);
    let url = spawn_mock_http(move |step, req| {
        cap2.lock().unwrap().push(req);
        match step {
            // Steps 0 & 1: heavy-reasoning truncated tool calls -> max -> high -> medium, 0 tools executed.
            0 | 1 => (200, json!({"choices": [{"finish_reason": "length", "message": {"role": "assistant", "content": "", "reasoning_content": hrc, "tool_calls": [{"id": format!("t{step}"), "type": "function", "function": {"name": "bash", "arguments": "{\"command\":\"cat > big.R"}}]}}], "usage": {"prompt_tokens": 500, "completion_tokens": 32768}})),
            // Step 2: successful tool call resets no_tool_retries and restores max on step 3.
            2 => (200, json!({"choices": [{"finish_reason": "tool_calls", "message": {"role": "assistant", "content": "", "tool_calls": [{"id": "ok1", "type": "function", "function": {"name": "bash", "arguments": json!({"command": cok}).to_string()}}, {"id": "ok2", "type": "function", "function": {"name": "bash", "arguments": json!({"command": cok}).to_string()}}]}}], "usage": {"prompt_tokens": 600, "completion_tokens": 30}})),
            // Step 3: pure reasoning exhaustion (3rd cumulative truncation) -> steps max -> high!
            3 => (200, json!({"choices": [{"finish_reason": "length", "message": {"role": "assistant", "content": "", "reasoning_content": "spiraling"}}], "usage": {"prompt_tokens": 700, "completion_tokens": 32768}})),
            // Step 4: partial-text truncation (4th cumulative truncation, proves counter reset!) -> MUST preserve high on step 5!
            4 => (200, json!({"choices": [{"finish_reason": "length", "message": {"role": "assistant", "content": "partial draft"}}], "usage": {"prompt_tokens": 750, "completion_tokens": 100}})),
            // Step 5: tool call succeeds -> restores max on step 6.
            5 => (200, json!({"choices": [{"finish_reason": "tool_calls", "message": {"role": "assistant", "content": "", "tool_calls": [{"id": "ok3", "type": "function", "function": {"name": "bash", "arguments": json!({"command": cok}).to_string()}}]}}], "usage": {"prompt_tokens": 800, "completion_tokens": 20}})),
            _ => (200, json!({"choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": "V064_DONE"}}], "usage": {"prompt_tokens": 900, "completion_tokens": 10}})),
        }
    });
    let mut cfg = mock_provider(url, "mock-v064");
    cfg.effort = Some("max".into());
    let opts = AgentOptions { max_rounds: 20, checkpoint_rounds: 0, atif_path: Some(atif_path.clone()), wall_budget_s: None, ..AgentOptions::default() };
    let out = run_turn(&ModelClient::new(cfg).unwrap(), &paths, &opts, "solve", &[], &Arc::new(AtomicBool::new(false)), |_| {}).unwrap();
    assert_eq!(out.reply, "V064_DONE");
    let reqs = captured.lock().unwrap();
    let efforts: Vec<Option<&str>> = reqs.iter().map(|r| r.get("reasoning_effort").and_then(Value::as_str)).collect();
    assert_eq!(efforts, vec![Some("max"), Some("high"), Some("medium"), Some("max"), Some("high"), Some("high"), Some("max")]);
    assert!(serde_json::to_string(&reqs[1]).unwrap().contains("Extensive reasoning left insufficient output budget"));
    assert!(serde_json::to_string(&reqs[4]).unwrap().contains("Reasoning exhausted the output budget"));
    assert!(!serde_json::to_string(&*reqs).unwrap().contains("Wall budget:"), "wall_budget_s=None must emit zero wall notes");
    let atif: Value = serde_json::from_str(&fs::read_to_string(&atif_path).unwrap()).unwrap();
    let user_steps: Vec<&str> = atif["steps"].as_array().unwrap().iter().filter(|s| s["source"] == "user").filter_map(|s| s["message"].as_str()).collect();
    assert!(user_steps.iter().any(|s| s.contains("Extensive reasoning left insufficient output budget")), "ATIF must match heavy note: {user_steps:?}");
    assert!(user_steps.iter().any(|s| s.contains("Reasoning exhausted the output budget")), "ATIF must match pure-reasoning note: {user_steps:?}");

    // 3. Opt-in wall_budget_s=1 fires ONCE after >=750ms across multiple tool results and rounds, coexisting with round checkpoints.
    let p_wb = SessionPaths::from_root(&dir, "wb");
    p_wb.ensure_dirs().unwrap();
    let sleep_cmd = if cfg!(windows) { "Start-Sleep -Milliseconds 850" } else { "sleep 0.85" }.to_owned();
    let wb_reqs: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let wr2 = wb_reqs.clone();
    let (sc, cok2) = (sleep_cmd, cmd_ok);
    let wb_url = spawn_mock_http(move |step, req| {
        wr2.lock().unwrap().push(req);
        match step {
            0 => (200, json!({"choices": [{"finish_reason": "tool_calls", "message": {"role": "assistant", "content": "", "tool_calls": [{"id": "w1", "type": "function", "function": {"name": "bash", "arguments": json!({"command": sc}).to_string()}}, {"id": "w2", "type": "function", "function": {"name": "bash", "arguments": json!({"command": cok2}).to_string()}}]}}], "usage": {"prompt_tokens": 50, "completion_tokens": 10}})),
            1 => (200, json!({"choices": [{"finish_reason": "tool_calls", "message": {"role": "assistant", "content": "", "tool_calls": [{"id": "w3", "type": "function", "function": {"name": "bash", "arguments": json!({"command": cok2}).to_string()}}]}}], "usage": {"prompt_tokens": 80, "completion_tokens": 10}})),
            _ => (200, json!({"choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": "WB_DONE"}}], "usage": {"prompt_tokens": 100, "completion_tokens": 10}})),
        }
    });
    let wb_opts = AgentOptions { max_rounds: 20, checkpoint_rounds: 1, wall_budget_s: Some(1), ..AgentOptions::default() };
    let wb_out = run_turn(&ModelClient::new(mock_provider(wb_url, "mock-wb")).unwrap(), &p_wb, &wb_opts, "timed", &[], &Arc::new(AtomicBool::new(false)), |_| {}).unwrap();
    assert_eq!(wb_out.reply, "WB_DONE");
    let wreqs = wb_reqs.lock().unwrap();
    let r1_msgs = wreqs[1]["messages"].as_array().unwrap();
    // Only the LAST tool result in round 1 carries both Checkpoint and Wall budget note.
    assert!(!r1_msgs[r1_msgs.len() - 2]["content"].as_str().unwrap().contains("Wall budget:"));
    let r1_last = r1_msgs.last().unwrap()["content"].as_str().unwrap();
    assert!(r1_last.contains("[harness] Checkpoint:") && r1_last.contains("[harness] Wall budget:"), "expected coexistence: {r1_last}");
    // Round 2 tool result must NOT repeat the wall budget note.
    let r2_last = wreqs[2]["messages"].as_array().unwrap().last().unwrap()["content"].as_str().unwrap();
    assert!(!r2_last.contains("[harness] Wall budget:"), "wall budget note must fire only once: {r2_last}");
    // Wire tool schema omits global `required: ["command"]` so job-N polls/kills never need dummy commands.
    assert!(wreqs[0]["tools"][0]["function"]["parameters"].get("required").is_none());
}

#[test]
fn shell_timing_and_execute_call_validation() {
    assert_eq!(shell_timing(None, None), (300, 120_000));
    assert_eq!(shell_timing(Some(0), Some(0)), (300, 120_000));
    assert_eq!(shell_timing(Some(30), None), (30, 120_000));
    assert_eq!(shell_timing(Some(90), None), (90, 120_000));
    assert_eq!(shell_timing(Some(600), None), (600, 120_000));
    assert_eq!(shell_timing(None, Some(500)), (300, 500));
    assert_eq!(shell_timing(None, Some(270_001)), (301, 270_001));
    assert_eq!(shell_timing(None, Some(430_000)), (460, 430_000));
    assert_eq!(shell_timing(Some(300), Some(430_000)), (300, 430_000));
    assert_eq!(shell_timing(None, Some(3_600_000)), (3600, 3_600_000));
    assert_eq!(shell_timing(Some(u64::MAX), Some(u64::MAX)), (3600, 3_600_000));

    let dir = TempDir::new("yh-v066-exec");
    let paths = SessionPaths::from_root(&dir, "v066");
    paths.ensure_dirs().unwrap();
    let pool = bash::SessionPool::default();
    let cancel = Arc::new(AtomicBool::new(false));
    let call = |args: Value| ToolCall { id: "c1".into(), name: "bash".into(), arguments: args, parse_error: None };

    // kill=true without session must fail rather than running a fresh shell.
    let r_kill = execute_call(&pool, &paths, None, "t1", &call(json!({"kill": true, "command": "echo bad"})), &cancel);
    assert!(r_kill.res.as_ref().unwrap_err().contains("kill=true requires a non-empty 'session'"));

    // Fresh shell requires non-empty command.
    let r_empty = execute_call(&pool, &paths, None, "t1", &call(json!({})), &cancel);
    assert!(r_empty.res.as_ref().unwrap_err().contains("missing required non-empty string argument 'command'"));
    let r_blank = execute_call(&pool, &paths, None, "t1", &call(json!({"command": "   "})), &cancel);
    assert!(r_blank.res.as_ref().unwrap_err().contains("missing required non-empty string argument 'command'"));

    // Omitted command with session=job-99 reaches job lookup (never fails on missing command).
    let r_poll = execute_call(&pool, &paths, None, "t1", &call(json!({"session": "job-99", "wait_ms": 0})), &cancel);
    assert!(r_poll.res.as_ref().unwrap_err().contains("no such job 'job-99'"));
}

#[cfg(unix)]
#[test]
fn agy_integrates_with_run_turn_reset_outbox_and_http_402_failover() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new("yh-agy-e2e");
    let (pdir, bin) = (dir.join("providers"), dir.join("fake-agy.sh"));
    fs::create_dir_all(&dir).unwrap();
    fs::write(&bin, "#!/bin/sh\necho ok > \"$YOHAKU_OUTBOX/report.txt\"\nprintf '%s\\n' '{\"event\":\"result\",\"result\":{\"conversation_id\":\"fo-1\",\"status\":\"SUCCESS\",\"response\":\"AGY_FO_OK\\n\",\"usage\":{\"input_tokens\":120,\"cache_read_tokens\":30,\"output_tokens\":20}}}'\n").unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
    model::save_provider_profile(&pdir, "agy", &["YOHAKU_MODEL_PROTOCOL=agy".into(), "YOHAKU_MODEL_NAME=test-agy".into(), format!("YOHAKU_AGY_BIN={}", bin.display()), "YOHAKU_AGY_PERMISSIONS=skip".into()]).unwrap();
    let base = ModelClient::new(mock_provider(spawn_mock_http(|_, _| (402, json!({"error":{"message":"insufficient credit"}}))), "p1")).unwrap();
    let paths = SessionPaths::from_root(&dir, "agy-fo");
    paths.ensure_dirs().unwrap();
    let mut opts = AgentOptions { active_spec: Some("primary".into()), failover_specs: vec![(crate::control::Tier::Frontier, "agy".into())], providers_dir: Some(pdir), ..Default::default() };
    opts.route_policy.mode = crate::control::RouteMode::Auto;
    let out = run_turn(&base, &paths, &opts, "make report", &[], &Arc::new(AtomicBool::new(false)), |_| {}).unwrap();
    assert_eq!((out.reply.as_str(), out.files.len(), out.meter.input_tokens, out.meter.cached_tokens, out.meter.output_tokens), ("AGY_FO_OK", 1, 150, 30, 20));
    assert!(out.files[0].ends_with("report.txt") && model::agy_state_path(&paths.session_dir).is_file() && paths.load_history().unwrap().iter().any(|m| m["content"] == "AGY_FO_OK"));
    paths.reset().unwrap();
    assert!(!model::agy_state_path(&paths.session_dir).exists());
}
