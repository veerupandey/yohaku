use crate::{
    chrome_cdp, secrets,
    session::{env_str, http_fast},
};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs, UdpSocket},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{atomic::{AtomicBool, Ordering}, mpsc, Arc, Mutex},
    thread,
    time::{Duration, Instant},
};
use tungstenite::{connect, Message};

type SharedCdp = Arc<Mutex<CdpTab>>;

struct TokenEntry {
    mode: String,
    secret_name: Option<String>,
    cdp: Option<SharedCdp>,
    expires_at: Instant,
}

pub struct HandoffSession {
    pub url: String,
    pub mode: String,
    pub expires_in_s: u64,
    handle: Option<thread::JoinHandle<String>>,
}

impl HandoffSession {
    pub fn wait(mut self) -> String {
        self.handle.take().and_then(|h| h.join().ok()).unwrap_or_else(|| "stopped".into())
    }
}

/// Reusable daemon-hosted handoff server backed by one warm tunnel (Tailscale / cloudflared).
/// Unknown paths return 404; only active 256-bit one-time tokens are served and burned on use.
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
        let (tokens, state_dir) = (self.tokens.clone(), Arc::new(self.state_dir.clone()));
        let _ = thread::Builder::new().name("yohaku-handoff-hub".into()).spawn(move || {
            for stream in listener.incoming().flatten() {
                let (t, s) = (tokens.clone(), state_dir.clone());
                thread::spawn(move || { let _ = serve_one_http(stream, &t, &s); });
            }
        });
        let exp_slot = self.exposure.clone();
        let _ = thread::Builder::new().name("yohaku-tunnel-warm".into()).spawn(move || loop {
            let needs_start = exp_slot.lock().unwrap().as_mut().is_none_or(|e| !e.is_alive());
            if needs_start {
                let exp = expose_url(port, false);
                if !exp.base_url.starts_with("http://127.0.0.1") {
                    eprintln!("  handoff tunnel ready: {}", exp.base_url);
                    *exp_slot.lock().unwrap() = Some(exp);
                } else {
                    thread::sleep(Duration::from_secs(30));
                    continue;
                }
            }
            thread::sleep(Duration::from_secs(10));
        });
    }

    pub fn register(&self, mode: &str, target_name: Option<&str>, cdp_http: Option<&str>, ttl_s: u64) -> Result<Option<(String, u64)>> {
        let base_url = {
            let mut g = self.exposure.lock().unwrap();
            if g.as_mut().is_some_and(Exposure::is_alive) { g.as_ref().unwrap().base_url.clone() }
            else { *g = None; return Ok(None); }
        };
        let (secret_name, cdp) = prepare_target(&self.state_dir, mode, target_name, cdp_http)?;
        let ttl_s = ttl_s.clamp(30, 1800);
        let token = format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
        let now = Instant::now();
        let mut map = self.tokens.lock().unwrap();
        map.retain(|_, v| v.expires_at > now);
        map.insert(token.clone(), TokenEntry { mode: mode.to_owned(), secret_name, cdp, expires_at: now + Duration::from_secs(ttl_s) });
        Ok(Some((format!("{}/{token}", base_url.trim_end_matches('/')), ttl_s)))
    }
}

