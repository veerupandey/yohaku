use super::*;
use crate::{session::http_fast, test_util::TempDir};
use base64::Engine;
use std::sync::mpsc;
use tungstenite::Message;

fn spawn_mock_ws(handler: impl Fn(&str, &Value) -> Value + Send + Sync + 'static) -> (u16, Arc<Mutex<Vec<Value>>>) {
    let ws_l = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let ws_port = ws_l.local_addr().unwrap().port();
    let cmds: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let (cmds2, h) = (cmds.clone(), Arc::new(handler));
    thread::spawn(move || {
        for stream in ws_l.incoming().flatten() {
            let (cmds, h) = (cmds2.clone(), h.clone());
            thread::spawn(move || {
                let Ok(mut ws) = tungstenite::accept(stream) else { return };
                while let Ok(Message::Text(txt)) = ws.read() {
                    let req: Value = serde_json::from_str(&txt).unwrap_or(Value::Null);
                    let id = req["id"].as_u64().unwrap_or(0);
                    let m = req["method"].as_str().unwrap_or("");
                    cmds.lock().unwrap().push(req.clone());
                    let mut reply = h(m, &req);
                    reply["id"] = json!(id);
                    let _ = ws.send(Message::Text(reply.to_string().into()));
                }
            });
        }
    });
    (ws_port, cmds)
}

fn spawn_mock_cdp_http(tabs: Value) -> (u16, Arc<Mutex<Vec<String>>>) {
    let http_l = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let http_port = http_l.local_addr().unwrap().port();
    let activated: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let act2 = activated.clone();
    thread::spawn(move || {
        for mut st in http_l.incoming().flatten() {
            if let Ok((_, path, _)) = read_http_request(&mut st) {
                if path == "/json/list" { write_http(&mut st, 200, "application/json", "", tabs.to_string().as_bytes()); }
                else if let Some(id) = path.strip_prefix("/json/activate/") { act2.lock().unwrap().push(id.to_owned()); write_http(&mut st, 200, "text/plain", "", b"Target activated"); }
                else { write_http(&mut st, 404, "text/plain", "", b"not found"); }
            }
        }
    });
    (http_port, activated)
}

#[test]
fn one_time_secret_drop_saves_and_burns_token() {
    std::env::set_var("YOHAKU_SECRET_BACKEND", "file");
    let dir = TempDir::new("yh-hoff");
    let session = start(&dir, "secret", Some("store_api_key"), None, 30, true).unwrap();
    let base = session.url.rsplit_once('/').unwrap().0;
    assert_eq!(http_fast().get(format!("{base}/_health")).send().unwrap().text().unwrap(), "ok");
    assert!(http_fast().get(&session.url).send().unwrap().text().unwrap().contains("YOHAKU_SECRET_STORE_API_KEY"));
    assert_eq!(http_fast().post(&session.url).json(&json!({"value": "BurnAfterReading#1"})).send().unwrap().status(), 200);
    assert_eq!(session.wait(), "saved");
    assert_eq!(secrets::resolve_all(&dir).get("STORE_API_KEY").map(String::as_str), Some("BurnAfterReading#1"));
}

