use super::{api::is_sendable_photo, *};
use crate::{agent::AgentOptions, events::{Event, Origin}, test_util::{mock_provider, spawn_mock_http, TempDir}};

#[test]
fn markdown_to_html_formats_and_escapes() {
    let html = markdown_to_telegram_html("Site: **Kageha** and *Bare & Fair* (<script>).\nSee [kageha.ca](https://kageha.ca) and `yohaku cdp`.\n```bash\necho 1 < 2\n```");
    assert!(html.contains("<b>Kageha</b>") && html.contains("<i>Bare &amp; Fair</i>") && html.contains("&lt;script&gt;"));
    assert!(html.contains("<a href=\"https://kageha.ca\">kageha.ca</a>") && html.contains("<code>yohaku cdp</code>") && html.contains("<pre><code class=\"language-bash\">echo 1 &lt; 2</code></pre>"));
}

#[test]
fn build_user_prompt_includes_quote_and_attachment() {
    let p = build_user_prompt(&json!({"text": "123456", "reply_to_message": {"text": "Enter verification code"}}), Some("/tmp/audit-report.pdf"));
    assert!(p.contains("[Replying to:") && p.contains("123456") && p.contains("/tmp/audit-report.pdf"));
    // Prefers highlighted quote.text over full reply_to_message, and keeps long quotes (>600 B up to 4096 B).
    let long = "x".repeat(1200);
    let q = build_user_prompt(&json!({"text": "why?", "quote": {"text": long}, "reply_to_message": {"text": "full"}}), None);
    assert!(q.contains(&long) && !q.contains("full"));
    // >20 MiB attachment produces explicit notice instead of silently vanishing.
    let dir = TempDir::new("yh-tg-big");
    let shared = Arc::new(Shared::new(dir.to_path_buf(), mock_provider("http://127.0.0.1:1", "m"), AgentOptions::default(), "tok".into()));
    let bot = make_paired_test_bot("T", "http://127.0.0.1:1".into(), shared, 42, "s");
    let big = Attachment { kind: "document", id: "fid".into(), size: Some((MAX_FILE_BYTES + 1) as u64), filename: "big.zip".into(), mime: "application/zip".into() };
    let (out, imgs) = bot.prepare_prompt("s", Some(1), &json!({}), Some(big)).unwrap();
    assert!(imgs.is_empty() && out.contains("20 MiB"));
}

fn make_test_png(color_type: u8, rgba_or_rgb_pixels: &[u8], trns: Option<&[u8]>) -> Vec<u8> {
    use flate2::{write::ZlibEncoder, Compression};
    use std::io::Write;
    fn chunk(out: &mut Vec<u8>, kind: [u8; 4], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(&kind);
        out.extend_from_slice(data);
        out.extend_from_slice(&[0, 0, 0, 0]);
    }
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&2u32.to_be_bytes());
    ihdr.extend_from_slice(&1u32.to_be_bytes());
    ihdr.extend_from_slice(&[8, color_type, 0, 0, 0]);
    chunk(&mut png, *b"IHDR", &ihdr);
    if let Some(t) = trns { chunk(&mut png, *b"tRNS", t); }
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
    enc.write_all(&[0u8]).unwrap();
    enc.write_all(rgba_or_rgb_pixels).unwrap();
    let compressed = enc.finish().unwrap();
    chunk(&mut png, *b"IDAT", &compressed);
    chunk(&mut png, *b"IEND", &[]);
    png
}

#[test]
fn detects_transparent_pngs_without_misclassifying_opaque_rgba() {
    let opaque_rgb = make_test_png(2, &[255, 0, 0, 0, 255, 0], None);
    assert!(!png_has_transparency(&opaque_rgb));

    let opaque_rgba = make_test_png(6, &[255, 0, 0, 255, 0, 255, 0, 255], None);
    assert!(!png_has_transparency(&opaque_rgba));

    let transparent_rgba = make_test_png(6, &[255, 0, 0, 255, 0, 255, 0, 0], None);
    assert!(png_has_transparency(&transparent_rgba));

    let trns_palette = make_test_png(3, &[0, 1], Some(&[0, 255]));
    assert!(png_has_transparency(&trns_palette));

    let dir = TempDir::new("yh-png");
    fs::create_dir_all(&dir).unwrap();
    let (p_op, p_tr) = (dir.join("opaque.png"), dir.join("cutout.png"));
    fs::write(&p_op, &opaque_rgba).unwrap();
    fs::write(&p_tr, &transparent_rgba).unwrap();
    assert!(is_sendable_photo(&p_op.display().to_string()));
    assert!(!is_sendable_photo(&p_tr.display().to_string()));
}

fn make_paired_test_bot(
    token: &str,
    api_base: String,
    shared: Arc<Shared>,
    owner_uid: i64,
    active_session: &str,
) -> TelegramBot {
    let gen = {
        let mut tg = shared.tg.lock().unwrap();
        tg.state.owner = Some(TelegramOwner { user_id: owner_uid, chat_id: owner_uid });
        tg.state.active_session = active_session.to_owned();
        tg.auth = Some((api_base.clone(), token.into()));
        tg.loaded = true;
        tg.gen
    };
    TelegramBot {
        token: token.into(),
        api_base,
        bot_username: None,
        gen,
        shared,
        session_queues: Mutex::new(HashMap::new()),
    }
}

