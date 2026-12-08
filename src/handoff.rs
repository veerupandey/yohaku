use crate::{chrome_cdp, secrets, session::{env_str, http_fast}};
use anyhow::{bail, Context, Result};
use base64::Engine;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{atomic::{AtomicBool, Ordering}, mpsc, Arc, Mutex},
    thread,
    time::{Duration, Instant},
};
use tungstenite::{connect, Message};

type SharedCdp = Arc<Mutex<CdpTab>>;
struct TokenEntry { mode: String, secret_name: Option<String>, cdp: Option<SharedCdp>, expires_at: Instant }
pub struct HandoffSession { pub url: String, pub mode: String, pub expires_in_s: u64, handle: Option<thread::JoinHandle<String>> }
impl HandoffSession { pub fn wait(mut self) -> String { self.handle.take().and_then(|h| h.join().ok()).unwrap_or_else(|| "stopped".into()) } }

pub struct HandoffHub {
    state_dir: PathBuf,
    tokens: Arc<Mutex<HashMap<String, TokenEntry>>>,
    exposure: Arc<Mutex<Option<Exposure>>>,
}

impl HandoffHub {
    pub fn new(state_dir: PathBuf) -> Self {
        Self { state_dir, tokens: Arc::new(Mutex::new(HashMap::new())), exposure: Arc::new(Mutex::new(None)) }
    }

    pub fn start_background(self: &Arc<Self>) {
        let Ok(listener) = TcpListener::bind(("127.0.0.1", 0)) else { return };
        let Ok(port) = listener.local_addr().map(|a| a.port()) else { return };
        let (tokens, state_dir, exp_slot) = (self.tokens.clone(), Arc::new(self.state_dir.clone()), self.exposure.clone());
        let _ = thread::Builder::new().name("yohaku-handoff-hub".into()).spawn(move || {
            for stream in listener.incoming().flatten() {
                let (t, s) = (tokens.clone(), state_dir.clone());
                thread::spawn(move || { let _ = serve_one_http(stream, &t, &s); });
            }
        });
        let _ = thread::Builder::new().name("yohaku-tunnel-warm".into()).spawn(move || loop {
            if exp_slot.lock().unwrap().as_mut().is_none_or(|e| !e.is_alive()) {
                let exp = expose_url(port, false);
                if !exp.base_url.starts_with("http://127.0.0.1") {
                    eprintln!("  handoff tunnel ready: {}", exp.base_url);
                    *exp_slot.lock().unwrap() = Some(exp);
                } else { thread::sleep(Duration::from_secs(30)); continue; }
            }
            thread::sleep(Duration::from_secs(10));
        });
    }

    pub fn register(&self, mode: &str, target_name: Option<&str>, cdp_http: Option<&str>, ttl_s: u64) -> Result<Option<(String, u64)>> {
        let base_url = {
            let mut g = self.exposure.lock().unwrap();
            if g.as_mut().is_some_and(Exposure::is_alive) { g.as_ref().unwrap().base_url.clone() } else { *g = None; return Ok(None); }
        };
        let (token, ttl_s, entry) = new_token_entry(&self.state_dir, mode, target_name, cdp_http, ttl_s)?;
        let mut map = self.tokens.lock().unwrap();
        map.retain(|_, v| v.expires_at > Instant::now());
        map.insert(token.clone(), entry);
        Ok(Some((format!("{}/{token}", base_url.trim_end_matches('/')), ttl_s)))
    }
}

pub fn start(state_dir: &Path, mode: &str, target_name: Option<&str>, cdp_http: Option<&str>, ttl_s: u64, local_only: bool) -> Result<HandoffSession> {
    let (token, ttl_s, entry) = new_token_entry(state_dir, mode, target_name, cdp_http, ttl_s)?;
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let port = listener.local_addr()?.port();
    listener.set_nonblocking(true)?;
    let tokens = Arc::new(Mutex::new(HashMap::from([(token.clone(), entry)])));
    let (stop, outcome, exp_slot) = (Arc::new(AtomicBool::new(false)), Arc::new(Mutex::new(None::<String>)), Arc::new(Mutex::new(None::<Exposure>)));
    let (sc, oc, ec, tc, stc) = (stop.clone(), outcome.clone(), exp_slot.clone(), tokens.clone(), Arc::new(state_dir.to_path_buf()));
    let handle = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(ttl_s);
        while !sc.load(Ordering::Relaxed) && Instant::now() < deadline {
            match listener.accept() {
                Ok((stream, _)) => {
                    let (t, s, st, out) = (tc.clone(), stc.clone(), sc.clone(), oc.clone());
                    thread::spawn(move || {
                        let _ = stream.set_nonblocking(false);
                        if let Some(done) = serve_one_http(stream, &t, &s) {
                            let mut g = out.lock().unwrap();
                            if g.is_none() { *g = Some(done); }
                            st.store(true, Ordering::Relaxed);
                        }
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(30)),
                Err(_) => break,
            }
        }
        ec.lock().unwrap().take();
        oc.lock().unwrap().clone().unwrap_or_else(|| "expired".into())
    });
    let exposure = expose_url(port, local_only);
    let url = format!("{}/{token}", exposure.base_url.trim_end_matches('/'));
    *exp_slot.lock().unwrap() = Some(exposure);
    Ok(HandoffSession { url, mode: mode.to_owned(), expires_in_s: ttl_s, handle: Some(handle) })
}