#[test]
fn browser_handoff_filters_and_switches_tabs_and_dispatches_drag_wheel_key() {
    let (ws_port, cdp_cmds) = spawn_mock_ws(|m, _| match m {
        "Page.getLayoutMetrics" => json!({"result": {"cssVisualViewport": {"pageX": 0.0, "pageY": 40.0, "clientWidth": 1000.0, "clientHeight": 700.0}}}),
        "Page.captureScreenshot" => json!({"result": {"data": base64::engine::general_purpose::STANDARD.encode([0xff, 0xd8, 0xff, 0xd9])}}),
        _ => json!({"result": {}}),
    });
    let (http_port, activated) = spawn_mock_cdp_http(json!([
        {"id": "tab_terms", "type": "page", "title": "Kageha Docs", "url": "https://kageha.ca/docs", "webSocketDebuggerUrl": format!("ws://127.0.0.1:{ws_port}/t1")},
        {"id": "tab_signup", "type": "page", "title": "Bare & Fair Signup", "url": "https://bareandfair.ca/signup", "webSocketDebuggerUrl": format!("ws://127.0.0.1:{ws_port}/t2")}
    ]));

    let dir = TempDir::new("yh-bhoff");
    let session = start(&dir, "browser", Some("signup"), Some(&format!("http://127.0.0.1:{http_port}")), 30, true).unwrap();
    assert_eq!(activated.lock().unwrap().as_slice(), &["tab_signup"]);

    let tabs: Value = http_fast().get(format!("{}/tabs", session.url)).send().unwrap().json().unwrap();
    assert_eq!(tabs["active"], "tab_signup");
    assert_eq!(tabs["tabs"].as_array().unwrap().len(), 2);

    let frame = http_fast().get(format!("{}/frame", session.url)).send().unwrap();
    assert_eq!(frame.headers().get("content-type").unwrap(), "image/jpeg");
    assert_eq!(frame.headers().get("x-viewport-w").unwrap(), "1000");
    assert_eq!(frame.headers().get("x-viewport-h").unwrap(), "700");
    assert_eq!(frame.bytes().unwrap().as_ref(), &[0xff, 0xd8, 0xff, 0xd9]);

    for ev in [
        json!({"kind": "resize", "w": 1440, "h": 820, "mobile": false}),
        json!({"kind": "down", "x": 120, "y": 240}),
        json!({"kind": "move", "x": 200, "y": 240, "buttons": 1}),
        json!({"kind": "up", "x": 200, "y": 240}),
        json!({"kind": "wheel", "x": 200, "y": 240, "dx": 0, "dy": 320}),
        json!({"kind": "key", "key": "Enter"}),
    ] {
        assert_eq!(http_fast().post(format!("{}/input", session.url)).json(&ev).send().unwrap().status(), 200);
    }
    assert_eq!(http_fast().post(format!("{}/tab", session.url)).json(&json!({"id": "tab_terms"})).send().unwrap().status(), 200);
    assert_eq!(activated.lock().unwrap().last().map(String::as_str), Some("tab_terms"));
    assert_eq!(http_fast().post(format!("{}/done", session.url)).json(&json!({})).send().unwrap().status(), 200);
    assert_eq!(session.wait(), "done");

    let logged = cdp_cmds.lock().unwrap();
    assert!(logged.iter().any(|c| c["method"] == "Page.bringToFront"));
    assert!(logged.iter().any(|c| c["method"] == "Emulation.setFocusEmulationEnabled" && c["params"]["enabled"] == true));
    assert!(logged.iter().any(|c| c["method"] == "Emulation.setFocusEmulationEnabled" && c["params"]["enabled"] == false));
    assert!(logged.iter().any(|c| c["method"] == "Page.captureScreenshot" && c["params"]["clip"]["scale"] == 1 && c["params"]["clip"]["y"] == 40.0));
    assert!(logged.iter().any(|c| c["method"] == "Input.dispatchMouseEvent" && c["params"]["type"] == "mousePressed" && c["params"]["buttons"] == 1));
    assert!(logged.iter().any(|c| c["method"] == "Input.dispatchMouseEvent" && c["params"]["type"] == "mouseWheel" && c["params"]["deltaY"] == 320.0));
    assert!(logged.iter().any(|c| c["method"] == "Emulation.setDeviceMetricsOverride" && c["params"]["width"] == 1440));
    assert!(logged.iter().any(|c| c["method"] == "Emulation.clearDeviceMetricsOverride"));
    assert!(logged.iter().any(|c| c["method"] == "Input.dispatchKeyEvent" && c["params"]["key"] == "Enter" && c["params"]["windowsVirtualKeyCode"] == 13));
}