#[test]
fn telegram_dispatches_distinct_sessions_concurrently_without_blocking_commands() {
    use std::{io::{BufRead, BufReader, Read, Write}, net::TcpListener, sync::Barrier};

    let barrier = Arc::new(Barrier::new(2));
    let llm_url = spawn_mock_http(move |_, _| {
        barrier.wait();
        (200, json!({"choices":[{"message":{"role":"assistant","content":"ok"}}],"usage":{"prompt_tokens":10,"completion_tokens":2}}))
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
            let _ = r.read_exact(&mut buf);
            if first.contains("/sendMessage") {
                if let Ok(v) = serde_json::from_slice::<Value>(&buf) { if let Some(t) = v["text"].as_str() { s.lock().unwrap().push(t.to_owned()); } }
            }
            let ok = br#"{"ok":true,"result":{"message_id":1}}"#;
            let _ = st.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", ok.len()).as_bytes());
            let _ = st.write_all(ok);
        });
    });

    let dir = TempDir::new("yh-tg-par");
    let shared = Arc::new(Shared::new(dir.to_path_buf(), mock_provider(llm_url, "mock"), AgentOptions::default(), "tok".into()));
    let bot = Arc::new(make_paired_test_bot("T", format!("http://127.0.0.1:{tg_port}"), shared, 42, "s1"));
    let mk = |id: i64, text: &str| json!({"message_id": id, "from": {"id": 42, "is_bot": false}, "chat": {"id": 42, "type": "private"}, "text": text});
    bot.dispatch_incoming(mk(1, "task one"));
    bot.dispatch_incoming(mk(2, "/new s2"));
    bot.dispatch_incoming(mk(3, "task two"));
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while sent.lock().unwrap().iter().filter(|m| m.as_str() == "ok").count() < 2 && std::time::Instant::now() < deadline { thread::sleep(Duration::from_millis(25)); }
    assert_eq!(sent.lock().unwrap().iter().filter(|m| m.as_str() == "ok").count(), 2);
}

#[test]
fn deliver_proactive_suppresses_silent_sentinels_only() {
    for s in ["", "  ", "[empty]", "NO_REPLY", " no_reply ", "[SILENT]", "[no_reply]"] {
        assert!(api::is_silent_reply(s), "expected silent: {s:?}");
        // Unreachable URL proves no HTTP call is attempted for silent replies without files.
        deliver_proactive("http://127.0.0.1:1", "T", 42, s, &[], &mut |_| {}).unwrap();
    }
    for real in ["Done.", "None found", "NO_REPLY: actually found 1 item", "New order #123"] {
        assert!(!api::is_silent_reply(real), "must not suppress real reply: {real:?}");
    }
}

#[test]
fn telegram_persists_owner_and_preferences_across_restart() {
    let dir = TempDir::new("yh-tg-persist");
    let shared = Arc::new(Shared::new(dir.to_path_buf(), mock_provider("http://127.0.0.1:1", "m"), AgentOptions::default(), "tok".into()));
    let bot1 = TelegramBot::new("1000:T".into(), None, shared.clone()).unwrap();
    // D3: Unpaired bot MUST reject ordinary messages from strangers!
    assert_eq!(bot1.authorize(&json!({"from": {"id": 999, "is_bot": false}, "chat": {"id": 999, "type": "private"}})), None);
    // Pair explicitly via 50-bit pairing capability.
    let ticket = bot1.shared.tg.lock().unwrap().begin_pair(Instant::now()).unwrap();
    assert!(bot1.try_handle_pairing(&json!({"from": {"id": 77, "is_bot": false}, "chat": {"id": 77, "type": "private"}, "text": format!("/start {}", ticket.code)})));
    assert_eq!(bot1.authorize(&json!({"from": {"id": 77, "is_bot": false}, "chat": {"id": 77, "type": "private"}})), Some(77));
    bot1.set_active_session("work".into()).unwrap();
    bot1.shared.tg_mutate(|_, next| { next.model_override = Some("fast@low".into()); Ok((true, ())) }).unwrap();

    let bot2 = TelegramBot::new("1000:T".into(), None, shared.clone()).unwrap();
    assert_eq!(bot2.authorize(&json!({"from": {"id": 999, "is_bot": false}, "chat": {"id": 999, "type": "private"}})), None);
    assert_eq!(bot2.authorize(&json!({"from": {"id": 77, "is_bot": false}, "chat": {"id": 77, "type": "private"}})), Some(77));
    assert_eq!(bot2.active_session(), "work");
    assert_eq!(bot2.shared.telegram_model_state().0.as_deref(), Some("fast@low"));

    // Corrupt telegram.json must fail closed instead of reverting to unpaired.
    fs::write(dir.join("telegram.json"), "{corrupt json").unwrap();
    assert!(TelegramBot::new("1000:T".into(), None, shared).is_err());
}

#[test]
fn telegram_inline_ask_callback_is_owner_gated_and_single_use() {
    use std::{io::{BufRead, BufReader, Read, Write}, net::TcpListener};

    let llm_url = spawn_mock_http(|_, req| {
        let ok = serde_json::to_string(&req).unwrap().contains("Choice: Ship");
        (200, json!({"choices": [{"message": {"role": "assistant", "content": if ok { "ASK_RESUMED" } else { "NO_CHOICE" }}}], "usage": {"prompt_tokens": 10, "completion_tokens": 2}}))
    });
    let methods = Arc::new(Mutex::new(Vec::<String>::new()));
    let m2 = methods.clone();
    let tg_l = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let tg_port = tg_l.local_addr().unwrap().port();
    thread::spawn(move || for mut st in tg_l.incoming().flatten() {
        let mut r = BufReader::new(st.try_clone().unwrap());
        let (mut first, mut l, mut cl) = (String::new(), String::new(), 0usize);
        let _ = r.read_line(&mut first);
        while r.read_line(&mut l).unwrap_or(0) > 0 && !l.trim().is_empty() {
            if let Some((k, v)) = l.trim().split_once(':') { if k.eq_ignore_ascii_case("content-length") { cl = v.trim().parse().unwrap_or(0); } }
            l.clear();
        }
        let _ = r.read_exact(&mut vec![0u8; cl]);
        if let Some(m) = first.split_whitespace().nth(1).and_then(|u| u.rsplit('/').next()) { m2.lock().unwrap().push(m.to_owned()); }
        let ok = br#"{"ok":true,"result":{"message_id":55}}"#;
        let _ = st.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", ok.len()).as_bytes());
        let _ = st.write_all(ok);
    });

    let dir = TempDir::new("yh-tg-ask");
    fs::create_dir_all(&dir).unwrap();
    let shared = Arc::new(Shared::new(dir.to_path_buf(), mock_provider(llm_url, "mock"), AgentOptions::default(), "tok".into()));
    shared.set_telegram_auth(format!("http://127.0.0.1:{tg_port}"), "T".into());
    shared.set_telegram_target("s-ask", 42, 1);

    let bot = Arc::new(make_paired_test_bot("T", format!("http://127.0.0.1:{tg_port}"), shared.clone(), 42, "s-ask"));
    let res = shared.start_ask("s-ask", "Publish release?".into(), vec!["Ship".into(), "Hold".into()], None).unwrap();
    assert_eq!(res["status"], "pending");
    assert_eq!(res["channel"], "telegram");
    assert_eq!(res["expires_in_s"], 86_400);
    let ask_id = res["id"].as_str().unwrap().to_owned();

    // Unauthorized user click, wrong message_id, and out-of-range index must NOT burn the pending ask.
    bot.dispatch_callback(json!({"id": "cb0", "from": {"id": 999}, "message": {"chat": {"id": 42}, "message_id": 55}, "data": format!("ask:{ask_id}:0")}));
    assert!(shared.resolve_pending_ask(&ask_id, 99, Some(42), Some(55)).is_err());
    assert!(shared.resolve_pending_ask(&ask_id, 0, Some(42), Some(999)).is_err());
    thread::sleep(Duration::from_millis(50));

    // Owner click on matching message answers once, edits message, and wakes the session.
    bot.dispatch_callback(json!({"id": "cb1", "from": {"id": 42}, "message": {"chat": {"id": 42}, "message_id": 55}, "data": format!("ask:{ask_id}:0")}));
    let last = SessionPaths::from_root(&dir, "s-ask").last_turn_path();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !last.is_file() && std::time::Instant::now() < deadline { thread::sleep(Duration::from_millis(25)); }
    let saved: Value = session::read_json(&last).unwrap();
    assert_eq!(saved["reply"], "ASK_RESUMED");

    // Second click must fail because ask is single-use.
    assert!(shared.resolve_pending_ask(&ask_id, 0, Some(42), Some(55)).is_err());
    let called = methods.lock().unwrap();
    assert!(called.iter().any(|m| m == "answerCallbackQuery") && called.iter().any(|m| m == "editMessageText"));
}

