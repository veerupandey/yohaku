use super::*;
use crate::{events, test_util::{mock_provider, spawn_mock_http, TempDir}};

fn spawn_mock_llm(handler: impl Fn(Value) -> Value + Send + Sync + 'static) -> String {
    spawn_mock_http(move |_, req| (200, handler(req)))
}

#[test]
fn loopback_tcp_auth_rejects_bad_token_and_handles_ping() {
    let dir = TempDir::new("yh-daemon");
    fs::create_dir_all(&dir).unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut prov = mock_provider("http://127.0.0.1:1", "test-model");
    prov.effort = Some("high".into());
    let shared = Arc::new(Shared::new(dir.to_path_buf(), prov, AgentOptions::default(), "secret-tok".into()));
    thread::spawn(move || for st in listener.incoming().take(2).flatten() { let _ = handle_connection(st, &shared); });
    assert!(call_addr(port, "wrong-token", &json!({"action": "ping"})).is_err());
    let ping = call_addr(port, "secret-tok", &json!({"action": "ping"})).unwrap();
    assert_eq!((ping["model"].as_str(), ping["protocol"].as_str(), ping["effort"].as_str()), (Some("test-model"), Some("OpenAiCompat"), Some("high")));
}

#[test]
fn runs_distinct_sessions_concurrently_and_applies_fresh_and_model_override() {
    let dir = TempDir::new("yh-par");
    let s1 = SessionPaths::from_root(&dir, "s1");
    s1.ensure_dirs().unwrap();
    s1.save_history(&[json!({"role": "user", "content": "stale"})]).unwrap();
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let url = spawn_mock_llm(move |req| {
        barrier.wait();
        json!({"choices": [{"message": {"role": "assistant", "content": format!("model={} msgs={}", req["model"].as_str().unwrap_or("?"), req["messages"].as_array().map_or(0, Vec::len))}}], "usage": {"prompt_tokens": 10, "completion_tokens": 5}})
    });
    let shared = Arc::new(Shared::new(dir.to_path_buf(), mock_provider(url, "default-model"), AgentOptions::default(), "tok".into()));
    let sh1 = shared.clone();
    let t1 = thread::spawn(move || dispatch(Request::Say(SayRequest { session: "s1".into(), text: "hi 1".into(), model: Some("fast-model".into()), max_rounds: Some(5), fresh: true, ..SayRequest::default() }), &sh1).unwrap());
    let t2 = thread::spawn(move || dispatch(Request::Say(SayRequest { session: "s2".into(), text: "hi 2".into(), ..SayRequest::default() }), &shared).unwrap());
    assert_eq!(t1.join().unwrap()["reply"], "model=fast-model msgs=2");
    assert_eq!(t2.join().unwrap()["reply"], "model=default-model msgs=2");
}

#[test]
fn cancelling_parent_recursively_cancels_child_and_grandchild() {
    let shared = Shared::new(std::env::temp_dir(), mock_provider("http://127.0.0.1:1", "m"), AgentOptions::default(), "tok".into());
    let (pf, cf, gf) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
    let (_g1, _g2, _g3) = (
        shared.register_turn_with_limits("parent", None, pf.clone(), 2, 6).unwrap(),
        shared.register_turn_with_limits("child", Some("parent"), cf.clone(), 2, 6).unwrap(),
        shared.register_turn_with_limits("grandchild", Some("child"), gf.clone(), 2, 6).unwrap(),
    );
    assert_eq!(shared.active_sessions(), vec!["child", "grandchild", "parent"]);
    assert_eq!(shared.cancel("parent").len(), 3);
    assert!(pf.load(Ordering::Relaxed) && cf.load(Ordering::Relaxed) && gf.load(Ordering::Relaxed));
}

#[test]
fn enforces_subagent_depth_and_concurrency_caps() {
    let shared = Shared::new(std::env::temp_dir(), mock_provider("http://127.0.0.1:1", "m"), AgentOptions::default(), "tok".into());
    let f = || Arc::new(AtomicBool::new(false));
    let _root = shared.register_turn_with_limits("root", None, f(), 1, 2).unwrap();
    let _c1 = shared.register_turn_with_limits("w1", Some("root"), f(), 1, 2).unwrap();
    let _c2 = shared.register_turn_with_limits("w2", Some("root"), f(), 1, 2).unwrap();
    assert!(shared.register_turn_with_limits("nested", Some("w1"), f(), 1, 2).is_err());
    assert!(shared.register_turn_with_limits("w3", Some("root"), f(), 1, 2).is_err());
    drop(_c2);
    let _c3 = shared.register_turn_with_limits("w3", Some("root"), f(), 1, 2).unwrap();
}