#[test]
fn browser_handoff_intercepts_select_without_mouse_press_and_rejects_hung_renderer() {
    let (ws_port, cdp_cmds) = spawn_mock_ws(|m, req| match m {
        "Page.getLayoutMetrics" => json!({"result": {"cssVisualViewport": {"pageX": 0.0, "pageY": 0.0, "clientWidth": 800.0, "clientHeight": 600.0}}}),
        "Runtime.evaluate" if req["params"]["expression"].as_str().is_some_and(|e| e.contains("elementFromPoint")) => {
            json!({"result": {"result": {"value": {"selected": 0, "options": [{"i": 0, "l": "VISA", "d": false}, {"i": 1, "l": "MasterCard", "d": false}]}}}})
        }
        "Runtime.evaluate" if req["params"]["expression"].as_str().is_some_and(|e| e.contains("window.__yhSel")) => {
            let ok = req["params"]["expression"].as_str().is_some_and(|e| e.ends_with("(1)"));
            json!({"result": {"result": {"value": ok}}})
        }
        _ => json!({"result": {}}),
    });
    let (hung_ws_port, _) = spawn_mock_ws(|m, _| {
        if m == "Page.getLayoutMetrics" { json!({"error": {"code": -32000, "message": "renderer hung"}}) } else { json!({"result": {}}) }
    });
    let (http_port, _) = spawn_mock_cdp_http(json!([
        {"id": "tab_ok", "type": "page", "title": "Checkout", "url": "https://pay.example/checkout", "webSocketDebuggerUrl": format!("ws://127.0.0.1:{ws_port}/ok")},
        {"id": "tab_hung", "type": "page", "title": "Frozen", "url": "https://pay.example/frozen", "webSocketDebuggerUrl": format!("ws://127.0.0.1:{hung_ws_port}/hung")}
    ]));

    let dir = TempDir::new("yh-bsel");
    let err = start(&dir, "browser", Some("frozen"), Some(&format!("http://127.0.0.1:{http_port}")), 30, true).err().unwrap();
    assert!(format!("{err:#}").contains("unresponsive"), "unexpected error: {err:#}");

    let session = start(&dir, "browser", Some("checkout"), Some(&format!("http://127.0.0.1:{http_port}")), 30, true).unwrap();
    let res: Value = http_fast().post(format!("{}/input", session.url)).json(&json!({"kind": "down", "x": 150, "y": 200})).send().unwrap().json().unwrap();
    assert_eq!(res["ok"], true);
    assert_eq!(res["select"]["options"][1]["l"], "MasterCard");

    let apply: Value = http_fast().post(format!("{}/input", session.url)).json(&json!({"kind": "select", "index": 1})).send().unwrap().json().unwrap();
    assert_eq!(apply["ok"], true);
    let bad_sel = http_fast().post(format!("{}/input", session.url)).json(&json!({"kind": "select", "index": 99})).send().unwrap();
    assert_eq!(bad_sel.status(), 502);
    let bad_body: Value = bad_sel.json().unwrap();
    assert_eq!(bad_body["ok"], false);
    assert_eq!(bad_body["delivery_uncertain"], true);
    let wrong_tab = http_fast().post(format!("{}/input", session.url)).json(&json!({"kind": "text", "text": "x", "target_id": "tab_other"})).send().unwrap();
    assert_eq!(wrong_tab.status(), 409);
    assert_eq!(http_fast().post(format!("{}/done", session.url)).json(&json!({})).send().unwrap().status(), 200);
    assert_eq!(session.wait(), "done");

    let logged = cdp_cmds.lock().unwrap();
    assert!(!logged.iter().any(|c| c["method"] == "Input.dispatchMouseEvent" && c["params"]["type"] == "mousePressed"));
    assert!(logged.iter().any(|c| c["method"] == "Page.enable"));
    assert!(logged.iter().any(|c| c["method"] == "Page.addScriptToEvaluateOnNewDocument" && c["params"]["source"].as_str().is_some_and(|s| s.contains("__yhSelGuard"))));
    assert!(logged.iter().any(|c| c["method"] == "Runtime.evaluate" && c["params"]["expression"].as_str().is_some_and(|e| e.contains("window.__yhSel") && e.contains("s.blur()") && e.contains("(1)"))));
}