#[test]
fn telegram_http_errors_strip_bot_token_url() {
    let secret = "999999:AAFakeSecretBotToken12345";
    let err = api::tg_json_api("http://127.0.0.1:1", secret, "getUpdates", &json!({})).unwrap_err();
    let msg = format!("{err:#}");
    assert!(!msg.contains(secret) && msg.contains("Telegram getUpdates failed"), "bad tg_json_api error: {msg}");

    let dir = TempDir::new("yh-tg-scrub");
    fs::create_dir_all(&dir).unwrap();
    let (f1, f2) = (dir.join("a.jpg"), dir.join("b.jpg"));
    fs::write(&f1, b"\xff\xd8\xff\xd9").unwrap();
    fs::write(&f2, b"\xff\xd8\xff\xd9").unwrap();
    let e_single = format!("{:#}", api::send_files_api("http://127.0.0.1:1", secret, 42, &[f1.display().to_string()], None, &mut |_| {}).unwrap_err());
    assert!(!e_single.contains(secret) && e_single.contains("Telegram sendPhoto failed"), "bad single error: {e_single}");
    let e_group = format!("{:#}", api::send_files_api("http://127.0.0.1:1", secret, 42, &[f1.display().to_string(), f2.display().to_string()], None, &mut |_| {}).unwrap_err());
    assert!(!e_group.contains(secret) && e_group.contains("Telegram sendMediaGroup failed"), "bad group error: {e_group}");

    // Mock getFile returning a path, then fail on file download (port closed on 2nd connection).
    let l = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = l.local_addr().unwrap().port();
    thread::spawn(move || if let Ok((mut st, _)) = l.accept() {
        let mut buf = [0u8; 2048];
        let _ = std::io::Read::read(&mut st, &mut buf);
        let body = br#"{"ok":true,"result":{"file_path":"photos/x.jpg"}}"#;
        let _ = std::io::Write::write_all(&mut st, format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).as_bytes());
        let _ = std::io::Write::write_all(&mut st, body);
    });
    let shared = Arc::new(Shared::new(dir.to_path_buf(), mock_provider("http://127.0.0.1:1", "m"), AgentOptions::default(), "tok".into()));
    let bot = make_paired_test_bot(secret, format!("http://127.0.0.1:{port}"), shared, 42, "s");
    let att = Attachment { kind: "photo", id: "fid".into(), size: Some(10), filename: "x.jpg".into(), mime: "image/jpeg".into() };
    let e_dl = format!("{:#}", bot.prepare_prompt("s", Some(1), &json!({"text": "hi"}), Some(att)).unwrap_err());
    assert!(!e_dl.contains(secret) && e_dl.contains("Telegram file download failed"), "bad download error: {e_dl}");
}