fn new_token_entry(state_dir: &Path, mode: &str, target_name: Option<&str>, cdp_http: Option<&str>, ttl_s: u64) -> Result<(String, u64, TokenEntry)> {
    if mode != "secret" && mode != "browser" { bail!("handoff mode must be 'secret' or 'browser'"); }
    let secret_name = (mode == "secret").then(|| secrets::normalize_name(target_name.context("secret mode requires a secret name")?)).transpose()?;
    let cdp = (mode == "browser").then(|| -> Result<_> {
        let base = cdp_http.map(str::to_owned).or_else(|| chrome_cdp::discover(Some(state_dir), None, None).map(|ep| ep.http_url)).unwrap_or_else(|| "http://127.0.0.1:9222".into());
        Ok(Arc::new(Mutex::new(CdpTab::connect(&base, target_name)?)))
    }).transpose()?;
    let (ttl_s, token) = (ttl_s.clamp(30, 1800), format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple()));
    Ok((token, ttl_s, TokenEntry { mode: mode.to_owned(), secret_name, cdp, expires_at: Instant::now() + Duration::from_secs(ttl_s) }))
}

fn serve_one_http(mut stream: TcpStream, tokens: &Mutex<HashMap<String, TokenEntry>>, state_dir: &Path) -> Option<String> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let (method, path, body) = read_http_request(&mut stream).ok()?;
    if method == "GET" && path == "/_health" { write_http(&mut stream, 200, "text/plain", "", b"ok"); return None; }
    let token = path.trim_start_matches('/').split('/').next().unwrap_or("");
    let entry = {
        let mut map = tokens.lock().unwrap();
        let now = Instant::now();
        map.retain(|_, v| v.expires_at > now);
        map.get(token).map(|e| (e.mode.clone(), e.secret_name.clone(), e.cdp.clone()))
    };
    let Some((mode, secret_name, cdp)) = entry else { write_http(&mut stream, 404, "text/plain", "", b"Expired or invalid link."); return None; };
    let sub = path.strip_prefix(&format!("/{token}")).unwrap_or("");
    let done = match (mode.as_str(), method.as_str(), sub) {
        ("secret", "GET", "") => { write_http(&mut stream, 200, "text/html; charset=utf-8", "", secret_page_html(secret_name.as_deref()?, token).as_bytes()); None }
        ("secret", "POST", "") => {
            let val = serde_json::from_slice::<Value>(&body).ok()?["value"].as_str().unwrap_or("").to_owned();
            if val.trim().is_empty() { write_http(&mut stream, 400, "text/plain", "", b"Missing secret value"); None }
            else {
                match secrets::set(state_dir, secret_name.as_deref()?, &val) {
                    Ok(_) => { write_http(&mut stream, 200, "application/json", "", br#"{"ok":true}"#); Some("saved".into()) }
                    Err(e) => { write_http(&mut stream, 500, "text/plain", "", format!("{e:#}").as_bytes()); None }
                }
            }
        }
        ("browser", "GET", "") => { write_http(&mut stream, 200, "text/html; charset=utf-8", "", browser_page_html(token).as_bytes()); None }
        ("browser", "GET", "/frame") => match cdp.as_ref()?.lock().ok().and_then(|mut t| t.screenshot().ok()) {
            Some((w, h, jpeg)) => { write_http(&mut stream, 200, "image/jpeg", &format!("X-Viewport-W: {w}\r\nX-Viewport-H: {h}\r\n"), &jpeg); None }
            None => { write_http(&mut stream, 500, "text/plain", "", b"CDP frame error"); None }
        },
        ("browser", "GET", "/tabs") => { write_http(&mut stream, 200, "application/json", "", cdp.as_ref()?.lock().ok().and_then(|t| t.tabs_json().ok()).unwrap_or_else(|| json!({"active": "", "tabs": []})).to_string().as_bytes()); None }
        ("browser", "POST", "/tab") => {
            let ok = serde_json::from_slice::<Value>(&body).ok().and_then(|v| v["id"].as_str().map(str::to_owned)).and_then(|id| cdp.as_ref()?.lock().ok().map(|mut t| t.connect_tab(Some(&id)).is_ok())).unwrap_or(false);
            write_http(&mut stream, if ok { 200 } else { 500 }, "application/json", "", if ok { br#"{"ok":true}"# } else { br#"{"ok":false}"# }); None
        }
        ("browser", "POST", "/input") => {
            if let (Ok(ev), Ok(mut t)) = (serde_json::from_slice::<Value>(&body), cdp.as_ref()?.lock()) { let _ = t.dispatch_input(&ev); }
            write_http(&mut stream, 200, "application/json", "", br#"{"ok":true}"#); None
        }
        ("browser", "POST", "/done") => {
            if let Ok(mut t) = cdp.as_ref()?.lock() { let _ = t.call("Emulation.clearDeviceMetricsOverride", json!({})); }
            write_http(&mut stream, 200, "application/json", "", br#"{"ok":true}"#); Some("done".into())
        }
        _ => { write_http(&mut stream, 404, "text/plain", "", b"Not found"); None }
    };
    if done.is_some() { tokens.lock().unwrap().remove(token); }
    done
}

fn read_http_request(stream: &mut TcpStream) -> Result<(String, String, Vec<u8>)> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let mut parts = line.split_whitespace();
    let (method, path) = (parts.next().unwrap_or("").to_owned(), parts.next().unwrap_or("").split('?').next().unwrap_or("").to_owned());
    let mut cl = 0usize;
    loop {
        line.clear();
        reader.read_line(&mut line)?;
        if line.trim().is_empty() { break; }
        if let Some((k, v)) = line.trim().split_once(':') { if k.eq_ignore_ascii_case("content-length") { cl = v.trim().parse().unwrap_or(0).min(64 * 1024); } }
    }
    let mut body = vec![0u8; cl];
    if cl > 0 { reader.read_exact(&mut body)?; }
    Ok((method, path, body))
}

fn write_http(stream: &mut TcpStream, status: u16, ct: &str, extra: &str, body: &[u8]) {
    let reason = match status { 200 => "OK", 400 => "Bad Request", 404 => "Not Found", _ => "Error" };
    let _ = stream.write_all(format!("HTTP/1.1 {status} {reason}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\n{extra}Cache-Control: no-store\r\nConnection: close\r\n\r\n", body.len()).as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

struct Exposure { base_url: String, tailscale_port: Option<u16>, cloudflared: Option<Child> }
impl Exposure { fn is_alive(&mut self) -> bool { self.cloudflared.as_mut().is_none_or(|c| c.try_wait().ok().flatten().is_none()) } }
impl Drop for Exposure {
    fn drop(&mut self) {
        if let Some(p) = self.tailscale_port { let _ = Command::new("tailscale").args(["serve", &format!("--https={p}"), "off"]).stdout(Stdio::null()).stderr(Stdio::null()).status(); }
        if let Some(mut c) = self.cloudflared.take() { let _ = c.kill(); let _ = c.wait(); }
    }
}

fn expose_url(port: u16, local_only: bool) -> Exposure {
    let local = format!("http://127.0.0.1:{port}");
    if local_only { return Exposure { base_url: local, tailscale_port: None, cloudflared: None }; }
    if let Some(public) = env_str("YOHAKU_PUBLIC_URL") { return Exposure { base_url: public.trim_end_matches('/').to_owned(), tailscale_port: None, cloudflared: None }; }
    if let Some(out) = Command::new("tailscale").args(["status", "--json"]).output().ok().filter(|o| o.status.success()) {
        if let Ok(val) = serde_json::from_slice::<Value>(&out.stdout) {
            let dns = val["Self"]["DNSName"].as_str().map(|s| s.trim_end_matches('.')).unwrap_or("");
            if val["BackendState"].as_str() == Some("Running") && !dns.is_empty()
                && Command::new("tailscale").args(["serve", "--bg", "--https=8443", &local]).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
            {
                return Exposure { base_url: format!("https://{dns}:8443"), tailscale_port: Some(8443), cloudflared: None };
            }
        }
    }
    if let Ok(mut child) = Command::new("cloudflared").args(["tunnel", "--no-autoupdate", "--url", &local]).stdout(Stdio::null()).stderr(Stdio::piped()).spawn() {
        if let Some(stderr) = child.stderr.take() {
            let ((url_tx, url_rx), (reg_tx, reg_rx)) = (mpsc::channel(), mpsc::channel());
            thread::spawn(move || {
                let (mut got_url, mut got_reg) = (false, false);
                for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                    if !got_url { if let Some(u) = extract_trycloudflare(&line) { let _ = url_tx.send(u); got_url = true; } }
                    if !got_reg && line.contains("Registered tunnel connection") { let _ = reg_tx.send(()); got_reg = true; }
                }
            });
            if let Ok(url) = url_rx.recv_timeout(Duration::from_secs(12)) {
                let _ = reg_rx.recv_timeout(Duration::from_secs(8));
                let (health, deadline) = (format!("{}/_health", url.trim_end_matches('/')), Instant::now() + Duration::from_secs(30));
                while Instant::now() < deadline {
                    if child.try_wait().ok().flatten().is_some() { break; }
                    if http_fast().get(&health).send().ok().is_some_and(|r| r.status().is_success() && r.text().is_ok_and(|t| t.trim() == "ok")) {
                        return Exposure { base_url: url, tailscale_port: None, cloudflared: Some(child) };
                    }
                    thread::sleep(Duration::from_millis(600));
                }
                if child.try_wait().ok().flatten().is_none() { return Exposure { base_url: url, tailscale_port: None, cloudflared: Some(child) }; }
            }
        }
        let _ = child.kill(); let _ = child.wait();
    }
    Exposure { base_url: local, tailscale_port: None, cloudflared: None }
}

fn extract_trycloudflare(line: &str) -> Option<String> {
    let rest = &line[line.find("https://")?..];
    let candidate = &rest[..rest.find(|c: char| c.is_whitespace() || matches!(c, '|' | '"' | '\'')).unwrap_or(rest.len())];
    candidate.contains(".trycloudflare.com").then(|| candidate.trim_end_matches('/').to_owned())
}

struct CdpTab { http_base: String, target_id: String, ws: tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<TcpStream>>, seq: u64 }

impl CdpTab {
    fn list_pages(base: &str) -> Result<Vec<Value>> {
        let pages: Vec<Value> = http_fast().get(format!("{base}/json/list")).send().context("query Chrome CDP /json/list")?.json()?;
        Ok(pages.into_iter().filter(|p| p["type"].as_str() == Some("page") && p["webSocketDebuggerUrl"].is_string()).collect())
    }

    fn connect(http_base: &str, filter: Option<&str>) -> Result<Self> {
        let (base, pages) = (http_base.trim_end_matches('/'), Self::list_pages(http_base.trim_end_matches('/'))?);
        let q = filter.map(str::trim).filter(|s| !s.is_empty()).map(str::to_ascii_lowercase);
        let page = q.as_deref().and_then(|f| pages.iter().find(|p| p["id"].as_str().is_some_and(|s| s.eq_ignore_ascii_case(f)) || p["url"].as_str().is_some_and(|s| s.to_ascii_lowercase().contains(f)) || p["title"].as_str().is_some_and(|s| s.to_ascii_lowercase().contains(f))))
            .or_else(|| pages.iter().find(|p| p["url"].as_str().is_some_and(|u| u.starts_with("http")))).or_else(|| pages.first()).context("no debuggable Chrome tab found")?;
        let target_id = page["id"].as_str().unwrap_or("").to_owned();
        if !target_id.is_empty() { let _ = http_fast().get(format!("{base}/json/activate/{target_id}")).send(); }
        let (mut ws, _) = connect(page["webSocketDebuggerUrl"].as_str().context("missing webSocketDebuggerUrl")?).context("connect CDP WebSocket")?;
        if let tungstenite::stream::MaybeTlsStream::Plain(s) = ws.get_mut() { let _ = s.set_read_timeout(Some(Duration::from_secs(4))); }
        let mut tab = Self { http_base: base.to_owned(), target_id, ws, seq: 0 };
        let _ = tab.call("Page.bringToFront", json!({}));
        Ok(tab)
    }

    fn connect_tab(&mut self, filter: Option<&str>) -> Result<()> { *self = Self::connect(&self.http_base, filter)?; Ok(()) }
    fn with_retry<T>(&mut self, f: impl Fn(&mut Self) -> Result<T>) -> Result<T> {
        f(self).or_else(|_| { self.connect_tab(Some(&self.target_id.clone())).or_else(|_| self.connect_tab(None))?; f(self) })
    }

    fn tabs_json(&self) -> Result<Value> {
        let tabs: Vec<Value> = Self::list_pages(&self.http_base)?.into_iter().map(|p| json!({"id": p["id"], "title": p["title"].as_str().filter(|s| !s.is_empty()).or(p["url"].as_str()).unwrap_or("Tab"), "url": p["url"]})).collect();
        Ok(json!({"active": self.target_id, "tabs": tabs}))
    }

    fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.seq += 1;
        let id = self.seq;
        self.ws.send(Message::Text(json!({"id": id, "method": method, "params": params}).to_string().into()))?;
        loop {
            match self.ws.read()? {
                Message::Text(txt) => {
                    let msg: Value = serde_json::from_str(&txt)?;
                    if msg["id"].as_u64() == Some(id) { if !msg["error"].is_null() { bail!("CDP error: {}", msg["error"]); } return Ok(msg["result"].clone()); }
                }
                Message::Ping(p) => { let _ = self.ws.send(Message::Pong(p)); }
                Message::Close(_) => bail!("CDP WebSocket closed"),
                _ => {}
            }
        }
    }

    fn screenshot(&mut self) -> Result<(f64, f64, Vec<u8>)> {
        self.with_retry(|s| {
            let m = s.call("Page.getLayoutMetrics", json!({}))?;
            let vv = &m["cssVisualViewport"];
            let w = vv["clientWidth"].as_f64().filter(|&v| v > 0.0).or_else(|| m["cssLayoutViewport"]["clientWidth"].as_f64()).unwrap_or(1280.0);
            let h = vv["clientHeight"].as_f64().filter(|&v| v > 0.0).or_else(|| m["cssLayoutViewport"]["clientHeight"].as_f64()).unwrap_or(800.0);
            let shot = s.call("Page.captureScreenshot", json!({"format": "jpeg", "quality": 70, "fromSurface": true, "clip": {"x": vv["pageX"].as_f64().unwrap_or(0.0), "y": vv["pageY"].as_f64().unwrap_or(0.0), "width": w, "height": h, "scale": 1}}))?;
            Ok((w, h, base64::engine::general_purpose::STANDARD.decode(shot["data"].as_str().unwrap_or("")).context("decode CDP screenshot")?))
        })
    }

    fn dispatch_input(&mut self, ev: &Value) -> Result<()> {
        self.with_retry(|s| {
            let (x, y) = (ev["x"].as_f64().unwrap_or(0.0), ev["y"].as_f64().unwrap_or(0.0));
            let m = |s: &mut Self, p: Value| s.call("Input.dispatchMouseEvent", p).map(|_| ());
            match ev["kind"].as_str() {
                Some("click" | "down") => {
                    m(s, json!({"type": "mouseMoved", "x": x, "y": y, "buttons": 0}))?;
                    m(s, json!({"type": "mousePressed", "x": x, "y": y, "button": "left", "buttons": 1, "clickCount": 1}))?;
                    if ev["kind"].as_str() == Some("click") { m(s, json!({"type": "mouseReleased", "x": x, "y": y, "button": "left", "buttons": 0, "clickCount": 1}))?; }
                }
                Some("move") => m(s, json!({"type": "mouseMoved", "x": x, "y": y, "buttons": ev["buttons"].as_i64().unwrap_or(0)}))?,
                Some("up") => m(s, json!({"type": "mouseReleased", "x": x, "y": y, "button": "left", "buttons": 0, "clickCount": 1}))?,
                Some("wheel") => m(s, json!({"type": "mouseWheel", "x": x, "y": y, "deltaX": ev["dx"].as_f64().unwrap_or(0.0), "deltaY": ev["dy"].as_f64().unwrap_or(0.0)}))?,
                Some("resize") => {
                    let (w, h) = (ev["w"].as_i64().unwrap_or(1280).clamp(320, 1600), ev["h"].as_i64().unwrap_or(800).clamp(320, 1200));
                    s.call("Emulation.setDeviceMetricsOverride", json!({"width": w, "height": h, "deviceScaleFactor": 1, "mobile": ev["mobile"].as_bool().unwrap_or(false)}))?;
                }
                Some("text") => if let Some(t) = ev["text"].as_str() { s.call("Input.insertText", json!({"text": t}))?; },
                Some("key") => if let Some(k) = ev["key"].as_str() {
                    let vk = match k { "Backspace" => 8, "Tab" => 9, "Enter" => 13, "Escape" => 27, "PageUp" => 33, "PageDown" => 34, "End" => 35, "Home" => 36, "ArrowLeft" => 37, "ArrowUp" => 38, "ArrowRight" => 39, "ArrowDown" => 40, "Delete" => 46, _ => 0 };
                    for t in ["keyDown", "keyUp"] {
                        let mut p = json!({"type": t, "key": k, "windowsVirtualKeyCode": vk, "nativeVirtualKeyCode": vk});
                        if t == "keyDown" && k == "Enter" { p["text"] = json!("\r"); }
                        s.call("Input.dispatchKeyEvent", p)?;
                    }
                },
                _ => {}
            }
            Ok(())
        })
    }
}

fn secret_page_html(name: &str, token: &str) -> String {
    format!(r#"<!doctype html><html><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>Yohaku Secret Handoff</title><style>body{{font-family:-apple-system,system-ui,sans-serif;background:#0f1115;color:#eef1f6;display:flex;align-items:center;justify-content:center;min-height:100vh;margin:0;padding:16px}}.card{{background:#181c24;border:1px solid #2a3040;border-radius:14px;padding:24px;width:100%;max-width:400px;box-sizing:border-box}}h2{{margin:0 0 8px;font-size:18px}}p{{margin:0 0 18px;color:#9aa4b5;font-size:14px}}code{{background:#232938;padding:2px 6px;border-radius:6px;color:#8cc8ff}}input,button{{width:100%;box-sizing:border-box;padding:12px;border-radius:10px;font-size:16px}}input{{border:1px solid #353d52;background:#0f1218;color:#fff;margin-bottom:14px}}button{{border:0;background:#3b82f6;color:#fff;font-weight:600;cursor:pointer}}#msg{{margin-top:14px;font-size:14px;color:#6ee7b7}}</style></head><body><div class="card"><h2>One-Time Secret Drop</h2><p>Value for <code>YOHAKU_SECRET_{name}</code> (saves locally, never touches Telegram/LLM).</p><form id="f"><input id="v" type="password" autocomplete="off" placeholder="Secret value" required autofocus><button type="submit">Save &amp; Burn Link</button></form><div id="msg"></div></div><script>f.onsubmit=async e=>{{e.preventDefault();f.querySelector('button').disabled=true;const r=await fetch('/{token}',{{method:'POST',headers:{{'Content-Type':'application/json'}},body:JSON.stringify({{value:v.value}})}});v.value='';msg.textContent=r.ok?'Saved. Link burned.':'Failed to save.';}};</script></body></html>"#)
}

fn browser_page_html(token: &str) -> String {
    format!(r#"<!doctype html><html><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1,maximum-scale=1"><title>Yohaku Live Browser Handoff</title><style>*{{box-sizing:border-box}}html,body{{height:100%;margin:0;overflow:hidden;background:#0f1115;color:#eef1f6;font-family:-apple-system,system-ui,sans-serif;overscroll-behavior:none}}body{{display:flex;flex-direction:column;padding:6px;gap:6px}}.bar{{display:flex;gap:6px;width:100%;flex-wrap:wrap;align-items:center;flex:none}}select,input{{padding:7px 10px;border-radius:8px;border:1px solid #353d52;background:#181c24;color:#fff;font-size:14px}}#tabs{{max-width:260px}}#txt{{flex:1;min-width:120px}}button{{padding:7px 11px;border:0;border-radius:8px;background:#3b82f6;color:#fff;font-weight:600;cursor:pointer;font-size:14px}}button.done{{background:#10b981}}button.sec{{background:#2b3245}}button.on{{background:#f59e0b;color:#111}}#stage{{flex:1;min-height:0;width:100%;display:flex;align-items:center;justify-content:center;overflow:hidden}}#view{{width:100%;height:100%;border:1px solid #2a3040;border-radius:8px;cursor:crosshair;background:#000;touch-action:none;user-select:none;-webkit-user-select:none;outline:none;display:block}}.dot{{position:fixed;width:18px;height:18px;margin:-9px 0 0 -9px;border:2px solid #38bdf8;border-radius:50%;pointer-events:none;animation:p .35s ease-out forwards}}@keyframes p{{to{{transform:scale(2.2);opacity:0}}}}</style></head><body><div class="bar"><select id="tabs" title="Switch tab"></select><input id="txt" type="text" placeholder="Type text (or click page)" autocomplete="off"><button onclick="sendText()">Send</button><button class="sec" onclick="sendKey('Enter')">↵</button><button class="sec" onclick="sendKey('Backspace')">⌫</button><button class="sec" id="dragBtn" onclick="toggleDrag()" title="Toggle touch drag for slider CAPTCHAs">Drag</button><button class="sec" onclick="toggleFs()" title="Fullscreen">⛶</button><button class="done" onclick="finish()">Done — Hand Back</button></div><div id="stage"><img id="view" draggable="false" tabindex="0" alt="Live browser view" /></div><script>const tok='{token}';let meta={{w:1280,h:800}},alive=true,busy=false,tm=null,prev=null,down=false,drag=false,ts=null,lm=0,wdx=0,wdy=0,wpt=null,wt=null,rt=null,q=Promise.resolve();const post=(p,b)=>fetch('/'+tok+p,{{method:'POST',headers:{{'Content-Type':'application/json'}},body:JSON.stringify(b)}});const send=b=>q=q.then(()=>post('/input',b)).catch(()=>{{}});const pt=e=>{{const r=view.getBoundingClientRect();return{{x:Math.max(0,Math.min(meta.w,Math.round(((e.clientX-r.left)/r.width)*meta.w))),y:Math.max(0,Math.min(meta.h,Math.round(((e.clientY-r.top)/r.height)*meta.h)))}};}};const ring=(x,y)=>{{const d=document.createElement('div');d.className='dot';d.style.left=x+'px';d.style.top=y+'px';document.body.appendChild(d);setTimeout(()=>d.remove(),360);}};async function refresh(){{if(!alive||busy)return;busy=true;clearTimeout(tm);try{{const r=await fetch('/'+tok+'/frame');if(r.ok){{meta.w=+r.headers.get('X-Viewport-W')||meta.w;meta.h=+r.headers.get('X-Viewport-H')||meta.h;const u=URL.createObjectURL(await r.blob());view.src=u;if(prev)URL.revokeObjectURL(prev);prev=u;}}}}catch{{}}busy=false;if(alive)tm=setTimeout(refresh,350);}}const kick=(ms=100)=>{{clearTimeout(tm);if(alive)tm=setTimeout(refresh,ms);}};function fit(){{const r=stage.getBoundingClientRect();if(r.width<100||r.height<100)return;const sc=Math.min(1,1440/Math.max(r.width,r.height));const w=Math.max(320,Math.round(r.width*sc)),h=Math.max(320,Math.round(r.height*sc));send({{kind:'resize',w,h,mobile:r.width<600}}).then(()=>kick(60));}}window.addEventListener('resize',()=>{{clearTimeout(rt);rt=setTimeout(fit,150);}});function toggleFs(){{document.fullscreenElement?document.exitFullscreen():document.documentElement.requestFullscreen?.();}}async function loadTabs(){{if(document.activeElement===tabs)return;try{{const r=await fetch('/'+tok+'/tabs');if(!r.ok)return;const d=await r.json();tabs.innerHTML='';for(const t of d.tabs){{const o=document.createElement('option');o.value=t.id;o.textContent=(t.title||t.url||'Tab').slice(0,48);if(t.id===d.active)o.selected=true;tabs.appendChild(o);}}}}catch{{}}}}tabs.onchange=async()=>{{await q;await post('/tab',{{id:tabs.value}});tabs.blur();fit();}};view.addEventListener('pointerdown',e=>{{e.preventDefault();view.focus();try{{view.setPointerCapture(e.pointerId);}}catch{{}}ring(e.clientX,e.clientY);const p=pt(e);if(e.pointerType==='touch'&&!drag){{ts={{cx:e.clientX,cy:e.clientY,lx:e.clientX,ly:e.clientY,moved:false,p}};}}else{{down=true;send({{kind:'down',x:p.x,y:p.y}});}}}});view.addEventListener('pointermove',e=>{{const now=Date.now();if(now-lm<55)return;lm=now;if(ts){{if(Math.hypot(e.clientX-ts.cx,e.clientY-ts.cy)>=10){{ts.moved=true;const dx=ts.lx-e.clientX,dy=ts.ly-e.clientY;ts.lx=e.clientX;ts.ly=e.clientY;send({{kind:'wheel',x:ts.p.x,y:ts.p.y,dx:Math.round(dx*2),dy:Math.round(dy*2)}}).then(()=>kick(80));}}}}else if(down){{const p=pt(e);send({{kind:'move',x:p.x,y:p.y,buttons:1}}).then(()=>kick(80));}}}});const endPtr=e=>{{if(ts){{const c=ts;ts=null;if(!c.moved)send({{kind:'click',x:c.p.x,y:c.p.y}}).then(()=>kick(100));else kick(100);}}else if(down){{down=false;const p=pt(e);send({{kind:'up',x:p.x,y:p.y}}).then(()=>kick(100));}}}};view.addEventListener('pointerup',endPtr);view.addEventListener('pointercancel',endPtr);view.addEventListener('wheel',e=>{{e.preventDefault();wdx+=e.deltaX;wdy+=e.deltaY;wpt=pt(e);if(!wt)wt=setTimeout(()=>{{const d={{kind:'wheel',x:wpt.x,y:wpt.y,dx:Math.round(wdx),dy:Math.round(wdy)}};wdx=wdy=0;wt=null;send(d).then(()=>kick(80));}},50);}},{{passive:false}});view.addEventListener('keydown',e=>{{if(e.metaKey||e.ctrlKey)return;if(e.key.length===1){{e.preventDefault();send({{kind:'text',text:e.key}}).then(()=>kick(90));}}else if(['Enter','Backspace','Tab','Escape','ArrowUp','ArrowDown','ArrowLeft','ArrowRight','PageUp','PageDown','Delete','Home','End'].includes(e.key)){{e.preventDefault();send({{kind:'key',key:e.key}}).then(()=>kick(90));}}}});view.addEventListener('paste',e=>{{const t=e.clipboardData?.getData('text');if(t){{e.preventDefault();send({{kind:'text',text:t}}).then(()=>kick(90));}}}});function toggleDrag(){{drag=!drag;dragBtn.classList.toggle('on',drag);}}function sendText(){{if(!txt.value)return;const t=txt.value;txt.value='';send({{kind:'text',text:t}}).then(()=>kick(100));}}function sendKey(key){{send({{kind:'key',key}}).then(()=>kick(100));}}async function finish(){{alive=false;clearTimeout(tm);await q;await post('/done',{{}});document.body.innerHTML='<h2 style="margin-top:40px;color:#6ee7b7">Handed back to Yohaku. You can close this tab.</h2>';}}loadTabs();fit();setInterval(()=>alive&&loadTabs(),5000);</script></body></html>"#)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_time_secret_drop_saves_and_burns_token() {
        std::env::set_var("YOHAKU_SECRET_BACKEND", "file");
        let dir = std::env::temp_dir().join(format!("yh-hoff-{}", uuid::Uuid::new_v4().simple()));
        let session = start(&dir, "secret", Some("workday_pass"), None, 30, true).unwrap();
        let base = session.url.rsplit_once('/').unwrap().0;
        assert_eq!(http_fast().get(format!("{base}/_health")).send().unwrap().text().unwrap(), "ok");
        assert!(http_fast().get(&session.url).send().unwrap().text().unwrap().contains("YOHAKU_SECRET_WORKDAY_PASS"));
        assert_eq!(http_fast().post(&session.url).json(&json!({"value": "BurnAfterReading#1"})).send().unwrap().status(), 200);
        assert_eq!(session.wait(), "saved");
        assert_eq!(secrets::resolve_all(&dir).get("WORKDAY_PASS").map(String::as_str), Some("BurnAfterReading#1"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn browser_handoff_filters_and_switches_tabs_and_dispatches_drag_wheel_key() {
        let ws_l = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let ws_port = ws_l.local_addr().unwrap().port();
        let cdp_cmds: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let cmds2 = cdp_cmds.clone();
        thread::spawn(move || {
            for stream in ws_l.incoming().flatten() {
                let cmds = cmds2.clone();
                thread::spawn(move || {
                    let Ok(mut ws) = tungstenite::accept(stream) else { return };
                    while let Ok(Message::Text(txt)) = ws.read() {
                        let req: Value = serde_json::from_str(&txt).unwrap_or(Value::Null);
                        let id = req["id"].as_u64().unwrap_or(0);
                        let m = req["method"].as_str().unwrap_or("");
                        cmds.lock().unwrap().push(req.clone());
                        let res = match m {
                            "Page.getLayoutMetrics" => json!({"cssVisualViewport": {"pageX": 0.0, "pageY": 40.0, "clientWidth": 1000.0, "clientHeight": 700.0}}),
                            "Page.captureScreenshot" => json!({"data": base64::engine::general_purpose::STANDARD.encode([0xff, 0xd8, 0xff, 0xd9])}),
                            _ => json!({}),
                        };
                        let _ = ws.send(Message::Text(json!({"id": id, "result": res}).to_string().into()));
                    }
                });
            }
        });

        let http_l = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let http_port = http_l.local_addr().unwrap().port();
        let activated: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let act2 = activated.clone();
        thread::spawn(move || {
            let tabs = json!([
                {"id": "tab_terms", "type": "page", "title": "Dayforce Terms", "url": "https://dayforce.com/terms", "webSocketDebuggerUrl": format!("ws://127.0.0.1:{ws_port}/t1")},
                {"id": "tab_signup", "type": "page", "title": "Create Account", "url": "https://dayforce.com/signup", "webSocketDebuggerUrl": format!("ws://127.0.0.1:{ws_port}/t2")}
            ]);
            for mut st in http_l.incoming().flatten() {
                if let Ok((_, path, _)) = read_http_request(&mut st) {
                    if path == "/json/list" { write_http(&mut st, 200, "application/json", "", tabs.to_string().as_bytes()); }
                    else if let Some(id) = path.strip_prefix("/json/activate/") { act2.lock().unwrap().push(id.to_owned()); write_http(&mut st, 200, "text/plain", "", b"Target activated"); }
                    else { write_http(&mut st, 404, "text/plain", "", b"not found"); }
                }
            }
        });

        let dir = std::env::temp_dir().join(format!("yh-bhoff-{}", uuid::Uuid::new_v4().simple()));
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
        assert!(logged.iter().any(|c| c["method"] == "Page.captureScreenshot" && c["params"]["clip"]["scale"] == 1 && c["params"]["clip"]["y"] == 40.0));
        assert!(logged.iter().any(|c| c["method"] == "Input.dispatchMouseEvent" && c["params"]["type"] == "mousePressed" && c["params"]["buttons"] == 1));
        assert!(logged.iter().any(|c| c["method"] == "Input.dispatchMouseEvent" && c["params"]["type"] == "mouseWheel" && c["params"]["deltaY"] == 320.0));
        assert!(logged.iter().any(|c| c["method"] == "Emulation.setDeviceMetricsOverride" && c["params"]["width"] == 1440));
        assert!(logged.iter().any(|c| c["method"] == "Emulation.clearDeviceMetricsOverride"));
        assert!(logged.iter().any(|c| c["method"] == "Input.dispatchKeyEvent" && c["params"]["key"] == "Enter" && c["params"]["windowsVirtualKeyCode"] == 13));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