#[test]
fn browser_handoff_auto_dismisses_js_dialogs_and_exposes_alert_header() {
    let ws_l = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let ws_port = ws_l.local_addr().unwrap().port();
    let handled: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let h2 = handled.clone();
    thread::spawn(move || {
        for stream in ws_l.incoming().flatten() {
            let h2 = h2.clone();
            thread::spawn(move || {
                let Ok(mut ws) = tungstenite::accept(stream) else { return };
                let mut sent_dialog = false;
                while let Ok(Message::Text(txt)) = ws.read() {
                    let req: Value = serde_json::from_str(&txt).unwrap_or(Value::Null);
                    let id = req["id"].as_u64().unwrap_or(0);
                    let m = req["method"].as_str().unwrap_or("");
                    if m == "Page.handleJavaScriptDialog" {
                        h2.lock().unwrap().push(req["params"].clone());
                        let _ = ws.send(Message::Text(json!({"id": id, "result": {}}).to_string().into()));
                        continue;
                    }
                    if m == "Page.captureScreenshot" && !sent_dialog {
                        sent_dialog = true;
                        let _ = ws.send(Message::Text(json!({"method": "Page.javascriptDialogOpening", "params": {"type": "alert", "message": "Invalid card\nnumber"}}).to_string().into()));
                    }
                    let mut reply = match m {
                        "Page.getLayoutMetrics" => json!({"result": {"cssVisualViewport": {"pageX": 0.0, "pageY": 0.0, "clientWidth": 800.0, "clientHeight": 600.0}}}),
                        "Page.captureScreenshot" => json!({"result": {"data": base64::engine::general_purpose::STANDARD.encode([0xff, 0xd8, 0xff, 0xd9])}}),
                        _ => json!({"result": {}}),
                    };
                    reply["id"] = json!(id);
                    let _ = ws.send(Message::Text(reply.to_string().into()));
                }
            });
        }
    });
    let (http_port, _) = spawn_mock_cdp_http(json!([
        {"id": "tab_pay", "type": "page", "title": "Checkout", "url": "https://pay.example/checkout", "webSocketDebuggerUrl": format!("ws://127.0.0.1:{ws_port}/pay")}
    ]));
    let dir = TempDir::new("yh-balert");
    let session = start(&dir, "browser", Some("checkout"), Some(&format!("http://127.0.0.1:{http_port}")), 30, true).unwrap();
    let frame = http_fast().get(format!("{}/frame", session.url)).send().unwrap();
    assert_eq!(frame.status(), 200);
    assert_eq!(frame.headers().get("x-alert").unwrap(), "Invalid card number");
    assert_eq!(handled.lock().unwrap().as_slice(), &[json!({"accept": true})]);
    assert_eq!(http_fast().post(format!("{}/done", session.url)).json(&json!({})).send().unwrap().status(), 200);
    assert_eq!(session.wait(), "done");
}

#[test]
fn handoff_hub_fires_done_hook_on_completion() {
    std::env::set_var("YOHAKU_SECRET_BACKEND", "file");
    let dir = TempDir::new("yh-hub");
    let hub = Arc::new(HandoffHub::new(dir.to_path_buf()));
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    *hub.exposure.lock().unwrap() = Some(Exposure { base_url: format!("http://127.0.0.1:{port}"), tailscale_port: None, cloudflared: None });
    let (tokens, st) = (hub.tokens.clone(), Arc::new(dir.to_path_buf()));
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let (t, s) = (tokens.clone(), st.clone());
            thread::spawn(move || { let _ = serve_one_http(stream, &t, &s); });
        }
    });

    let (tx, rx) = mpsc::channel::<String>();
    let hook: DoneHook = Arc::new(move |o| { let _ = tx.send(o.to_owned()); });
    let (url, _) = hub.register("secret", Some("demo_pw"), None, 30, Some(hook)).unwrap().unwrap();
    assert_eq!(http_fast().post(&url).json(&json!({"value": "s3cr3t"})).send().unwrap().status(), 200);
    // Second POST must be rejected because token burned atomically.
    assert_eq!(http_fast().post(&url).json(&json!({"value": "other"})).send().unwrap().status(), 404);
    assert_eq!(rx.recv_timeout(Duration::from_secs(3)).unwrap(), "saved");
    assert_eq!(secrets::resolve_all(&dir).get("DEMO_PW").map(String::as_str), Some("s3cr3t"));
}

#[test]
fn one_time_ask_handoff_records_choice_and_burns_token() {
    let dir = TempDir::new("yh-ask");
    let tricky = "Ship \"v0.5\" <script>".to_owned();
    let session = start_ask(&dir, "Publish release?", vec![tricky.clone(), "Hold".into()], 30, true).unwrap();
    let page = http_fast().get(&session.url).send().unwrap().text().unwrap();
    assert!(page.contains("Publish release?") && page.contains("data-idx=\"0\"") && !page.contains("onclick=") && !page.contains("<script>\""));
    assert_eq!(http_fast().post(&session.url).json(&json!({"choice": "Invalid"})).send().unwrap().status(), 400);
    assert_eq!(http_fast().post(&session.url).json(&json!({"choice": tricky})).send().unwrap().status(), 200);
    assert_eq!(session.wait(), tricky);
}