#[test]
fn telegram_model_command_switches_persists_and_syncs_shared_override() {
    use std::{io::{BufRead, BufReader, Read, Write}, net::TcpListener};

    let seen_llm = Arc::new(Mutex::new(Vec::<(String, Option<String>)>::new()));
    let seen_llm2 = seen_llm.clone();
    let llm_url = spawn_mock_http(move |_, req| {
        let model = req["model"].as_str().unwrap_or("").to_owned();
        let effort = req["reasoning_effort"].as_str().map(str::to_owned);
        seen_llm2.lock().unwrap().push((model, effort));
        (200, json!({"choices":[{"message":{"role":"assistant","content":"NO_REPLY"}}],"usage":{"prompt_tokens":10,"completion_tokens":2}}))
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
            let _ = r.read_exact(&mut buf);
            if first.contains("/sendMessage") {
                if let Ok(v) = serde_json::from_slice::<Value>(&buf) { if let Some(t) = v["text"].as_str() { s.lock().unwrap().push(t.to_owned()); } }
            }
            let ok = br#"{"ok":true,"result":{"message_id":1}}"#;
            let _ = st.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", ok.len()).as_bytes());
            let _ = st.write_all(ok);
        });
    });

    let dir = TempDir::new("yh-tg-model");
    let tg_base = format!("http://127.0.0.1:{tg_port}");
    let shared = Arc::new(Shared::new(dir.to_path_buf(), mock_provider(llm_url.clone(), "base-m1"), AgentOptions::default(), "tok".into()));
    shared.set_telegram_auth(tg_base.clone(), "T".into());
    shared.set_telegram_target("telegram", 42, 1);
    let bot = make_paired_test_bot("T", tg_base.clone(), shared.clone(), 42, "telegram");
    let last_sent = || sent.lock().unwrap().last().cloned().unwrap_or_default();
    let read_persisted = || -> Value { session::read_json(&dir.join("telegram.json")).unwrap() };

    // 1. Overview commands (/model, /model list, /model ls) report active config without mutating state.
    for cmd in ["/model", "/model list", "/model ls"] {
        bot.handle_command(42, cmd);
        let msg = last_sent();
        assert!(msg.contains("Model:") && msg.contains("base-m1") && msg.contains("default"), "{cmd} -> {msg}");
        assert!(bot.shared.telegram_model_state().0.is_none());
    }

    // 2. /model yh-fast@low switches, persists (0600 on Unix), and syncs shared.telegram_model_override.
    bot.handle_command(42, "/model yh-fast@low");
    let m_sw = last_sent();
    assert!(m_sw.contains("Switched to") && m_sw.contains("yh-fast") && m_sw.contains("low"), "{m_sw}");
    assert_eq!(bot.shared.telegram_model_state().0.as_deref(), Some("yh-fast@low"));
    assert_eq!(read_persisted()["model_override"], "yh-fast@low");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(dir.join("telegram.json")).unwrap().permissions().mode() & 0o777, 0o600);
    }
    bot.handle_command(42, "/model");
    let m_ov = last_sent();
    assert!(m_ov.contains("yh-fast") && m_ov.contains("low"), "{m_ov}");
    shared.wake_session("telegram", Event::new(Origin::Internal, "t1", "ping", vec![]), "t1".into());
    assert_eq!(seen_llm.lock().unwrap().last(), Some(&("yh-fast".into(), Some("low".into()))));

    // 3. /model @high updates effort in-place, persists, and syncs shared override.
    bot.handle_command(42, "/model @high");
    let m_eff = last_sent();
    assert!(m_eff.contains("Switched to") && m_eff.contains("yh-fast") && m_eff.contains("high"), "{m_eff}");
    assert_eq!(bot.shared.telegram_model_state().0.as_deref(), Some("yh-fast@high"));
    assert_eq!(read_persisted()["model_override"], "yh-fast@high");
    shared.wake_session("telegram", Event::new(Origin::Internal, "t2", "ping", vec![]), "t2".into());
    assert_eq!(seen_llm.lock().unwrap().last(), Some(&("yh-fast".into(), Some("high".into()))));

    // 4. Invalid spec errors cleanly without altering override or telegram.json.
    bot.handle_command(42, "/model default:");
    assert!(last_sent().contains("Model error:"));
    assert_eq!(bot.shared.telegram_model_state().0.as_deref(), Some("yh-fast@high"));
    assert_eq!(read_persisted()["model_override"], "yh-fast@high");

    // 5. /model default resets override, persists null, and restores base model on shared proactive wakes.
    bot.handle_command(42, "/model default");
    let m_rst = last_sent();
    assert!(m_rst.contains("Reset model to") && m_rst.contains("base-m1"), "{m_rst}");
    assert!(bot.shared.telegram_model_state().0.is_none());
    assert!(read_persisted()["model_override"].is_null());
    shared.wake_session("telegram", Event::new(Origin::Internal, "t3", "ping", vec![]), "t3".into());
    assert_eq!(seen_llm.lock().unwrap().last(), Some(&("base-m1".into(), None)));

    // 6. Restart restores persisted model_override into a fresh Shared instance.
    bot.handle_command(42, "/model yh-fast@low");
    let shared2 = Arc::new(Shared::new(dir.to_path_buf(), mock_provider(llm_url, "base-m1"), AgentOptions::default(), "tok".into()));
    let bot2 = TelegramBot::new("T".into(), None, shared2.clone()).unwrap();
    assert_eq!(bot2.shared.telegram_model_state().0.as_deref(), Some("yh-fast@low"));
    shared2.set_telegram_auth(tg_base, "T".into());
    shared2.wake_session("telegram", Event::new(Origin::Internal, "t4", "ping", vec![]), "t4".into());
    assert_eq!(seen_llm.lock().unwrap().last(), Some(&("yh-fast".into(), Some("low".into()))));
}

