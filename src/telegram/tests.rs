use super::{api::is_sendable_photo, *};
use crate::{agent::AgentOptions, test_util::{mock_provider, spawn_mock_http, TempDir}};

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
    let bot = Arc::new(TelegramBot { token: "T".into(), api_base: format!("http://127.0.0.1:{tg_port}"), state_dir: dir.to_path_buf(), shared, owner_id: Mutex::new(Some("42".into())), active_session: Mutex::new("s1".into()), model_override: Mutex::new(None), session_queues: Mutex::new(HashMap::new()) });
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
        deliver_proactive("http://127.0.0.1:1", "T", 42, s, &[]).unwrap();
    }
    for real in ["Done.", "None found", "NO_REPLY: actually found 1 item", "New order #123"] {
        assert!(!api::is_silent_reply(real), "must not suppress real reply: {real:?}");
    }
}

#[test]
fn telegram_persists_owner_and_preferences_across_restart() {
    let dir = TempDir::new("yh-tg-persist");
    let shared = Arc::new(Shared::new(dir.to_path_buf(), mock_provider("http://127.0.0.1:1", "m"), AgentOptions::default(), "tok".into()));
    let bot1 = TelegramBot::new("T".into(), None, dir.to_path_buf(), shared.clone()).unwrap();
    assert_eq!(bot1.authorize(&json!({"from": {"id": 77, "is_bot": false}, "chat": {"id": 77, "type": "private"}})), Some(77));
    *bot1.active_session.lock().unwrap() = "work".into();
    *bot1.model_override.lock().unwrap() = Some("fast@low".into());
    bot1.persist_state().unwrap();

    let bot2 = TelegramBot::new("T".into(), None, dir.to_path_buf(), shared.clone()).unwrap();
    assert_eq!(bot2.authorize(&json!({"from": {"id": 999, "is_bot": false}, "chat": {"id": 999, "type": "private"}})), None);
    assert_eq!(bot2.authorize(&json!({"from": {"id": 77, "is_bot": false}, "chat": {"id": 77, "type": "private"}})), Some(77));
    assert_eq!(bot2.active_session.lock().unwrap().as_str(), "work");
    assert_eq!(bot2.model_override.lock().unwrap().as_deref(), Some("fast@low"));

    // Corrupt telegram.json must fail closed instead of reverting to unpaired.
    fs::write(dir.join("telegram.json"), "{corrupt json").unwrap();
    assert!(TelegramBot::new("T".into(), None, dir.to_path_buf(), shared).is_err());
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

    let bot = Arc::new(TelegramBot {
        token: "T".into(), api_base: format!("http://127.0.0.1:{tg_port}"), state_dir: dir.to_path_buf(),
        shared: shared.clone(), owner_id: Mutex::new(Some("42".into())), active_session: Mutex::new("s-ask".into()),
        model_override: Mutex::new(None), session_queues: Mutex::new(HashMap::new()),
    });
    let res = shared.start_ask("s-ask", "Publish release?".into(), vec!["Ship".into(), "Hold".into()], Some(60)).unwrap();
    assert_eq!(res["status"], "pending");
    assert_eq!(res["channel"], "telegram");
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
    let e_single = format!("{:#}", api::send_files_api("http://127.0.0.1:1", secret, 42, &[f1.display().to_string()], None).unwrap_err());
    assert!(!e_single.contains(secret) && e_single.contains("Telegram sendPhoto failed"), "bad single error: {e_single}");
    let e_group = format!("{:#}", api::send_files_api("http://127.0.0.1:1", secret, 42, &[f1.display().to_string(), f2.display().to_string()], None).unwrap_err());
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
    let bot = TelegramBot { token: secret.into(), api_base: format!("http://127.0.0.1:{port}"), state_dir: dir.to_path_buf(), shared, owner_id: Mutex::new(Some("42".into())), active_session: Mutex::new("s".into()), model_override: Mutex::new(None), session_queues: Mutex::new(HashMap::new()) };
    let att = Attachment { kind: "photo", id: "fid".into(), size: Some(10), filename: "x.jpg".into(), mime: "image/jpeg".into() };
    let e_dl = format!("{:#}", bot.prepare_prompt("s", Some(1), &json!({"text": "hi"}), Some(att)).unwrap_err());
    assert!(!e_dl.contains(secret) && e_dl.contains("Telegram file download failed"), "bad download error: {e_dl}");
}