/// Standalone 1-time handoff session (used when daemon warm tunnel is unavailable or `--local-only`).
pub fn start(state_dir: &Path, mode: &str, target_name: Option<&str>, cdp_http: Option<&str>, ttl_s: u64, local_only: bool) -> Result<HandoffSession> {
    let (secret_name, cdp) = prepare_target(state_dir, mode, target_name, cdp_http)?;
    let ttl_s = ttl_s.clamp(30, 1800);
    let token = format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let port = listener.local_addr()?.port();
    listener.set_nonblocking(true)?;

    let tokens = Arc::new(Mutex::new(HashMap::from([(
        token.clone(),
        TokenEntry { mode: mode.to_owned(), secret_name, cdp, expires_at: Instant::now() + Duration::from_secs(ttl_s) },
    )])));
    let (stop, outcome, exp_slot) = (Arc::new(AtomicBool::new(false)), Arc::new(Mutex::new(None::<String>)), Arc::new(Mutex::new(None::<Exposure>)));
    let (stop_c, out_c, exp_c, toks_c, state_c) = (stop.clone(), outcome.clone(), exp_slot.clone(), tokens.clone(), Arc::new(state_dir.to_path_buf()));

    let handle = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(ttl_s);
        while !stop_c.load(Ordering::Relaxed) && Instant::now() < deadline {
            match listener.accept() {
                Ok((stream, _)) => {
                    let (t, s, st, out) = (toks_c.clone(), state_c.clone(), stop_c.clone(), out_c.clone());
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
        exp_c.lock().unwrap().take();
        out_c.lock().unwrap().clone().unwrap_or_else(|| "expired".into())
    });

    let exposure = expose_url(port, local_only);
    let url = format!("{}/{token}", exposure.base_url.trim_end_matches('/'));
    *exp_slot.lock().unwrap() = Some(exposure);
    Ok(HandoffSession { url, mode: mode.to_owned(), expires_in_s: ttl_s, handle: Some(handle) })
}

fn prepare_target(state_dir: &Path, mode: &str, target_name: Option<&str>, cdp_http: Option<&str>) -> Result<(Option<String>, Option<SharedCdp>)> {
    if mode != "secret" && mode != "browser" { bail!("handoff mode must be 'secret' or 'browser'"); }
    let secret = if mode == "secret" { Some(secrets::normalize_name(target_name.context("secret mode requires a secret name")?)?) } else { None };
    let cdp = if mode == "browser" {
        let base = cdp_http.map(str::to_owned).or_else(|| chrome_cdp::discover(Some(state_dir), None, None).map(|ep| ep.http_url)).unwrap_or_else(|| "http://127.0.0.1:9222".into());
        Some(Arc::new(Mutex::new(CdpTab::connect(&base)?)))
    } else { None };
    Ok((secret, cdp))
}

fn serve_one_http(mut stream: TcpStream, tokens: &Mutex<HashMap<String, TokenEntry>>, state_dir: &Path) -> Option<String> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let (method, path, body) = read_http_request(&mut stream).ok()?;
    if method == "GET" && path == "/_health" { write_http(&mut stream, 200, "text/plain", b"ok"); return None; }
    let token = path.trim_start_matches('/').split('/').next().unwrap_or("");
    let entry = {
        let mut map = tokens.lock().unwrap();
        let now = Instant::now();
        map.retain(|_, v| v.expires_at > now);
        map.get(token).map(|e| (e.mode.clone(), e.secret_name.clone(), e.cdp.clone()))
    };
    let Some((mode, secret_name, cdp)) = entry else {
        write_http(&mut stream, 404, "text/plain", b"Expired or invalid link.");
        return None;
    };
    let sub = path.strip_prefix(&format!("/{token}")).unwrap_or("");
    let done = match (mode.as_str(), method.as_str(), sub) {
        ("secret", "GET", "") => {
            write_http(&mut stream, 200, "text/html; charset=utf-8", secret_page_html(secret_name.as_deref()?, token).as_bytes());
            None
        }
        ("secret", "POST", "") => {
            let val = serde_json::from_slice::<Value>(&body).ok()?["value"].as_str().unwrap_or("").to_owned();
            if val.trim().is_empty() { write_http(&mut stream, 400, "text/plain", b"Missing secret value"); None }
            else {
                match secrets::set(state_dir, secret_name.as_deref()?, &val) {
                    Ok(_) => { write_http(&mut stream, 200, "application/json", br#"{"ok":true}"#); Some("saved".into()) }
                    Err(e) => { write_http(&mut stream, 500, "text/plain", format!("{e:#}").as_bytes()); None }
                }
            }
        }
        ("browser", "GET", "") => {
            let title = cdp.as_ref()?.lock().map(|t| t.title.clone()).unwrap_or_else(|_| "Chrome".into());
            write_http(&mut stream, 200, "text/html; charset=utf-8", browser_page_html(token, &title).as_bytes());
            None
        }
        ("browser", "GET", "/frame") => {
            if let Some((w, h, jpeg)) = cdp.as_ref()?.lock().ok().and_then(|mut t| t.screenshot().ok()) {
                write_http(&mut stream, 200, "application/json", json!({"w": w, "h": h, "jpeg": jpeg}).to_string().as_bytes());
            } else {
                write_http(&mut stream, 500, "text/plain", b"CDP frame error");
            }
            None
        }
        ("browser", "POST", "/input") => {
            if let (Ok(ev), Ok(mut t)) = (serde_json::from_slice::<Value>(&body), cdp.as_ref()?.lock()) { let _ = t.dispatch_input(&ev); }
            write_http(&mut stream, 200, "application/json", br#"{"ok":true}"#);
            None
        }
        ("browser", "POST", "/done") => { write_http(&mut stream, 200, "application/json", br#"{"ok":true}"#); Some("done".into()) }
        _ => { write_http(&mut stream, 404, "text/plain", b"Not found"); None }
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
        if let Some((k, v)) = line.trim().split_once(':') {
            if k.eq_ignore_ascii_case("content-length") { cl = v.trim().parse().unwrap_or(0).min(64 * 1024); }
        }
    }
    let mut body = vec![0u8; cl];
    if cl > 0 { reader.read_exact(&mut body)?; }
    Ok((method, path, body))
}

fn write_http(stream: &mut TcpStream, status: u16, content_type: &str, body: &[u8]) {
    let reason = match status { 200 => "OK", 400 => "Bad Request", 404 => "Not Found", _ => "Error" };
    let _ = stream.write_all(format!("HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n", body.len()).as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

struct Exposure { base_url: String, tailscale_port: Option<u16>, cloudflared: Option<Child> }

impl Exposure {
    fn is_alive(&mut self) -> bool { self.cloudflared.as_mut().is_none_or(|c| c.try_wait().ok().flatten().is_none()) }
}

impl Drop for Exposure {
    fn drop(&mut self) {
        if let Some(p) = self.tailscale_port { let _ = Command::new("tailscale").args(["serve", &format!("--https={p}"), "off"]).stdout(Stdio::null()).stderr(Stdio::null()).status(); }
        if let Some(mut c) = self.cloudflared.take() { let _ = c.kill(); let _ = c.wait(); }
    }
}

fn expose_url(port: u16, local_only: bool) -> Exposure {
    let local = format!("http://127.0.0.1:{port}");
    if local_only { return Exposure { base_url: local, tailscale_port: None, cloudflared: None }; }
    if let Some(public) = env_str("YOHAKU_PUBLIC_URL") {
        return Exposure { base_url: public.trim_end_matches('/').to_owned(), tailscale_port: None, cloudflared: None };
    }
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
            // Keep draining stderr until cloudflared exits so it never dies with SIGPIPE.
            thread::spawn(move || {
                let (mut got_url, mut got_reg) = (false, false);
                for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                    if !got_url { if let Some(u) = extract_trycloudflare(&line) { let _ = url_tx.send(u); got_url = true; } }
                    if !got_reg && line.contains("Registered tunnel connection") { let _ = reg_tx.send(()); got_reg = true; }
                }
            });
            if let Ok(url) = url_rx.recv_timeout(Duration::from_secs(12)) {
                let _ = reg_rx.recv_timeout(Duration::from_secs(8));
                if wait_trycloudflare_ready(&url, &mut child, Duration::from_secs(60)) {
                    return Exposure { base_url: url, tailscale_port: None, cloudflared: Some(child) };
                }
            }
        }
        let _ = child.kill();
        let _ = child.wait();
    }
    Exposure { base_url: local, tailscale_port: None, cloudflared: None }
}

fn wait_trycloudflare_ready(base_url: &str, child: &mut Child, max_wait: Duration) -> bool {
    let host = base_url.strip_prefix("https://").unwrap_or(base_url).split('/').next().unwrap_or("");
    let deadline = Instant::now() + max_wait;
    let mut dns_ready = false;
    while Instant::now() < deadline {
        if child.try_wait().ok().flatten().is_some() { return false; }
        if dns_authoritative_has_a("kevin.ns.cloudflare.com", host) { dns_ready = true; break; }
        thread::sleep(Duration::from_millis(800));
    }
    if !dns_ready { return child.try_wait().ok().flatten().is_none(); }
    let health_url = format!("{}/_health", base_url.trim_end_matches('/'));
    for _ in 0..8 {
        if child.try_wait().ok().flatten().is_some() { return false; }
        if http_fast().get(&health_url).send().ok().is_some_and(|r| r.status().is_success() && r.text().is_ok_and(|t| t.trim() == "ok")) {
            return true;
        }
        thread::sleep(Duration::from_millis(500));
    }
    child.try_wait().ok().flatten().is_none()
}

fn dns_authoritative_has_a(ns: &str, host: &str) -> bool {
    let Some(target) = (ns, 53).to_socket_addrs().ok().and_then(|mut a| a.find(SocketAddr::is_ipv4))
        .or_else(|| (ns, 53).to_socket_addrs().ok()?.next()) else { return false };
    let Ok(sock) = UdpSocket::bind(if target.is_ipv6() { "[::]:0" } else { "0.0.0.0:0" }) else { return false };
    let _ = sock.set_read_timeout(Some(Duration::from_secs(2)));
    let mut pkt = vec![0x12, 0x34, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
    for label in host.trim_end_matches('.').split('.') {
        if label.is_empty() || label.len() > 63 { return false; }
        pkt.push(label.len() as u8);
        pkt.extend_from_slice(label.as_bytes());
    }
    pkt.extend_from_slice(&[0x00, 0x00, 0x01, 0x00, 0x01]);
    if sock.send_to(&pkt, target).is_err() { return false; }
    let mut resp = [0u8; 512];
    sock.recv(&mut resp).ok().is_some_and(|n| n >= 12 && resp[0] == 0x12 && resp[1] == 0x34 && (resp[3] & 0x0f) == 0 && u16::from_be_bytes([resp[6], resp[7]]) > 0)
}

fn extract_trycloudflare(line: &str) -> Option<String> {
    let rest = &line[line.find("https://")?..];
    let end = rest.find(|c: char| c.is_whitespace() || matches!(c, '|' | '"' | '\'')).unwrap_or(rest.len());
    let candidate = &rest[..end];
    candidate.contains(".trycloudflare.com").then(|| candidate.trim_end_matches('/').to_owned())
}

struct CdpTab { ws: tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<TcpStream>>, seq: u64, title: String }

impl CdpTab {
    fn connect(http_base: &str) -> Result<Self> {
        let pages: Vec<Value> = http_fast().get(format!("{}/json/list", http_base.trim_end_matches('/'))).send().context("query Chrome CDP /json/list")?.json()?;
        let is_page = |p: &&Value| p["type"].as_str() == Some("page") && p["webSocketDebuggerUrl"].is_string();
        let page = pages.iter().find(|p| is_page(p) && p["url"].as_str().is_some_and(|u| u.starts_with("http://") || u.starts_with("https://")))
            .or_else(|| pages.iter().find(is_page)).or_else(|| pages.first()).context("no debuggable Chrome tab found")?;
        let (ws, _) = connect(page["webSocketDebuggerUrl"].as_str().context("missing webSocketDebuggerUrl")?).context("connect CDP WebSocket")?;
        Ok(Self { ws, seq: 0, title: page["title"].as_str().unwrap_or("Chrome Tab").to_owned() })
    }

    fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.seq += 1;
        let id = self.seq;
        self.ws.send(Message::Text(json!({"id": id, "method": method, "params": params}).to_string().into()))?;
        loop {
            match self.ws.read()? {
                Message::Text(txt) => {
                    let msg: Value = serde_json::from_str(&txt)?;
                    if msg["id"].as_u64() == Some(id) {
                        if !msg["error"].is_null() { bail!("CDP error: {}", msg["error"]); }
                        return Ok(msg["result"].clone());
                    }
                }
                Message::Ping(p) => { let _ = self.ws.send(Message::Pong(p)); }
                Message::Close(_) => bail!("CDP WebSocket closed"),
                _ => {}
            }
        }
    }

    fn screenshot(&mut self) -> Result<(f64, f64, String)> {
        let m = self.call("Page.getLayoutMetrics", json!({}))?;
        let shot = self.call("Page.captureScreenshot", json!({"format": "jpeg", "quality": 65}))?;
        Ok((m["cssVisualViewport"]["clientWidth"].as_f64().unwrap_or(1280.0), m["cssVisualViewport"]["clientHeight"].as_f64().unwrap_or(800.0), shot["data"].as_str().unwrap_or("").to_owned()))
    }

    fn dispatch_input(&mut self, ev: &Value) -> Result<()> {
        match ev["kind"].as_str() {
            Some("click") => for t in ["mousePressed", "mouseReleased"] {
                self.call("Input.dispatchMouseEvent", json!({"type": t, "x": ev["x"].as_f64().unwrap_or(0.0), "y": ev["y"].as_f64().unwrap_or(0.0), "button": "left", "clickCount": 1}))?;
            },
            Some("text") => if let Some(t) = ev["text"].as_str() { self.call("Input.insertText", json!({"text": t}))?; },
            Some("key") => if let Some(k) = ev["key"].as_str() {
                for t in ["keyDown", "keyUp"] { self.call("Input.dispatchKeyEvent", json!({"type": t, "key": k}))?; }
            },
            _ => {}
        }
        Ok(())
    }
}

fn secret_page_html(name: &str, token: &str) -> String {
    format!(
        r#"<!doctype html><html><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>Yohaku Secret Handoff</title><style>body{{font-family:-apple-system,system-ui,sans-serif;background:#0f1115;color:#eef1f6;display:flex;align-items:center;justify-content:center;min-height:100vh;margin:0;padding:16px}}.card{{background:#181c24;border:1px solid #2a3040;border-radius:14px;padding:24px;width:100%;max-width:400px;box-sizing:border-box}}h2{{margin:0 0 8px;font-size:18px}}p{{margin:0 0 18px;color:#9aa4b5;font-size:14px}}code{{background:#232938;padding:2px 6px;border-radius:6px;color:#8cc8ff}}input,button{{width:100%;box-sizing:border-box;padding:12px;border-radius:10px;font-size:16px}}input{{border:1px solid #353d52;background:#0f1218;color:#fff;margin-bottom:14px}}button{{border:0;background:#3b82f6;color:#fff;font-weight:600;cursor:pointer}}#msg{{margin-top:14px;font-size:14px;color:#6ee7b7}}</style></head><body><div class="card"><h2>One-Time Secret Drop</h2><p>Value for <code>YOHAKU_SECRET_{name}</code> (saves locally, never touches Telegram/LLM).</p><form id="f"><input id="v" type="password" autocomplete="off" placeholder="Secret value" required autofocus><button type="submit">Save &amp; Burn Link</button></form><div id="msg"></div></div><script>f.onsubmit=async e=>{{e.preventDefault();f.querySelector('button').disabled=true;const r=await fetch('/{token}',{{method:'POST',headers:{{'Content-Type':'application/json'}},body:JSON.stringify({{value:v.value}})}});v.value='';msg.textContent=r.ok?'Saved. Link burned.':'Failed to save.';}};</script></body></html>"#
    )
}

fn browser_page_html(token: &str, title: &str) -> String {
    let safe: String = title.chars().filter(|c| !matches!(c, '<' | '>' | '&' | '"')).collect();
    format!(
        r#"<!doctype html><html><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>Yohaku Live Browser Handoff</title><style>body{{font-family:-apple-system,system-ui,sans-serif;background:#0f1115;color:#eef1f6;margin:0;padding:12px;display:flex;flex-direction:column;gap:10px;align-items:center}}.bar{{display:flex;gap:8px;width:100%;max-width:960px;flex-wrap:wrap;align-items:center}}input{{flex:1;min-width:160px;padding:10px;border-radius:8px;border:1px solid #353d52;background:#181c24;color:#fff;font-size:15px}}button{{padding:10px 14px;border:0;border-radius:8px;background:#3b82f6;color:#fff;font-weight:600;cursor:pointer}}button.done{{background:#10b981}}button.sec{{background:#2b3245}}#view{{width:100%;max-width:960px;border:1px solid #2a3040;border-radius:10px;cursor:crosshair;background:#000}}</style></head><body><div class="bar"><strong>{safe}</strong><input id="txt" type="text" placeholder="Type text and press Send" autocomplete="off"><button onclick="sendText()">Send</button><button class="sec" onclick="sendKey('Enter')">Enter</button><button class="sec" onclick="sendKey('Backspace')">⌫</button><button class="done" onclick="finish()">Done — Hand Back</button></div><img id="view" alt="Live browser view" /><script>let meta={{w:1280,h:800}};const post=(p,b)=>fetch('/{token}'+p,{{method:'POST',headers:{{'Content-Type':'application/json'}},body:JSON.stringify(b)}});async function refresh(){{try{{const r=await fetch('/{token}/frame');if(!r.ok)return;const d=await r.json();meta={{w:d.w,h:d.h}};view.src='data:image/jpeg;base64,'+d.jpeg;}}catch{{}}}}setInterval(refresh,700);refresh();view.onclick=async e=>{{const rc=view.getBoundingClientRect();await post('/input',{{kind:'click',x:Math.round(((e.clientX-rc.left)/rc.width)*meta.w),y:Math.round(((e.clientY-rc.top)/rc.height)*meta.h)}});setTimeout(refresh,250);}};async function sendText(){{if(!txt.value)return;const t=txt.value;txt.value='';await post('/input',{{kind:'text',text:t}});setTimeout(refresh,250);}}async function sendKey(key){{await post('/input',{{kind:'key',key}});setTimeout(refresh,250);}}async function finish(){{await post('/done',{{}});document.body.innerHTML='<h2 style="margin-top:40px;color:#6ee7b7">Handed back to Yohaku. You can close this tab.</h2>';}}</script></body></html>"#
    )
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
}