#[test]
fn telegram_model_switches_cross_protocol_profiles_in_isolated_dir() {
    use std::{io::{BufRead, BufReader, Read, Write}, net::TcpListener};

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
            let _ = r.read_exact(&mut buf);
            if first.contains("/sendMessage") {
                if let Ok(v) = serde_json::from_slice::<Value>(&buf) { if let Some(t) = v["text"].as_str() { s.lock().unwrap().push(t.to_owned()); } }
            }
            let ok = br#"{"ok":true,"result":{"message_id":1}}"#;
            let _ = st.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", ok.len()).as_bytes());
            let _ = st.write_all(ok);
        });
    });

    let dir = TempDir::new("yh-tg-prof");
    let pdir = dir.join("providers");
    model::save_provider_profile(&pdir, "alt", &model::build_profile_env_lines("anthropic", Some("alt-ant-1"), Some("sk-alt-secret"), None, Some("low")).unwrap()).unwrap();
    model::save_provider_profile(&pdir, "compat", &model::build_profile_env_lines("openai_compat", Some("alt-cmp-1"), Some("sk-cmp-secret"), Some("http://127.0.0.1:9999/v1"), None).unwrap()).unwrap();

    let tg_base = format!("http://127.0.0.1:{tg_port}");
    let mut sh = Shared::new(dir.to_path_buf(), mock_provider("http://127.0.0.1:1/v1/chat/completions", "base-m1"), AgentOptions::default(), "tok".into());
    sh.providers_dir = pdir;
    let shared = Arc::new(sh);
    shared.set_telegram_auth(tg_base.clone(), "T".into());
    let bot = make_paired_test_bot("T", tg_base, shared, 42, "telegram");
    let last_sent = || sent.lock().unwrap().last().cloned().unwrap_or_default();
    let read_persisted = || -> Value { session::read_json(&dir.join("telegram.json")).unwrap() };

    // Case-insensitive /model LIST displays TempDir profiles without leaking API keys.
    bot.handle_command(42, "/model LIST");
    let list_msg = last_sent();
    assert!(list_msg.contains("base-m1") && list_msg.contains("alt") && list_msg.contains("compat"), "{list_msg}");
    assert!(!list_msg.contains("sk-alt-secret") && !list_msg.contains("sk-cmp-secret"), "key leaked: {list_msg}");

    // Switch to Anthropic profile, adjust effort via @high, sticky-switch with spaced @effort, then cross-protocol to compat.
    bot.handle_command(42, "/model alt");
    let m1 = last_sent();
    assert!(m1.contains("Switched to") && m1.contains("alt-ant-1") && m1.contains("Anthropic") && m1.contains("low"), "{m1}");
    assert_eq!(bot.shared.telegram_model_state().0.as_deref(), Some("alt"));
    assert_eq!(read_persisted()["model_override"], "alt");

    bot.handle_command(42, "/model @high");
    let m2 = last_sent();
    assert!(m2.contains("alt-ant-1") && m2.contains("Anthropic") && m2.contains("high"), "{m2}");
    assert_eq!(bot.shared.telegram_model_state().0.as_deref(), Some("alt@high"));
    assert_eq!(read_persisted()["model_override"], "alt@high");

    bot.handle_command(42, "/model alt-ant-2 @medium");
    let m3 = last_sent();
    assert!(m3.contains("alt-ant-2") && m3.contains("Anthropic") && m3.contains("medium"), "{m3}");
    assert_eq!(bot.shared.telegram_model_state().0.as_deref(), Some("alt:alt-ant-2@medium"));

    // `/model default <effort>` breaks out to base provider; `/model default default` resets; `/model default @bogus` preserves active.
    bot.handle_command(42, "/model default @bogus");
    assert!(last_sent().contains("Model error:"));
    assert_eq!(bot.shared.telegram_model_state().0.as_deref(), Some("alt:alt-ant-2@medium"));
    for cmd in ["/model default high", "/model default @high", "/model DEFAULT@HIGH"] {
        bot.handle_command(42, "/model alt:alt-ant-2@medium");
        bot.handle_command(42, cmd);
        let msg = last_sent();
        assert!(msg.contains("base-m1") && msg.contains("OpenAiCompat") && msg.contains("high"), "{cmd} -> {msg}");
        assert_eq!(bot.shared.telegram_model_state().0.as_deref(), Some("@high"), "{cmd}");
        assert_eq!(read_persisted()["model_override"], "@high", "{cmd}");
    }
    for reset in ["/model default default", "/model default @default"] {
        bot.handle_command(42, "/model alt:alt-ant-2@medium");
        bot.handle_command(42, reset);
        assert!(last_sent().contains("Reset model to") && last_sent().contains("base-m1"), "{reset}");
        assert!(bot.shared.telegram_model_state().0.is_none(), "{reset}");
        assert!(read_persisted()["model_override"].is_null(), "{reset}");
    }

    bot.handle_command(42, "/model compat");
    let m4 = last_sent();
    assert!(m4.contains("alt-cmp-1") && m4.contains("OpenAiCompat"), "{m4}");
    assert_eq!(bot.shared.telegram_model_state().0.as_deref(), Some("compat"));
    assert_eq!(read_persisted()["model_override"], "compat");

    // Bare/trailing '@' and bogus runtime effort inputs must error cleanly without mutating active override or telegram.json.
    for bad in ["/model @", "/model bare@", "/model compat:m@", "/model compat @", "/model @bogus", "/model fast@turbo", "/model compat@nope"] {
        bot.handle_command(42, bad);
        assert!(last_sent().contains("Model error:"), "{bad} -> {}", last_sent());
        assert_eq!(bot.shared.telegram_model_state().0.as_deref(), Some("compat"), "{bad}");
        assert_eq!(read_persisted()["model_override"], "compat", "{bad}");
    }

    // Mixed-case runtime effort normalizes to lowercase; @DEFAULT clears effort.
    bot.handle_command(42, "/model @HIGH");
    assert!(last_sent().contains("alt-cmp-1") && last_sent().contains("high"), "{}", last_sent());
    bot.handle_command(42, "/model @DEFAULT");
    assert!(last_sent().contains("alt-cmp-1") && last_sent().contains("default"), "{}", last_sent());

    bot.handle_command(42, "/model default");
    let m_rst = last_sent();
    assert!(m_rst.contains("Reset model to") && m_rst.contains("base-m1"), "{m_rst}");
    assert!(bot.shared.telegram_model_state().0.is_none());
    assert!(read_persisted()["model_override"].is_null());
}