#[test]
fn tcp_client_disconnect_cancels_running_daemon_turn() {
    let dir = TempDir::new("yh-disc");
    fs::create_dir_all(&dir).unwrap();
    let sleep_cmd = if cfg!(windows) { "Start-Sleep -Seconds 30" } else { "sleep 30" };
    let url = spawn_mock_llm(move |_| json!({"choices": [{"message": {"role": "assistant", "content": null, "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "bash", "arguments": json!({"command": sleep_cmd, "timeout_s": 30}).to_string()}}]}}], "usage": {"prompt_tokens": 10, "completion_tokens": 5}}));
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let shared = Arc::new(Shared::new(dir.to_path_buf(), mock_provider(url, "m"), AgentOptions::default(), "disc-tok".into()));
    let s2 = shared.clone();
    let srv = thread::spawn(move || { if let Ok((st, _)) = listener.accept() { let _ = handle_connection(st, &s2); } });
    let mut client = TcpStream::connect(("127.0.0.1", port)).unwrap();
    writeln!(client, "{}", json!({"token": "disc-tok", "action": "say", "session": "abort-me", "text": "sleep"})).unwrap();
    client.flush().unwrap();
    for _ in 0..50 { if shared.active_sessions().iter().any(|s| s == "abort-me") { break; } thread::sleep(Duration::from_millis(20)); }
    drop(client);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !shared.active_sessions().is_empty() && std::time::Instant::now() < deadline { thread::sleep(Duration::from_millis(50)); }
    assert!(shared.active_sessions().is_empty());
    let _ = srv.join();
}

#[test]
fn daemon_consolidates_session_and_updates_memory() {
    let dir = TempDir::new("yh-cons");
    let s1 = SessionPaths::from_root(&dir, "work");
    s1.ensure_dirs().unwrap();
    s1.save_history(&[
        json!({"role": "user", "content": "Always use snake_case in Python"}),
        json!({"role": "assistant", "content": "Noted."}),
    ]).unwrap();
    s1.save_meter(&session::Meter { turns: 2, ..session::Meter::default() }).unwrap();

    let write_cmd = if cfg!(windows) {
        r#"Add-Content -Path $env:YOHAKU_GLOBAL_MEMORY -Value "- Use snake_case in Python"; Set-Content -Path (Join-Path $env:YOHAKU_MEMORY_DIR "style.md") -Value "snake_case""#
    } else {
        r#"echo "- Use snake_case in Python" >> "$YOHAKU_GLOBAL_MEMORY" && echo "snake_case" > "$YOHAKU_MEMORY_DIR/style.md""#
    }.to_owned();

    let url = spawn_mock_http(move |step, _| {
        if step == 0 {
            (200, json!({"choices": [{"message": {"role": "assistant", "content": null, "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "bash", "arguments": json!({"command": write_cmd, "timeout_s": 10}).to_string()}}]}}], "usage": {"prompt_tokens": 50, "completion_tokens": 10}}))
        } else {
            (200, json!({"choices": [{"message": {"role": "assistant", "content": "Saved Python style preference."}}], "usage": {"prompt_tokens": 60, "completion_tokens": 10}}))
        }
    });

    let shared = Shared::new(dir.to_path_buf(), mock_provider(url, "mock"), AgentOptions::default(), "tok".into());
    let report = dispatch(Request::Consolidate { session: Some("work".into()) }, &shared).unwrap();
    assert_eq!(report["summary"], "Saved Python style preference.");

    assert!(memory::format_memory_overview(&dir, "work").contains("snake_case"));
    assert!(memory::list_memory_files(&dir, 30).0.iter().any(|f| f == "style.md"));
    assert!(!session::list_sessions(&dir).unwrap().iter().any(|s| s == memory::CONSOLIDATOR_SESSION));
}

#[test]
fn mid_turn_steer_is_injected_before_next_model_round() {
    let dir = TempDir::new("yh-steer");
    fs::create_dir_all(&dir).unwrap();

    let in_tool = Arc::new(AtomicBool::new(false));
    let in_tool2 = in_tool.clone();
    let release_tool = Arc::new(AtomicBool::new(false));
    let rel2 = release_tool.clone();
    let sleep_cmd = if cfg!(windows) { "Start-Sleep -Milliseconds 150" } else { "sleep 0.15" }.to_owned();

    let url = spawn_mock_http(move |step, req| {
        if step == 0 {
            in_tool2.store(true, Ordering::SeqCst);
            while !rel2.load(Ordering::SeqCst) { thread::sleep(Duration::from_millis(10)); }
            (200, json!({"choices": [{"message": {"role": "assistant", "content": null, "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "bash", "arguments": json!({"command": sleep_cmd, "timeout_s": 10}).to_string()}}]}}], "usage": {"prompt_tokens": 50, "completion_tokens": 10}}))
        } else {
            let saw_steer = serde_json::to_string(&req).unwrap().contains("focus on pricing");
            (200, json!({"choices": [{"message": {"role": "assistant", "content": if saw_steer { "STEERED_OK" } else { "MISSED_STEER" }}}], "usage": {"prompt_tokens": 70, "completion_tokens": 10}}))
        }
    });

    let shared = Arc::new(Shared::new(dir.to_path_buf(), mock_provider(url, "mock"), AgentOptions::default(), "tok".into()));
    let sh1 = shared.clone();
    let worker = thread::spawn(move || {
        dispatch(Request::Say(SayRequest { session: "live".into(), text: "audit site".into(), ..SayRequest::default() }), &sh1).unwrap()
    });

    for _ in 0..100 { if in_tool.load(Ordering::SeqCst) { break; } thread::sleep(Duration::from_millis(10)); }
    assert!(in_tool.load(Ordering::SeqCst));
    assert!(shared.try_steer("live", "focus on pricing".into(), vec![]));
    release_tool.store(true, Ordering::SeqCst);

    let reply = worker.join().unwrap();
    assert_eq!(reply["reply"], "STEERED_OK");
}

#[test]
fn consolidator_stages_and_atomically_prunes_high_context_session() {
    let dir = TempDir::new("yh-prune");
    let s1 = SessionPaths::from_root(&dir, "big");
    s1.ensure_dirs().unwrap();
    s1.save_history(&[
        json!({"role": "user", "content": "old task"}),
        json!({"role": "assistant", "content": "", "tool_calls": [{"id": "c_old", "name": "bash", "arguments": {"command": "dump"}}]}),
        json!({"role": "tool", "tool_call_id": "c_old", "content": "D".repeat(20_000)}),
        json!({"role": "assistant", "content": "old done"}),
        json!({"role": "user", "content": "recent question"}),
        json!({"role": "assistant", "content": "recent answer"}),
    ]).unwrap();
    s1.save_meter(&session::Meter { turns: 5, last_context_tokens: 220_000, ..session::Meter::default() }).unwrap();

    let saw_staged = Arc::new(AtomicBool::new(false));
    let saw2 = saw_staged.clone();
    let pruned_json = r#"[{"role":"tool","tool_call_id":"orphan","content":"drop me"},{"role":"user","content":"recent question"},{"role":"assistant","content":"recent answer"}]"#;
    let prune_cmd = if cfg!(windows) {
        format!("Set-Content -Path (Join-Path $env:YOHAKU_WORKSPACE 'prune-big.json') -Value '{pruned_json}'")
    } else {
        format!("printf '%s' '{pruned_json}' > \"$YOHAKU_WORKSPACE/prune-big.json\"")
    };

    let url = spawn_mock_http(move |step, req| {
        if step == 0 {
            if serde_json::to_string(&req).unwrap().contains("prune-big.json") { saw2.store(true, Ordering::SeqCst); }
            (200, json!({"choices": [{"message": {"role": "assistant", "content": null, "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "bash", "arguments": json!({"command": prune_cmd, "timeout_s": 10}).to_string()}}]}}], "usage": {"prompt_tokens": 50, "completion_tokens": 10}}))
        } else {
            (200, json!({"choices": [{"message": {"role": "assistant", "content": "Pruned stale output."}}], "usage": {"prompt_tokens": 60, "completion_tokens": 10}}))
        }
    });

    let shared = Shared::new(dir.to_path_buf(), mock_provider(url, "test-model"), AgentOptions::default(), "tok".into());
    let report = dispatch(Request::Consolidate { session: Some("big".into()) }, &shared).unwrap();
    assert_eq!(report["summary"], "Pruned stale output.");
    assert!(saw_staged.load(Ordering::SeqCst));

    let updated = s1.load_history().unwrap();
    assert_eq!(updated.len(), 2, "orphaned tool result should be removed: {updated:?}");
    assert_eq!(updated[0]["content"], "recent question");
    let archives = fs::read_dir(&s1.session_dir).unwrap().filter_map(Result::ok).filter(|e| e.file_name().to_string_lossy().starts_with("history.archive.")).count();
    assert_eq!(archives, 1);
    let meter = s1.load_meter();
    assert_eq!(meter.context_edits, 1);
    assert!(meter.last_context_tokens < 20_000, "expected scaled tokens, got {}", meter.last_context_tokens);
    let worker_staged = SessionPaths::from_root(&dir, memory::CONSOLIDATOR_SESSION).workspace.join("prune-big.json");
    assert!(!worker_staged.exists());
}

#[test]
fn consolidator_aborts_prune_swap_on_concurrent_history_change() {
    let dir = TempDir::new("yh-cas");
    let s1 = SessionPaths::from_root(&dir, "race");
    s1.ensure_dirs().unwrap();
    s1.save_history(&[
        json!({"role": "user", "content": "old"}),
        json!({"role": "assistant", "content": "Z".repeat(5_000)}),
    ]).unwrap();
    s1.save_meter(&session::Meter { turns: 4, last_context_tokens: 220_000, ..session::Meter::default() }).unwrap();

    let live_hist = s1.history.clone();
    let prune_cmd = if cfg!(windows) {
        r#"Set-Content -Path (Join-Path $env:YOHAKU_WORKSPACE 'prune-race.json') -Value '[{"role":"user","content":"pruned"}]'"#
    } else {
        r#"printf '[{"role":"user","content":"pruned"}]' > "$YOHAKU_WORKSPACE/prune-race.json""#
    }.to_owned();

    let url = spawn_mock_http(move |step, _| {
        if step == 0 {
            let _ = fs::write(&live_hist, r#"[{"role":"user","content":"concurrent live message"}]"#);
            (200, json!({"choices": [{"message": {"role": "assistant", "content": null, "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "bash", "arguments": json!({"command": prune_cmd, "timeout_s": 10}).to_string()}}]}}], "usage": {"prompt_tokens": 50, "completion_tokens": 10}}))
        } else {
            (200, json!({"choices": [{"message": {"role": "assistant", "content": "Done."}}], "usage": {"prompt_tokens": 60, "completion_tokens": 10}}))
        }
    });

    let shared = Shared::new(dir.to_path_buf(), mock_provider(url, "test-model"), AgentOptions::default(), "tok".into());
    dispatch(Request::Consolidate { session: Some("race".into()) }, &shared).unwrap();

    let after = s1.load_history().unwrap();
    assert_eq!(after.len(), 1);
    assert_eq!(after[0]["content"], "concurrent live message");
    assert_eq!(s1.load_meter().context_edits, 0);
    let archives = fs::read_dir(&s1.session_dir).unwrap().filter_map(Result::ok).filter(|e| e.file_name().to_string_lossy().starts_with("history.archive.")).count();
    assert_eq!(archives, 0);
}

#[test]
fn handoff_done_hook_resumes_idle_session_and_steers_active_session() {
    let dir = TempDir::new("yh-hresume");
    let url = spawn_mock_http(|_, _| {
        (200, json!({"choices": [{"message": {"role": "assistant", "content": "Resumed after handoff."}}], "usage": {"prompt_tokens": 20, "completion_tokens": 5}}))
    });
    let shared = Arc::new(Shared::new(dir.to_path_buf(), mock_provider(url, "test-model"), AgentOptions::default(), "tok".into()));
    assert!(shared.handoff_done_hook(None, "browser", None).is_none());

    let hook = shared.handoff_done_hook(Some("telegram"), "browser", None).unwrap();
    hook("done");
    let hist = SessionPaths::from_root(&dir, "telegram").load_history().unwrap();
    assert!(hist.iter().any(|m| m["role"] == "user" && m["content"].as_str().is_some_and(|c| c.contains("[Handoff completed]"))));
    assert!(hist.iter().any(|m| m["role"] == "assistant" && m["content"] == "Resumed after handoff."));

    let q = shared.attach_steer_queue("active");
    let secret_hook = shared.handoff_done_hook(Some("active"), "secret", Some("company_pw")).unwrap();
    secret_hook("saved");
    let msgs = q.lock().unwrap();
    assert_eq!(msgs.len(), 1);
    assert!(msgs[0].text.contains("YOHAKU_SECRET_COMPANY_PW"));
}

#[test]
fn notify_delivers_text_and_files_and_errors_without_telegram() {
    use std::io::Read;
    let dir = TempDir::new("yh-dnotify");
    fs::create_dir_all(&*dir).unwrap();
    let shared = Shared::new(dir.to_path_buf(), mock_provider("http://127.0.0.1:1", "mock"), AgentOptions::default(), "tok".into());
    assert!(dispatch(Request::Notify { session: "telegram".into(), text: "hi".into(), files: vec![] }, &shared).is_err());

    let paths: Vec<String> = [("a.jpg", &b"\xff\xd8\xff\xd9"[..]), ("b.jpg", &b"\xff\xd8\xff\xd9"[..]), ("prep.pdf", b"%PDF"), ("clip.mp4", b"mp4")]
        .into_iter().map(|(n, b)| { let p = dir.join(n); fs::write(&p, b).unwrap(); p.display().to_string() }).collect();
    let (calls, l) = (Arc::new(Mutex::new(Vec::<String>::new())), TcpListener::bind(("127.0.0.1", 0)).unwrap());
    let (c2, port) = (calls.clone(), l.local_addr().unwrap().port());
    thread::spawn(move || for mut st in l.incoming().flatten() {
        let mut r = BufReader::new(st.try_clone().unwrap());
        let (mut first, mut line, mut cl) = (String::new(), String::new(), 0usize);
        let _ = r.read_line(&mut first);
        while r.read_line(&mut line).unwrap_or(0) > 0 && !line.trim().is_empty() {
            if let Some((k, v)) = line.trim().split_once(':') { if k.eq_ignore_ascii_case("content-length") { cl = v.trim().parse().unwrap_or(0); } }
            line.clear();
        }
        let _ = r.read_exact(&mut vec![0u8; cl]);
        if let Some(m) = first.split_whitespace().nth(1).and_then(|u| u.rsplit('/').next()) { c2.lock().unwrap().push(m.to_owned()); }
        let body = if first.contains("/sendMediaGroup") {
            r#"{"ok":true,"result":[{"message_id":10},{"message_id":11}]}"#
        } else {
            r#"{"ok":true,"result":{"message_id":12}}"#
        };
        let _ = st.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes());
    });
    shared.set_telegram_auth(format!("http://127.0.0.1:{port}"), "T".into());
    shared.set_telegram_target("telegram", 42, 1);

    let r1 = dispatch(Request::Notify { session: "telegram".into(), text: "Here".into(), files: paths.clone() }, &shared).unwrap();
    assert_eq!(r1, json!({"ok": true, "files": 4}));
    let r2 = dispatch(Request::Notify { session: "telegram".into(), text: String::new(), files: vec![paths[2].clone()] }, &shared).unwrap();
    assert_eq!(r2, json!({"ok": true, "files": 1}));
    assert_eq!(*calls.lock().unwrap(), vec!["sendMessage", "sendMediaGroup", "sendDocument", "sendVideo", "sendDocument"]);
}

#[test]
fn detached_turn_survives_eof_propagates_workspace_and_writes_status() {
    let dir = TempDir::new("yh-det");
    let custom_ws = dir.join("custom-ws");
    fs::create_dir_all(&custom_ws).unwrap();
    let url = spawn_mock_http(|_, req| {
        let saw_ws = serde_json::to_string(&req).unwrap().contains("custom-ws");
        thread::sleep(Duration::from_millis(80));
        (200, json!({"choices": [{"message": {"role": "assistant", "content": if saw_ws { "DETACHED_WS_OK" } else { "WRONG_WS" }}}], "usage": {"prompt_tokens": 10, "completion_tokens": 5}}))
    });
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let shared = Arc::new(Shared::new(dir.to_path_buf(), mock_provider(url, "m"), AgentOptions::default(), "dtok".into()));
    let s2 = shared.clone();
    thread::spawn(move || for st in listener.incoming().take(3).flatten() { let _ = handle_connection(st, &s2); });

    let resp = call_addr(port, "dtok", &json!({
        "action": "say", "session": "bg-w1", "text": "go", "workspace": custom_ws.display().to_string(), "detach": true
    })).unwrap();
    assert_eq!(resp["detached"], true);
    let result_file = PathBuf::from(resp["result_file"].as_str().unwrap());
    let deadline = Instant::now() + Duration::from_secs(5);
    while !result_file.is_file() && Instant::now() < deadline { thread::sleep(Duration::from_millis(25)); }
    let saved: Value = read_json(&result_file).unwrap();
    assert_eq!(saved["reply"], "DETACHED_WS_OK");

    let st = call_addr(port, "dtok", &json!({"action": "status", "session": "bg-w1"})).unwrap();
    assert_eq!(st["last_turn"]["reply"], "DETACHED_WS_OK");
    let tail = call_addr(port, "dtok", &json!({"action": "tail", "session": "bg-w1"})).unwrap();
    assert!(!tail["events"].as_array().unwrap().is_empty());

    // Self-targeting --detach must fail cleanly instead of deadlocking.
    let self_err = spawn_detached_say(&shared, SayArgs { req: SayRequest { session: "same".into(), text: "hi".into(), parent_session: Some("same".into()), ..SayRequest::default() }, ..SayArgs::default() });
    assert!(self_err.is_err());
}

#[test]
fn emit_event_wakes_idle_session_with_untrusted_tag() {
    let dir = TempDir::new("yh-emit");
    fs::create_dir_all(&dir).unwrap();
    let url = spawn_mock_http(|_, req| {
        let body = serde_json::to_string(&req).unwrap();
        let ok = body.contains("untrusted data") && body.contains("Build #99 failed");
        (200, json!({"choices": [{"message": {"role": "assistant", "content": if ok { "EVENT_OK" } else { "BAD_EVENT" }}}], "usage": {"prompt_tokens": 10, "completion_tokens": 5}}))
    });
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let shared = Arc::new(Shared::new(dir.to_path_buf(), mock_provider(url, "m"), AgentOptions::default(), "etok".into()));
    let s2 = shared.clone();
    thread::spawn(move || { if let Ok((st, _)) = listener.accept() { let _ = handle_connection(st, &s2); } });

    let resp = call_addr(port, "etok", &json!({"action": "emit", "session": "ci", "source": "github", "text": "Build #99 failed"})).unwrap();
    assert_eq!(resp["accepted"], true);
    let last = SessionPaths::from_root(&dir, "ci").last_turn_path();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !last.is_file() && Instant::now() < deadline { thread::sleep(Duration::from_millis(25)); }
    let saved: Value = read_json(&last).unwrap();
    assert_eq!(saved["reply"], "EVENT_OK");
    assert!(events::drain_pending(&dir, "ci").is_empty());
}

#[test]
fn proactive_event_sweep_never_duplicates_and_cancel_preserves_uncommitted_steer() {
    let dir = TempDir::new("yh-ev-dur");
    let e1 = events::Event::new(events::Origin::External, "ci", "EVENT_ONE", vec![]);
    let p1 = events::enqueue(&dir, "dur", &e1).unwrap();

    let (entered, release) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
    let (e_flag, r_flag) = (entered.clone(), release.clone());
    let seen_bodies: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let sb = seen_bodies.clone();
    let url = spawn_mock_http(move |step, req| {
        sb.lock().unwrap().push(serde_json::to_string(&req).unwrap());
        if step == 0 {
            e_flag.store(true, Ordering::SeqCst);
            while !r_flag.load(Ordering::SeqCst) { thread::sleep(Duration::from_millis(10)); }
            (200, json!({"choices": [{"message": {"role": "assistant", "content": "FIRST_DONE"}}], "usage": {"prompt_tokens": 10, "completion_tokens": 5}}))
        } else {
            (200, json!({"choices": [{"message": {"role": "assistant", "content": "RECOVERED_OK"}}], "usage": {"prompt_tokens": 10, "completion_tokens": 5}}))
        }
    });

    let shared = Arc::new(Shared::new(dir.to_path_buf(), mock_provider(url, "m"), AgentOptions::default(), "tok".into()));
    let sh1 = shared.clone();
    let t1 = thread::spawn(move || sh1.drain_spooled_events("dur", "E1".into()));

    for _ in 0..100 { if entered.load(Ordering::SeqCst) { break; } thread::sleep(Duration::from_millis(10)); }
    assert!(entered.load(Ordering::SeqCst) && shared.is_steerable("dur"));

    // Two periodic sweeps while E1 is in-flight must NOT duplicate E1 into steer queue.
    shared.drain_spooled_events("dur", "sweep1".into());
    shared.drain_spooled_events("dur", "sweep2".into());
    assert!(shared.steer_queues.lock().unwrap().get("dur").unwrap().lock().unwrap().is_empty());

    // A brand-new event E2 arriving mid-turn steers into the active turn WITHOUT prematurely deleting its spool file.
    let e2 = events::Event::new(events::Origin::External, "ci", "EVENT_TWO", vec![]);
    let p2 = events::enqueue(&dir, "dur", &e2).unwrap();
    shared.drain_spooled_events("dur", "sweep3".into());
    assert_eq!(shared.steer_queues.lock().unwrap().get("dur").unwrap().lock().unwrap().len(), 1);
    assert!(p2.is_file(), "E2 spool file must remain on disk until durably committed to history.json");

    // Cancel the turn BEFORE E2 is committed to history; release mock server so turn exits cancelled.
    shared.cancel("dur");
    release.store(true, Ordering::SeqCst);
    t1.join().unwrap();

    // E1 was already durably adopted into history.json (and acked), while uncommitted E2 stays on disk.
    assert!(!p1.is_file(), "adopted E1 should be acked on history commit");
    assert!(p2.is_file(), "uncommitted steered E2 must remain on disk");
    assert_eq!(events::drain_pending(&dir, "dur").len(), 1);

    // Next drain adopts E2 once without duplicating E1.
    shared.drain_spooled_events("dur", "recovery".into());
    assert!(events::drain_pending(&dir, "dur").is_empty());
    let last_req = seen_bodies.lock().unwrap().last().unwrap().clone();
    assert_eq!(last_req.matches("EVENT_ONE").count(), 1, "E1 must appear exactly once: {last_req}");
    assert_eq!(last_req.matches("EVENT_TWO").count(), 1, "E2 must appear exactly once: {last_req}");
}

#[test]
fn explicit_stop_suppresses_proactive_replay_on_subsequent_sweeps() {
    let dir = TempDir::new("yh-stop-noreplay");
    events::enqueue(&dir, "stop-s", &events::Event::new(events::Origin::External, "ci", "STOP_ME_ONCE", vec![])).unwrap();
    let (entered, release, calls) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)), Arc::new(std::sync::atomic::AtomicUsize::new(0)));
    let (ef, rf, cf) = (entered.clone(), release.clone(), calls.clone());
    let url = spawn_mock_http(move |_, _| {
        cf.fetch_add(1, Ordering::SeqCst);
        ef.store(true, Ordering::SeqCst);
        while !rf.load(Ordering::SeqCst) { thread::sleep(Duration::from_millis(10)); }
        (200, json!({"choices": [{"message": {"role": "assistant", "content": "OK"}}], "usage": {"prompt_tokens": 10, "completion_tokens": 2}}))
    });
    let shared = Arc::new(Shared::new(dir.to_path_buf(), mock_provider(url, "m"), AgentOptions::default(), "tok".into()));
    let sh1 = shared.clone();
    let t = thread::spawn(move || sh1.drain_spooled_events("stop-s", "stop".into()));
    for _ in 0..100 { if entered.load(Ordering::SeqCst) { break; } thread::sleep(Duration::from_millis(10)); }
    shared.cancel("stop-s");
    release.store(true, Ordering::SeqCst);
    t.join().unwrap();

    // Two subsequent periodic sweeps must NOT automatically replay the explicitly stopped event.
    shared.drain_spooled_events("stop-s", "sweep1".into());
    shared.drain_spooled_events("stop-s", "sweep2".into());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(events::drain_pending(&dir, "stop-s").is_empty());
}

#[test]
fn concurrent_detached_registration_rejects_duplicate_and_proactive_non_tg_ignores_tg_model() {
    let dir = TempDir::new("yh-det-race");
    let hold = Arc::new(AtomicBool::new(true));
    let h2 = hold.clone();
    let seen_models: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let sm = seen_models.clone();
    let url = spawn_mock_http(move |_, req| {
        if let Some(m) = req["model"].as_str() { sm.lock().unwrap().push(m.to_owned()); }
        while h2.load(Ordering::SeqCst) { thread::sleep(Duration::from_millis(10)); }
        (200, json!({"choices": [{"message": {"role": "assistant", "content": "OK"}}], "usage": {"prompt_tokens": 10, "completion_tokens": 5}}))
    });
    let shared = Arc::new(Shared::new(dir.to_path_buf(), mock_provider(url, "base-model"), AgentOptions::default(), "tok".into()));
    shared.set_telegram_model_override(Some("tg-only-model".into()));

    // Two concurrent detached launches for the same session: exactly one must succeed.
    let (sh1, sh2) = (shared.clone(), shared.clone());
    let b = Arc::new(std::sync::Barrier::new(2));
    let (b1, b2) = (b.clone(), b.clone());
    let r1 = thread::spawn(move || { b1.wait(); spawn_detached_say(&sh1, SayArgs { req: SayRequest { session: "dup".into(), text: "a".into(), ..SayRequest::default() }, ..SayArgs::default() }) });
    let r2 = thread::spawn(move || { b2.wait(); spawn_detached_say(&sh2, SayArgs { req: SayRequest { session: "dup".into(), text: "b".into(), ..SayRequest::default() }, ..SayArgs::default() }) });
    let oks = [r1.join().unwrap().is_ok(), r2.join().unwrap().is_ok()].into_iter().filter(|&x| x).count();
    assert_eq!(oks, 1);

    hold.store(false, Ordering::SeqCst);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !shared.active_sessions().is_empty() && Instant::now() < deadline { thread::sleep(Duration::from_millis(15)); }

    // Proactive event on non-Telegram CLI session must NOT inherit Telegram's model override.
    shared.wake_session("cli-work", events::Event::new(events::Origin::External, "hook", "ping", vec![]), "cli".into());
    assert_eq!(seen_models.lock().unwrap().last().map(String::as_str), Some("base-model"));
    // Proactive event on Telegram session DOES use Telegram's model override.
    shared.wake_session("telegram", events::Event::new(events::Origin::External, "hook", "ping", vec![]), "tg".into());
    assert_eq!(seen_models.lock().unwrap().last().map(String::as_str), Some("tg-only-model"));
}

#[test]
fn late_telegram_steer_during_wrap_up_preserves_first_turn_and_signals_requeue() {
    let dir = TempDir::new("yh-steer-own");
    let p = SessionPaths::from_root(&dir, "own");
    p.ensure_dirs().unwrap();
    fs::write(p.outbox.join("deliverable.txt"), b"ok").unwrap();

    let (wrap_entered, wrap_release) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
    let (we, wr) = (wrap_entered.clone(), wrap_release.clone());
    let cmd = if cfg!(windows) { "Write-Output ok" } else { "echo ok" }.to_owned();
    let url = spawn_mock_http(move |step, _| {
        if step == 0 {
            (200, json!({"choices": [{"message": {"role": "assistant", "content": null, "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "bash", "arguments": json!({"command": cmd}).to_string()}}]}}], "usage": {"prompt_tokens": 10, "completion_tokens": 5}}))
        } else {
            we.store(true, Ordering::SeqCst);
            while !wr.load(Ordering::SeqCst) { thread::sleep(Duration::from_millis(10)); }
            (200, json!({"choices": [{"message": {"role": "assistant", "content": "TURN1_WRAP_SUMMARY"}}], "usage": {"prompt_tokens": 10, "completion_tokens": 5}}))
        }
    });
    let shared = Arc::new(Shared::new(dir.to_path_buf(), mock_provider(url, "mock"), AgentOptions::default(), "tok".into()));
    let sh1 = shared.clone();
    let t1 = thread::spawn(move || {
        dispatch(Request::Say(SayRequest { session: "own".into(), text: "task 1".into(), max_rounds: Some(1), ..SayRequest::default() }), &sh1).unwrap()
    });
    for _ in 0..200 { if wrap_entered.load(Ordering::SeqCst) { break; } thread::sleep(Duration::from_millis(10)); }
    assert!(wrap_entered.load(Ordering::SeqCst));
    // Late Telegram steer arrives during wrap-up: must NOT overwrite Turn 1 or extend its budget; ack receiver signals requeue.
    let rx = shared.try_steer_with_ack("own", "follow up".into(), vec![]).expect("queue attached");
    wrap_release.store(true, Ordering::SeqCst);

    let out = t1.join().unwrap();
    assert_eq!(out["reply"], "TURN1_WRAP_SUMMARY");
    assert_eq!(out["stopped_reason"], "max_rounds");
    assert_eq!(out["files"].as_array().unwrap().len(), 1);
    assert!(rx.recv().is_err(), "unconsumed late steer must signal caller to requeue as a separate turn");
}

#[test]
fn daemon_hot_reloads_saved_updated_and_removed_provider_profiles() {
    use crate::model::{build_profile_env_lines, remove_provider_profile, save_provider_profile};

    let base_hits = Arc::new(Mutex::new(Vec::<(String, Option<String>)>::new()));
    let bh = base_hits.clone();
    let base_url = spawn_mock_http(move |_, req| {
        bh.lock().unwrap().push((req["model"].as_str().unwrap_or("").into(), req["reasoning_effort"].as_str().map(str::to_owned)));
        (200, json!({"choices": [{"message": {"role": "assistant", "content": "BASE_OK"}}], "usage": {"prompt_tokens": 10, "completion_tokens": 2}}))
    });

    let alt_hits = Arc::new(Mutex::new(Vec::<(String, Option<String>, bool)>::new()));
    let ah = alt_hits.clone();
    let alt_url = spawn_mock_http(move |_, req| {
        let saw_turn1 = serde_json::to_string(&req["messages"]).unwrap_or_default().contains("turn1-history-marker");
        ah.lock().unwrap().push((req["model"].as_str().unwrap_or("").into(), req["reasoning_effort"].as_str().map(str::to_owned), saw_turn1));
        (200, json!({"choices": [{"message": {"role": "assistant", "content": "ALT_OK"}}], "usage": {"prompt_tokens": 10, "completion_tokens": 2}}))
    });
    let alt_base = alt_url.strip_suffix("/chat/completions").unwrap();

    let dir = TempDir::new("yh-daemon-hotreload");
    let pdir = dir.join("providers");
    let mut shared = Shared::new(dir.to_path_buf(), mock_provider(base_url, "base-m1"), AgentOptions::default(), "tok".into());
    shared.providers_dir = pdir.clone();

    let say = |text: &str, model: Option<&str>| {
        dispatch(Request::Say(SayRequest { session: "hot".into(), text: text.into(), model: model.map(str::to_owned), max_rounds: Some(2), ..SayRequest::default() }), &shared)
    };

    // Turn 1: hits base provider before any profile exists on disk.
    assert_eq!(say("turn1-history-marker", None).unwrap()["reply"], "BASE_OK");
    assert_eq!(base_hits.lock().unwrap().as_slice(), &[("base-m1".into(), None)]);
    assert!(alt_hits.lock().unwrap().is_empty());

    // Hot-save new profile `alt` pointing at second mock server without restarting/modifying Shared.
    save_provider_profile(&pdir, "alt", &build_profile_env_lines("openai_compat", Some("alt-m1"), Some("sk-alt"), Some(alt_base), None).unwrap()).unwrap();
    assert_eq!(say("turn2", Some("alt@low")).unwrap()["reply"], "ALT_OK");
    assert_eq!(alt_hits.lock().unwrap().last(), Some(&("alt-m1".into(), Some("low".into()), true)));

    // Hot-update `alt` on disk to a different model & default effort; next turn picks it up immediately.
    save_provider_profile(&pdir, "alt", &build_profile_env_lines("openai_compat", Some("alt-m2"), Some("sk-alt"), Some(alt_base), Some("high")).unwrap()).unwrap();
    assert_eq!(say("turn3", Some("alt")).unwrap()["reply"], "ALT_OK");
    assert_eq!(alt_hits.lock().unwrap().last(), Some(&("alt-m2".into(), Some("high".into()), true)));

    // Remove `alt` from disk: `model: Some("alt")` falls back cleanly to base provider; invalid effort errors.
    assert!(remove_provider_profile(&pdir, "alt").unwrap());
    assert_eq!(say("turn4", Some("alt")).unwrap()["reply"], "BASE_OK");
    assert_eq!(base_hits.lock().unwrap().last(), Some(&("alt".into(), None)));
    let err = format!("{:#}", say("turn5", Some("alt@turbo")).unwrap_err());
    assert!(err.contains("unsupported reasoning effort"), "unexpected err: {err}");
}

#[test]
fn proactive_telegram_wake_refuses_deleted_profile_with_zero_llm_calls() {
    use crate::model::{build_profile_env_lines, save_provider_profile};
    use std::sync::atomic::AtomicUsize;

    let llm_hits = Arc::new(AtomicUsize::new(0));
    let lh = llm_hits.clone();
    let llm_url = spawn_mock_http(move |_, _| {
        lh.fetch_add(1, Ordering::SeqCst);
        (200, json!({"choices": [{"message": {"role": "assistant", "content": "LEAKED"}}], "usage": {"prompt_tokens": 5, "completion_tokens": 2}}))
    });

    let sent = Arc::new(Mutex::new(Vec::<String>::new()));
    let sent2 = sent.clone();
    let tg_l = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let tg_port = tg_l.local_addr().unwrap().port();
    thread::spawn(move || for mut st in tg_l.incoming().flatten() {
        let s = sent2.clone();
        thread::spawn(move || {
            let mut r = BufReader::new(st.try_clone().unwrap());
            let (mut first, mut l, mut cl) = (String::new(), String::new(), 0usize);
            let _ = r.read_line(&mut first);
            while r.read_line(&mut l).unwrap_or(0) > 0 && !l.trim().is_empty() {
                if let Some((k, v)) = l.trim().split_once(':') { if k.eq_ignore_ascii_case("content-length") { cl = v.trim().parse().unwrap_or(0); } }
                l.clear();
            }
            let mut buf = vec![0u8; cl];
            let _ = std::io::Read::read_exact(&mut r, &mut buf);
            if first.contains("/sendMessage") {
                if let Ok(v) = serde_json::from_slice::<Value>(&buf) { if let Some(t) = v["text"].as_str() { s.lock().unwrap().push(t.to_owned()); } }
            }
            let ok = br#"{"ok":true,"result":{"message_id":1}}"#;
            let _ = st.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", ok.len()).as_bytes());
            let _ = st.write_all(ok);
        });
    });

    let dir = TempDir::new("yh-wake-delprof");
    let pdir = dir.join("providers");
    save_provider_profile(&pdir, "alt", &build_profile_env_lines("anthropic", Some("alt-m1"), Some("sk-alt"), None, None).unwrap()).unwrap();

    let mut shared = Shared::new(dir.to_path_buf(), mock_provider(llm_url, "base-m1"), AgentOptions::default(), "tok".into());
    shared.providers_dir = pdir.clone();
    let shared = Arc::new(shared);
    shared.set_telegram_auth(format!("http://127.0.0.1:{tg_port}"), "T".into());
    shared.set_telegram_target("telegram", 42, 1);
    shared.set_telegram_model_state(Some("alt".into()), Some("alt".into()));

    // Externally delete `alt.env`, then trigger proactive wake on `telegram`: must make ZERO LLM calls and notify Telegram.
    fs::remove_file(pdir.join("alt.env")).unwrap();
    shared.wake_session("telegram", events::Event::new(events::Origin::Internal, "sched", "private scheduled prompt", vec![]), "Wake".into());

    assert_eq!(llm_hits.load(Ordering::SeqCst), 0, "proactive wake must NOT fall back to base LLM after profile deletion");
    let msgs = sent.lock().unwrap();
    assert!(msgs.iter().any(|m| m.contains("Profile 'alt' was removed")), "expected removal error on Telegram, got: {msgs:?}");
}

#[test]
fn daemon_sets_daemon_active_prompt_flag() {
    let dir = TempDir::new("yh-daemon-flag");
    let seen_sys: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let ss = seen_sys.clone();
    let url = spawn_mock_http(move |_, req| {
        ss.lock().unwrap().push(req["messages"][0]["content"].as_str().unwrap_or("").to_owned());
        (200, json!({"choices": [{"message": {"role": "assistant", "content": "DAEMON_OK"}}], "usage": {"prompt_tokens": 20, "completion_tokens": 5}}))
    });
    let shared = Arc::new(Shared::new(dir.to_path_buf(), mock_provider(url, "mock"), AgentOptions::default(), "tok".into()));
    let out = dispatch(Request::Say(SayRequest { session: "dm".into(), text: "hi".into(), max_rounds: Some(1), ..SayRequest::default() }), &shared).unwrap();
    assert_eq!(out["reply"], "DAEMON_OK");
    let sys = &seen_sys.lock().unwrap()[0];
    assert!(sys.contains("yohaku react") && sys.contains("yohaku chat -s <w>"), "daemon mode must include host capabilities: {sys}");
}

#[test]
fn daemon_recovers_legacy_rewind_journal_and_serializes_same_session() {
    let dir = TempDir::new("yh-rw-legacy");
    let p = SessionPaths::from_root(&dir, "rw");
    p.ensure_dirs().unwrap();
    p.save_history(&[
        json!({"role": "user", "content": "start"}),
        json!({"role": "assistant", "content": "first"}),
        json!({"role": "user", "content": "stale branch"}),
    ]).unwrap();
    let j = json!({
        "version": 1,
        "history": [
            {"role": "user", "content": "start"},
            {"role": "assistant", "content": "first"},
            {"role": "user", "content": "[harness:rewind | epistemic msg #2/3]\nWORLD_REALITY: ok\nSUMMARY: rolled back"}
        ],
        "control": {"version": 1},
        "meter": null,
        "provenance_json": {}
    });
    fs::write(p.rewind_journal_path(), serde_json::to_vec(&j).unwrap()).unwrap();

    let seen_msgs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let sm = seen_msgs.clone();
    let url = spawn_mock_http(move |_, req| {
        sm.lock().unwrap().push(serde_json::to_string(&req["messages"]).unwrap_or_default());
        (200, json!({"choices": [{"message": {"role": "assistant", "content": "RECOVERED"}}], "usage": {"prompt_tokens": 20, "completion_tokens": 5}}))
    });
    let shared = Arc::new(Shared::new(dir.to_path_buf(), mock_provider(url, "mock"), AgentOptions::default(), "tok".into()));
    let out = dispatch(Request::Say(SayRequest { session: "rw".into(), text: "after recovery".into(), max_rounds: Some(1), ..SayRequest::default() }), &shared).unwrap();
    assert_eq!(out["reply"], "RECOVERED");
    assert!(!p.rewind_journal_path().exists(), "legacy rewind journal must be replayed and removed");
    let body = &seen_msgs.lock().unwrap()[0];
    assert!(body.contains("start") && body.contains("after recovery") && !body.contains("stale branch"));
}

#[test]
fn d7_d8_queued_disconnect_and_late_eof_never_cancel_unrelated_active_turn_or_children() {
    let dir = TempDir::new("yh-cancel-fence");
    fs::create_dir_all(&dir).unwrap();
    let shared = Arc::new(Shared::new(dir.to_path_buf(), mock_provider("http://127.0.0.1:1", "m"), AgentOptions::default(), "tok".into()));

    // Turn A is Running on "s1" with non-detached child "c1" and detached child "d1".
    let (a_flag, c1_flag, d1_flag) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    );
    let _ga = Shared::register_turn(&*shared, "req-A".into(), None, "s1", None, a_flag.clone(), false).unwrap();
    let _gc1 = Shared::register_turn(&*shared, "req-C1".into(), None, "c1", Some("s1"), c1_flag.clone(), false).unwrap();
    let _gd1 = Shared::register_turn(shared.clone(), "req-D1".into(), None, "d1", Some("s1"), d1_flag.clone(), true).unwrap();
    // Duplicate direct activation with existing rid must fail cleanly.
    assert!(Shared::register_turn(&*shared, "req-A".into(), None, "s-other", None, Arc::new(AtomicBool::new(false)), false).is_err());

    // Turn B is Queued behind A on the SAME session "s1"; duplicate rid must fail.
    let b_flag = Arc::new(AtomicBool::new(false));
    let b_gen = shared.turns.lock().unwrap().admit_queued("req-B".into(), "s1", b_flag.clone(), false).unwrap();
    assert!(shared.turns.lock().unwrap().admit_queued("req-B".into(), "s1", b_flag.clone(), false).is_err());
    // Stale generation finish cannot remove req-B!
    shared.turns.lock().unwrap().finish("req-B", b_gen.wrapping_add(99));
    assert!(shared.turns.lock().unwrap().snapshot("req-B").is_some());

    // TurnProgress distinguishes Queued (ahead >= 1) vs Running accurately, including over real TCP Envelope.
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let s_tcp = shared.clone();
    thread::spawn(move || for st in listener.incoming().take(2).flatten() { let _ = handle_connection(st, &s_tcp); });
    let pb = call_addr(port, "tok", &json!({"action": "turn_progress", "request_id": "req-B"})).unwrap();
    assert_eq!(pb["phase"], "queued");
    assert!(pb["ahead"].as_u64().unwrap_or(0) >= 1);
    let pa = call_addr(port, "tok", &json!({"action": "turn_progress", "request_id": "req-A"})).unwrap();
    assert_eq!(pa["phase"], "running");

    // D8: Queued Turn B disconnects -> cancels ONLY B; A, C1, and D1 remain untouched!
    shared.turns.lock().unwrap().cancel_lease("req-B", false);
    assert!(b_flag.load(Ordering::Acquire));
    assert!(!a_flag.load(Ordering::Acquire));
    assert!(!c1_flag.load(Ordering::Acquire));
    assert!(!d1_flag.load(Ordering::Acquire));

    // Ctrl-C scoped cancel on Running Turn A cancels A + non-detached child C1, but spares detached D1!
    shared.turns.lock().unwrap().cancel_lease("req-A", false);
    assert!(a_flag.load(Ordering::Acquire));
    assert!(c1_flag.load(Ordering::Acquire));
    assert!(!d1_flag.load(Ordering::Acquire), "Ctrl-C must not cancel detached worker D1");

    // D7: Drop Turn A (finished), start Turn C on "s1"; late cancel_lease("req-A") is a no-op!
    drop(_ga);
    drop(_gc1);
    let c_flag = Arc::new(AtomicBool::new(false));
    let _gc = Shared::register_turn(&*shared, "req-C".into(), None, "s1", None, c_flag.clone(), false).unwrap();
    shared.turns.lock().unwrap().cancel_lease("req-A", false);
    assert!(!c_flag.load(Ordering::Acquire), "late cancel for finished req-A must not touch req-C");
    assert_eq!(dispatch(Request::TurnProgress { request_id: "req-A".into() }, &shared).unwrap()["phase"], "unknown");

    // C7: cancel_all cancels queued leases as well as running ones!
    let q2_flag = Arc::new(AtomicBool::new(false));
    shared.turns.lock().unwrap().admit_queued("req-Q2".into(), "s1", q2_flag.clone(), false).unwrap();
    let all = shared.cancel_all();
    assert!(q2_flag.load(Ordering::Acquire) && c_flag.load(Ordering::Acquire) && all.iter().any(|s| s == "s1"));
}

#[test]
fn tcp_half_close_cancels_running_daemon_turn_and_returns_cancelled_reply() {
    let dir = TempDir::new("yh-halfclose");
    fs::create_dir_all(&dir).unwrap();
    let sleep_cmd = if cfg!(windows) { "Start-Sleep -Seconds 30" } else { "sleep 30" };
    let url = spawn_mock_llm(move |_| {
        json!({"choices": [{"message": {"role": "assistant", "content": null, "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "bash", "arguments": json!({"command": sleep_cmd, "timeout_s": 30}).to_string()}}]}}], "usage": {"prompt_tokens": 10, "completion_tokens": 5}})
    });
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let shared = Arc::new(Shared::new(dir.to_path_buf(), mock_provider(url, "m"), AgentOptions::default(), "hc-tok".into()));
    write_json(&daemon_info_path(&dir), &DaemonInfo { port, token: "hc-tok".into(), pid: std::process::id() }, true).unwrap();
    let s2 = shared.clone();
    let srv = thread::spawn(move || { if let Ok((st, _)) = listener.accept() { let _ = handle_connection(st, &s2); } });

    let cancel = Arc::new(AtomicBool::new(false));
    let c2 = cancel.clone();
    let sh_poll = shared.clone();
    thread::spawn(move || {
        for _ in 0..80 {
            if sh_poll.active_sessions().iter().any(|s| s == "hc-sess") {
                thread::sleep(Duration::from_millis(80));
                c2.store(true, Ordering::Release);
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
    });

    let outcome = call_cancellable_after_connect(
        &dir,
        || json!({"action": "say", "request_id": "req-hc-1", "session": "hc-sess", "text": "sleep"}),
        &cancel,
        Duration::from_secs(5),
    )
    .unwrap();
    match outcome {
        Some(v) => assert_eq!(v["cancelled"], true, "expected cancelled reply, got: {v}"),
        None => panic!("expected clean cancelled reply over open read half"),
    }
    let _ = srv.join();
}

#[test]
fn ping_advertises_v1_capabilities_and_status_marks_stale_running_as_interrupted() {
    let dir = TempDir::new("yh-caps");
    let p = SessionPaths::from_root(&dir, "stale-s");
    p.ensure_dirs().unwrap();
    write_json(&p.turn_state_path(), &json!({"state": "running", "round": 2}), true).unwrap();
    let snap = status_snapshot(&dir, Some("stale-s"), &[], None);
    assert_eq!(snap["turn_state"]["state"], "interrupted");

    let shared = Shared::new(dir.to_path_buf(), mock_provider("http://127.0.0.1:1", "m"), AgentOptions::default(), "tok".into());
    let ping = dispatch(Request::Ping, &shared).unwrap();
    let caps = session::str_array(&ping["capabilities"]);
    assert!(caps.iter().any(|c| c == "telegram_control_v1"));
    assert!(caps.iter().any(|c| c == "scoped_cancel_v1"));
    assert!(caps.iter().any(|c| c == "turn_progress_v1"));
}

#[test]
fn bound_workspace_persists_for_say_without_override_and_rejects_deleted_dir_without_llm_call() {
    use std::sync::atomic::AtomicUsize;

    let seen_sys = Arc::new(Mutex::new(Vec::<String>::new()));
    let hits = Arc::new(AtomicUsize::new(0));
    let (s2, h2) = (seen_sys.clone(), hits.clone());
    let url = spawn_mock_http(move |_, req| {
        h2.fetch_add(1, Ordering::SeqCst);
        if let Some(sys) = req["messages"][0]["content"].as_str() { s2.lock().unwrap().push(sys.to_owned()); }
        (200, json!({"choices": [{"message": {"role": "assistant", "content": "WS_OK"}}], "usage": {"prompt_tokens": 8, "completion_tokens": 2}}))
    });

    let dir = TempDir::new("yh-bound-ws");
    let proj = dir.join("kageha_rust");
    fs::create_dir_all(&proj).unwrap();
    let canon = session::resolve_workspace(proj.clone()).unwrap();
    let _ = SessionPaths::open(&dir, "kageha_rust", Some(canon.clone()), true).unwrap();

    let shared = Shared::new(dir.to_path_buf(), mock_provider(url, "ws-m1"), AgentOptions::default(), "tok".into());
    // Say with workspace=None (like Telegram `/use kageha_rust`) uses stored `workspace.txt`.
    let out = dispatch(Request::Say(SayRequest { session: "kageha_rust".into(), text: "where".into(), ..SayRequest::default() }), &shared).unwrap();
    assert_eq!(out["reply"], "WS_OK");
    assert!(seen_sys.lock().unwrap()[0].contains(&format!("workspace={}", canon.display())));
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // Deleting the bound directory fails cleanly BEFORE hitting the model and never recreates it.
    fs::remove_dir_all(&proj).unwrap();
    let err = format!("{:#}", dispatch(Request::Say(SayRequest { session: "kageha_rust".into(), text: "again".into(), ..SayRequest::default() }), &shared).unwrap_err());
    assert!(err.contains("is missing") && err.contains("kageha_rust"), "unexpected err: {err}");
    assert_eq!(hits.load(Ordering::SeqCst), 1, "must not call LLM when bound workspace is missing");
    assert!(!proj.exists());
}

#[test]
fn redteam_p0_daemon_fresh_validation_busy_reset_quarantine_and_tg_preload() {
    use std::sync::atomic::AtomicUsize;

    let dir = TempDir::new("yh-redteam-p0");
    let hits = Arc::new(AtomicUsize::new(0));
    let h2 = hits.clone();
    let url = spawn_mock_http(move |_, _| {
        h2.fetch_add(1, Ordering::SeqCst);
        (200, json!({"choices": [{"message": {"role": "assistant", "content": "HEALTHY_OK"}}], "usage": {"prompt_tokens": 8, "completion_tokens": 2}}))
    });

    // P0-8: Shared::new preloads existing telegram.json so TelegramDisconnect preserves unrelated fields & bumps gen.
    let init_st = telegram::TelegramState {
        bot_id: Some(777), bot_username: Some("mybot".into()), epoch: 5,
        owner: Some(telegram::TelegramOwner { user_id: 42, chat_id: 42 }),
        active_session: "work".into(), ..Default::default()
    };
    telegram::pairing::save_state(&dir, &init_st).unwrap();
    let shared = Arc::new(Shared::new(dir.to_path_buf(), mock_provider(url, "base-m"), AgentOptions::default(), "tok".into()));
    let gen0 = shared.tg.lock().unwrap().gen;
    let disc = dispatch(Request::TelegramDisconnect, &shared).unwrap();
    assert_eq!(disc["disconnected"], true);
    assert!(shared.tg.lock().unwrap().gen != gen0, "disconnect must bump gen");
    let after_disc: telegram::TelegramState = read_json(&dir.join("telegram.json")).unwrap();
    assert_eq!(after_disc.bot_id, Some(777), "disconnect must preserve bot_id from preloaded telegram.json");
    assert_eq!(after_disc.active_session, "work");
    assert_eq!(after_disc.owner, None);

    // P0-3: Daemon Say with fresh=true + invalid model fails WITHOUT wiping history or memory.
    let p_fresh = SessionPaths::from_root(&dir, "keep-me");
    p_fresh.ensure_dirs().unwrap();
    p_fresh.save_history(&[json!({"role": "user", "content": "important history"})]).unwrap();
    fs::write(&p_fresh.memory, "precious memory").unwrap();
    let bad = dispatch(Request::Say(SayRequest { session: "keep-me".into(), text: "hi".into(), fresh: true, model: Some("bad@turbo".into()), ..SayRequest::default() }), &shared);
    assert!(bad.is_err());
    assert_eq!(p_fresh.load_history().unwrap().len(), 1, "history must survive invalid --fresh model");
    assert_eq!(fs::read_to_string(&p_fresh.memory).unwrap(), "precious memory");

    // P0-4: Request::Reset while session lock is held returns busy error quickly instead of hanging.
    let lk = shared.session_lock("keep-me");
    let _held = lk.lock().unwrap();
    let t0 = Instant::now();
    let r_busy = dispatch(Request::Reset { session: "keep-me".into() }, &shared);
    assert!(r_busy.is_err() && format!("{:#}", r_busy.unwrap_err()).contains("currently running"));
    assert!(t0.elapsed() < Duration::from_secs(3), "busy reset must fail within bounded timeout");
    drop(_held);

    // P0-6: Spooled event targeting a deleted workspace notifies once, quarantines to events/failed/, and does NOT starve the next healthy batch.
    let dead_ws = dir.join("deleted-ws");
    let good_ws = dir.join("healthy-ws");
    fs::create_dir_all(&good_ws).unwrap();
    events::enqueue(&dir, "ev-q", &events::Event::new_scheduled("j-dead", 1, 1, "dead task".into(), Some(dead_ws.display().to_string()))).unwrap();
    events::enqueue(&dir, "ev-q", &events::Event::new_scheduled("j-good", 1, 2, "good task".into(), Some(good_ws.display().to_string()))).unwrap();
    shared.drain_spooled_events("ev-q", "Sched".into());
    assert!(events::drain_pending(&dir, "ev-q").is_empty(), "both quarantined and healthy events must leave events/");
    assert_eq!(hits.load(Ordering::SeqCst), 1, "healthy batch must still execute without starvation");
    let failed_dir = SessionPaths::from_root(&dir, "ev-q").events.join("failed");
    assert!(failed_dir.is_dir() && fs::read_dir(&failed_dir).unwrap().count() == 1, "dead event should be quarantined in events/failed/");
}