#[test]
fn telegram_deleted_profile_guard_blocks_prompts_and_effort_until_switched() {
    use std::{io::{BufRead, BufReader, Read, Write}, net::TcpListener, sync::atomic::{AtomicUsize, Ordering}};

    let llm_hits = Arc::new(AtomicUsize::new(0));
    let lh = llm_hits.clone();
    let llm_url = spawn_mock_http(move |_, _| {
        lh.fetch_add(1, Ordering::SeqCst);
        (200, json!({"choices":[{"message":{"role":"assistant","content":"BASE_OK"}}],"usage":{"prompt_tokens":10,"completion_tokens":2}}))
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
            let _ = r.read_exact(&mut buf);
            if first.contains("/sendMessage") {
                if let Ok(v) = serde_json::from_slice::<Value>(&buf) { if let Some(t) = v["text"].as_str() { s.lock().unwrap().push(t.to_owned()); } }
            }
            let ok = br#"{"ok":true,"result":{"message_id":1}}"#;
            let _ = st.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", ok.len()).as_bytes());
            let _ = st.write_all(ok);
        });
    });

    let dir = TempDir::new("yh-tg-delprof");
    let pdir = dir.join("providers");
    model::save_provider_profile(&pdir, "alt", &model::build_profile_env_lines("anthropic", Some("alt-m1"), Some("sk-alt"), None, None).unwrap()).unwrap();

    let tg_base = format!("http://127.0.0.1:{tg_port}");
    let mut shared = Shared::new(dir.to_path_buf(), mock_provider(llm_url.clone(), "base-m1"), AgentOptions::default(), "tok".into());
    shared.providers_dir = pdir.clone();
    let shared = Arc::new(shared);
    shared.set_telegram_auth(tg_base.clone(), "T".into());

    let bot = make_paired_test_bot("T", tg_base.clone(), shared, 42, "telegram");
    let last_sent = || sent.lock().unwrap().last().cloned().unwrap_or_default();
    let read_persisted = || -> Value { session::read_json(&dir.join("telegram.json")).unwrap() };

    // Switch to saved profile `alt`: persists `model_profile` and restores across restart.
    bot.handle_command(42, "/model alt");
    assert_eq!(bot.shared.telegram_model_state().1.as_deref(), Some("alt"));
    assert_eq!(read_persisted()["model_profile"], "alt");

    let mut sh2 = Shared::new(dir.to_path_buf(), mock_provider(llm_url, "base-m1"), AgentOptions::default(), "tok".into());
    sh2.providers_dir = pdir.clone();
    let bot2 = TelegramBot::new("T".into(), None, Arc::new(sh2)).unwrap();
    assert_eq!(bot2.shared.telegram_model_state().1.as_deref(), Some("alt"));

    // Externally delete `alt.env`: `/model @high` blocked, `/model` reports removed, and `handle_prompt` refuses with ZERO LLM calls.
    fs::remove_file(pdir.join("alt.env")).unwrap();

    bot.handle_command(42, "/model @high");
    assert!(last_sent().contains("Profile 'alt' was removed"), "{}", last_sent());
    assert_eq!(bot.shared.telegram_model_state().0.as_deref(), Some("alt"));
    assert_eq!(bot.shared.telegram_model_state().1.as_deref(), Some("alt"));

    bot.handle_command(42, "/model");
    assert!(last_sent().contains("was removed"), "{}", last_sent());

    bot.handle_prompt("telegram", 42, &json!({"message_id": 10, "chat": {"id": 42}, "text": "private prompt"}));
    assert!(last_sent().contains("Profile 'alt' was removed"), "{}", last_sent());
    assert_eq!(llm_hits.load(Ordering::SeqCst), 0, "deleted profile must NEVER fall back to base LLM");

    // `/model default` clears `model_profile` and restores normal chatting.
    bot.handle_command(42, "/model default");
    assert!(bot.shared.telegram_model_state().1.is_none());
    assert!(read_persisted()["model_profile"].is_null());
    bot.handle_prompt("telegram", 42, &json!({"message_id": 11, "chat": {"id": 42}, "text": "hello base"}));
    assert_eq!(llm_hits.load(Ordering::SeqCst), 1);
    assert_eq!(last_sent(), "BASE_OK");
}

#[test]
fn telegram_pairing_redeems_once_ignores_wrong_codes_and_clears_stale_targets_on_disconnect() {
    let dir = TempDir::new("yh-tg-pair-e2e");
    fs::create_dir_all(&dir).unwrap();
    let shared = Arc::new(Shared::new(dir.to_path_buf(), mock_provider("http://127.0.0.1:1", "m"), AgentOptions::default(), "tok".into()));
    let _bot_initial = Arc::new(TelegramBot::new("4444:secret".into(), None, shared.clone()).unwrap());

    // Begin pairing via controller; reconfigure on same bot_id MUST preserve live ticket.
    let ticket = shared.tg.lock().unwrap().begin_pair(Instant::now()).unwrap();
    let bot = Arc::new(TelegramBot::new("4444:secret".into(), None, shared.clone()).unwrap());
    assert!(shared.tg.lock().unwrap().pending.is_some(), "same-bot reconfigure must preserve pending ticket");

    // Stranger wrong code is silently dropped and does NOT burn the pending code.
    let wrong = json!({"from": {"id": 999, "is_bot": false}, "chat": {"id": 999, "type": "private"}, "text": "/start 0000000000"});
    assert!(bot.try_handle_pairing(&wrong));
    assert_eq!(bot.authorize(&wrong), None);

    // Owner redeems with valid code -> persisted to telegram.json, authorized, and replay ignored.
    let good = json!({"from": {"id": 42, "is_bot": false}, "chat": {"id": 42, "type": "private"}, "text": format!("/start {}", ticket.code)});
    assert!(bot.try_handle_pairing(&good));
    assert_eq!(bot.authorize(&good), Some(42));
    assert_eq!(shared.resolve_telegram_send_ctx("telegram").map(|c| c.chat_id), Some(42));

    // Replay by another user fails.
    let replay = json!({"from": {"id": 777, "is_bot": false}, "chat": {"id": 777, "type": "private"}, "text": format!("/start {}", ticket.code)});
    assert!(!bot.try_handle_pairing(&replay));
    assert_eq!(bot.authorize(&replay), None);

    // Disconnect revokes owner AND clears outbound targets (Outbound Ownership Invariant) without deadlock.
    let disc = daemon::dispatch(Request::TelegramDisconnect, &shared).unwrap();
    assert_eq!(disc["disconnected"], true);
    assert!(shared.resolve_telegram_send_ctx("telegram").is_none());
    assert_eq!(bot.authorize(&good), None);

    // C2 + Generation fencing: switching bot bumps gen -> old `bot` is stale and cannot resurrect owner or persist!
    let bot_new = Arc::new(TelegramBot::new("5555:newtok".into(), None, shared.clone()).unwrap());
    assert!(bot.is_stale() && !bot_new.is_stale());
    let reloaded: TelegramState = session::read_json(&dir.join("telegram.json")).unwrap();
    assert_eq!(reloaded.owner, None);
}

#[test]
fn telegram_strict_use_and_queued_messages_revoked_on_disconnect() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let dir = TempDir::new("yh-tg-strict-revoke");
    fs::create_dir_all(&dir).unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let h2 = hits.clone();
    let (entered, release) = (Arc::new(std::sync::atomic::AtomicBool::new(false)), Arc::new(std::sync::atomic::AtomicBool::new(false)));
    let (ef, rf) = (entered.clone(), release.clone());
    let llm_url = spawn_mock_http(move |_, _| {
        let n = h2.fetch_add(1, Ordering::SeqCst);
        if n == 0 {
            ef.store(true, Ordering::SeqCst);
            while !rf.load(Ordering::SeqCst) { thread::sleep(Duration::from_millis(10)); }
        }
        (200, json!({"choices":[{"message":{"role":"assistant","content":"OK"}}],"usage":{"prompt_tokens":5,"completion_tokens":2}}))
    });
    let shared = Arc::new(Shared::new(dir.to_path_buf(), mock_provider(llm_url, "m"), AgentOptions::default(), "tok".into()));
    let bot = Arc::new(make_paired_test_bot("T", "http://127.0.0.1:1".into(), shared.clone(), 42, "telegram"));

    // P1: /use nonexistent must NOT create session dir or switch active_session.
    bot.dispatch_incoming(json!({"from": {"id": 42, "is_bot": false}, "chat": {"id": 42, "type": "private"}, "text": "/use nonexistent"}));
    assert_eq!(bot.active_session(), "telegram");
    assert!(!dir.join("sessions/nonexistent").exists());

    // P0-5: /reset captures active_session synchronously so an immediate /use sess-b resets sess-a, NOT sess-b!
    let pa = SessionPaths::from_root(&dir, "sess-a"); pa.ensure_dirs().unwrap();
    pa.save_history(&[json!({"role": "user", "content": "reset-a"})]).unwrap();
    let pb = SessionPaths::from_root(&dir, "sess-b"); pb.ensure_dirs().unwrap();
    pb.save_history(&[json!({"role": "user", "content": "keep-b"})]).unwrap();
    bot.set_active_session("sess-a".into()).unwrap();
    let lk_a = shared.session_lock("sess-a");
    let guard_a = lk_a.lock().unwrap();
    bot.dispatch_incoming(json!({"from": {"id": 42, "is_bot": false}, "chat": {"id": 42, "type": "private"}, "text": "/reset"}));
    bot.dispatch_incoming(json!({"from": {"id": 42, "is_bot": false}, "chat": {"id": 42, "type": "private"}, "text": "/use sess-b"}));
    assert_eq!(bot.active_session(), "sess-b");
    thread::sleep(Duration::from_millis(50));
    drop(guard_a);
    let dl = Instant::now() + Duration::from_secs(2);
    while !pa.load_history().unwrap().is_empty() && Instant::now() < dl { thread::sleep(Duration::from_millis(15)); }
    assert!(pa.load_history().unwrap().is_empty(), "sess-a should be reset");
    assert_eq!(pb.load_history().unwrap().len(), 1, "sess-b must NOT be wiped by earlier /reset");
    bot.set_active_session("telegram".into()).unwrap();

    // P0-8: Message #1 blocks inside LLM while message #2 is queued; TelegramDisconnect revokes owner so #2 NEVER runs!
    bot.dispatch_incoming(json!({"message_id": 1, "from": {"id": 42, "is_bot": false}, "chat": {"id": 42, "type": "private"}, "text": "first"}));
    for _ in 0..100 { if entered.load(Ordering::SeqCst) { break; } thread::sleep(Duration::from_millis(10)); }
    assert!(entered.load(Ordering::SeqCst));
    bot.enqueue_session_msg("telegram", 42, json!({"message_id": 2, "from": {"id": 42, "is_bot": false}, "chat": {"id": 42, "type": "private"}, "text": "second after unpair"}));
    daemon::dispatch(Request::TelegramDisconnect, &shared).unwrap();
    release.store(true, Ordering::SeqCst);
    thread::sleep(Duration::from_millis(150));
    assert_eq!(hits.load(Ordering::SeqCst), 1, "queued message must NOT execute after TelegramDisconnect");
}

#[test]
fn telegram_reply_routing_switches_stickily_tracks_albums_and_scopes_reset() {
    use std::{io::{BufRead, BufReader, Read, Write}, net::TcpListener, sync::atomic::{AtomicI64, Ordering}};

    let dir = TempDir::new("yh-tg-reply-route");
    let px = SessionPaths::from_root(&dir, "sess-x"); px.ensure_dirs().unwrap();
    let py = SessionPaths::from_root(&dir, "sess-y"); py.ensure_dirs().unwrap();

    let seen_prompts = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let sp2 = seen_prompts.clone();
    let llm_url = spawn_mock_http(move |_, req| {
        let body = serde_json::to_string(&req).unwrap();
        let sess = req["prompt_cache_key"].as_str().unwrap_or("").trim_start_matches("yohaku-").to_owned();
        let last = req["messages"].as_array().and_then(|a| a.last()).and_then(|m| m["content"].as_str()).unwrap_or("").to_owned();
        sp2.lock().unwrap().push((sess, last));
        let reply = if body.contains("alert-trigger") { "ALERT_FROM_X" } else { "REPLY_OK" };
        (200, json!({"choices":[{"message":{"role":"assistant","content": reply}}],"usage":{"prompt_tokens":10,"completion_tokens":2}}))
    });

    let next_mid = Arc::new(AtomicI64::new(1000));
    let sent_texts = Arc::new(Mutex::new(Vec::<String>::new()));
    let (nm2, st2) = (next_mid.clone(), sent_texts.clone());
    let tg_l = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let tg_port = tg_l.local_addr().unwrap().port();
    thread::spawn(move || for mut st in tg_l.incoming().flatten() {
        let (nm, texts) = (nm2.clone(), st2.clone());
        thread::spawn(move || {
            let mut r = BufReader::new(st.try_clone().unwrap());
            let (mut first, mut l, mut cl) = (String::new(), String::new(), 0usize);
            let _ = r.read_line(&mut first);
            while r.read_line(&mut l).unwrap_or(0) > 0 && !l.trim().is_empty() {
                if let Some((k, v)) = l.trim().split_once(':') { if k.eq_ignore_ascii_case("content-length") { cl = v.trim().parse().unwrap_or(0); } }
                l.clear();
            }
            let mut buf = vec![0u8; cl];
            let _ = r.read_exact(&mut buf);
            let resp = if first.contains("/sendMediaGroup") {
                let a = nm.fetch_add(1, Ordering::SeqCst);
                let b = nm.fetch_add(1, Ordering::SeqCst);
                json!({"ok": true, "result": [{"message_id": a}, {"message_id": b}]})
            } else {
                if first.contains("/sendMessage") {
                    if let Ok(v) = serde_json::from_slice::<Value>(&buf) {
                        if let Some(t) = v["text"].as_str() { texts.lock().unwrap().push(t.to_owned()); }
                    }
                }
                let id = nm.fetch_add(1, Ordering::SeqCst);
                json!({"ok": true, "result": {"message_id": id}})
            };
            let body = serde_json::to_vec(&resp).unwrap();
            let _ = st.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).as_bytes());
            let _ = st.write_all(&body);
        });
    });

    let tg_base = format!("http://127.0.0.1:{tg_port}");
    let shared = Arc::new(Shared::new(dir.to_path_buf(), mock_provider(llm_url, "mock"), AgentOptions::default(), "tok".into()));
    let bot = Arc::new(make_paired_test_bot("T", tg_base.clone(), shared.clone(), 42, "sess-y"));

    // 1. Proactive alert from sess-x (with 2-photo album) while active_session is sess-y.
    let (p1, p2) = (dir.join("a.jpg"), dir.join("b.jpg"));
    fs::write(&p1, b"\xff\xd8\xff\xd9").unwrap();
    fs::write(&p2, b"\xff\xd8\xff\xd9").unwrap();
    daemon::dispatch(Request::Notify { session: "sess-x".into(), text: "LinkedIn alert".into(), files: vec![p1.display().to_string(), p2.display().to_string()] }, &shared).unwrap();
    // Receiving an alert must NOT flip active_session away from sess-y.
    assert_eq!(bot.active_session(), "sess-y");
    let alert_mid = 1000;
    let album_mid_2 = 1002;
    {
        let tg = shared.tg.lock().unwrap();
        assert_eq!(tg.state.session_for_message(alert_mid), Some("sess-x"));
        assert_eq!(tg.state.session_for_message(1001), Some("sess-x"));
        assert_eq!(tg.state.session_for_message(album_mid_2), Some("sess-x"));
    }

    // 2. First user message in sess-y gets inbound message_id 200 mapped to sess-y.
    let mk = |id: i64, text: &str, reply_to: Option<i64>| {
        let mut m = json!({"message_id": id, "from": {"id": 42, "is_bot": false}, "chat": {"id": 42, "type": "private"}, "text": text});
        if let Some(rt) = reply_to { m["reply_to_message"] = json!({"message_id": rt, "text": "quoted"}); }
        m
    };
    bot.dispatch_incoming(mk(200, "stay in y", None));

    // 3. User swipes-to-reply to sess-x's album photo, then sends two plain follow-ups ("You do that man", "Submit").
    bot.dispatch_incoming(mk(201, "check this", Some(album_mid_2)));
    bot.dispatch_incoming(mk(202, "You do that man", None));
    bot.dispatch_incoming(mk(203, "Submit", None));
    assert_eq!(bot.active_session(), "sess-x");

    let dl = Instant::now() + Duration::from_secs(5);
    while seen_prompts.lock().unwrap().len() < 4 && Instant::now() < dl { thread::sleep(Duration::from_millis(20)); }
    {
        let log = seen_prompts.lock().unwrap();
        assert!(log.iter().any(|(s, p)| s.starts_with("sess-y") && p.contains("stay in y")), "{log:?}");
        assert!(log.iter().any(|(s, p)| s.starts_with("sess-x") && p.contains("check this")), "{log:?}");
        assert!(log.iter().any(|(s, p)| s.starts_with("sess-x") && p.contains("You do that man")), "{log:?}");
        assert!(log.iter().any(|(s, p)| s.starts_with("sess-x") && p.contains("Submit")), "{log:?}");
    }
    // Wait briefly for the switch notice thread and verify exactly one switch notice was sent.
    thread::sleep(Duration::from_millis(80));
    let switch_notices = sent_texts.lock().unwrap().iter().filter(|t| t.contains("Switched to session:") && t.contains("sess-x")).count();
    assert_eq!(switch_notices, 1, "expected exactly 1 switch notice: {:?}", *sent_texts.lock().unwrap());

    // 4. Replying `/reset` to sess-y's message 200 resets sess-y WITHOUT switching active_session (sess-x) or wiping sess-x!
    assert!(!px.load_history().unwrap().is_empty() && !py.load_history().unwrap().is_empty());
    bot.dispatch_incoming(mk(204, "/reset", Some(200)));
    let dl2 = Instant::now() + Duration::from_secs(3);
    while !py.load_history().unwrap().is_empty() && Instant::now() < dl2 { thread::sleep(Duration::from_millis(20)); }
    assert!(py.load_history().unwrap().is_empty(), "sess-y must be reset by replied /reset");
    assert!(!px.load_history().unwrap().is_empty(), "sess-x must stay intact");
    assert_eq!(bot.active_session(), "sess-x", "/reset reply must not flip active_session");

    // 5. Replying to own earlier message 200 in sess-y switches back to sess-y.
    bot.dispatch_incoming(mk(205, "back to y", Some(200)));
    assert_eq!(bot.active_session(), "sess-y");

    // 6. Deleted session fallback: delete sess-x, reply to alert_mid -> stays on sess-y and prunes stale route.
    fs::remove_dir_all(&px.session_dir).unwrap();
    bot.dispatch_incoming(mk(206, "/reset", Some(alert_mid)));
    thread::sleep(Duration::from_millis(80));
    assert_eq!(bot.active_session(), "sess-y");
    bot.dispatch_incoming(mk(207, "after delete", Some(alert_mid)));
    assert_eq!(bot.active_session(), "sess-y");
    assert_eq!(shared.tg.lock().unwrap().state.session_for_message(alert_mid), None, "stale route to deleted session should be pruned");

    // 7. Stale epoch / wrong token receipt cannot record routes.
    let stale_ctx = TelegramSendCtx { api_base: tg_base.clone(), token: "WRONG".into(), chat_id: 42, gen: bot.gen, epoch: 0 };
    shared.record_telegram_messages(&stale_ctx, "sess-y", &[9999]);
    assert_eq!(shared.tg.lock().unwrap().state.session_for_message(9999), None);

    // 8. Partial delivery: text succeeds and records ID before a missing file causes send_files_api_tracked to error.
    let mut recorded = Vec::new();
    let err = deliver_proactive(&tg_base, "T", 42, "partial ok", &["/nonexistent/file.png".into()], &mut |ids| recorded.extend_from_slice(ids));
    assert!(err.is_err());
    assert_eq!(recorded.len(), 1, "text message ID must be recorded even when subsequent file send fails");
}
