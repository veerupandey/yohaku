use crate::{chrome_cdp, secrets};
use anyhow::{bail, Context, Result};
use reqwest::blocking::Client;
use serde_json::{json, Value};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::Path,
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};
use tungstenite::{connect, Message};

pub struct HandoffSession {
    pub url: String,
    pub mode: String,
    pub expires_in_s: u64,
    handle: Option<thread::JoinHandle<String>>,
    stop: Arc<AtomicBool>,
    port: u16,
}

impl HandoffSession {
    pub fn wait(mut self) -> String {
        self.handle
            .take()
            .and_then(|h| h.join().ok())
            .unwrap_or_else(|| "stopped".into())
    }

    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

pub fn start(
    state_dir: &Path,
    mode: &str,
    target_name: Option<&str>,
    cdp_http: Option<&str>,
    ttl_s: u64,
    local_only: bool,
) -> Result<HandoffSession> {
    if mode != "secret" && mode != "browser" {
        bail!("handoff mode must be 'secret' or 'browser'");
    }
    let secret_name = if mode == "secret" {
        let raw = target_name.context("secret mode requires a secret name")?;
        Some(secrets::normalize_name(raw)?)
    } else {
        None
    };

    let cdp_ws = if mode == "browser" {
        let base = cdp_http
            .map(str::to_owned)
            .or_else(|| {
                chrome_cdp::discover(Some(state_dir), None, None).map(|ep| ep.http_url)
            })
            .unwrap_or_else(|| "http://127.0.0.1:9222".into());
        Some(Arc::new(Mutex::new(CdpTab::connect(&base)?)))
    } else {
        None
    };

    let token = format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let port = listener.local_addr()?.port();
    listener.set_nonblocking(true)?;

    let exposure = expose_url(port, local_only);
    let url = format!("{}/{token}", exposure.base_url.trim_end_matches('/'));
    let ttl_s = ttl_s.clamp(30, 1800);
    let stop = Arc::new(AtomicBool::new(false));
    let stop_clone = stop.clone();
    let state_clone = state_dir.to_path_buf();
    let mode_owned = mode.to_owned();
    let token_clone = token.clone();

    let handle = thread::spawn(move || {
        let _guard = exposure;
        let deadline = Instant::now() + Duration::from_secs(ttl_s);
        let mut outcome = "expired".to_owned();
        while !stop_clone.load(Ordering::Relaxed) && Instant::now() < deadline {
            match listener.accept() {
                Ok((stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                    if let Some(done) = handle_http(
                        stream,
                        &token_clone,
                        &mode_owned,
                        secret_name.as_deref(),
                        cdp_ws.as_ref(),
                        &state_clone,
                    ) {
                        outcome = done;
                        stop_clone.store(true, Ordering::Relaxed);
                        break;
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(50));
                }
                Err(_) => break,
            }
        }
        outcome
    });

    Ok(HandoffSession {
        url,
        mode: mode.to_owned(),
        expires_in_s: ttl_s,
        handle: Some(handle),
        stop,
        port,
    })
}

fn handle_http(
    mut stream: TcpStream,
    token: &str,
    mode: &str,
    secret_name: Option<&str>,
    cdp: Option<&Arc<Mutex<CdpTab>>>,
    state_dir: &Path,
) -> Option<String> {
    let (method, path, body) = read_http_request(&mut stream).ok()?;
    let prefix = format!("/{token}");
    if !path.starts_with(&prefix) {
        write_http(&mut stream, 404, "text/plain", b"Expired or invalid link.");
        return None;
    }

    if mode == "secret" {
        let name = secret_name?;
        if method == "GET" && path == prefix {
            let html = secret_page_html(name, token);
            write_http(&mut stream, 200, "text/html; charset=utf-8", html.as_bytes());
            return None;
        }
        if method == "POST" && path == prefix {
            let parsed: Value = serde_json::from_slice(&body).ok()?;
            let val = parsed["value"].as_str().unwrap_or("");
            if val.trim().is_empty() {
                write_http(&mut stream, 400, "text/plain", b"Missing secret value");
                return None;
            }
            match secrets::set(state_dir, name, val) {
                Ok(_) => {
                    write_http(&mut stream, 200, "application/json", br#"{"ok":true}"#);
                    return Some("saved".into());
                }
                Err(err) => {
                    write_http(&mut stream, 500, "text/plain", format!("{err:#}").as_bytes());
                    return None;
                }
            }
        }
    } else if mode == "browser" {
        let tab = cdp?;
        if method == "GET" && path == prefix {
            let title = tab.lock().map(|t| t.title.clone()).unwrap_or_else(|_| "Chrome".into());
            let html = browser_page_html(token, &title);
            write_http(&mut stream, 200, "text/html; charset=utf-8", html.as_bytes());
            return None;
        }
        if method == "GET" && path == format!("{prefix}/frame") {
            let res = tab.lock().ok().and_then(|mut t| t.screenshot().ok());
            if let Some((w, h, jpeg)) = res {
                let payload = json!({"w": w, "h": h, "jpeg": jpeg}).to_string();
                write_http(&mut stream, 200, "application/json", payload.as_bytes());
            } else {
                write_http(&mut stream, 500, "text/plain", b"CDP frame error");
            }
            return None;
        }
        if method == "POST" && path == format!("{prefix}/input") {
            if let Ok(ev) = serde_json::from_slice::<Value>(&body) {
                if let Ok(mut t) = tab.lock() {
                    let _ = t.dispatch_input(&ev);
                }
            }
            write_http(&mut stream, 200, "application/json", br#"{"ok":true}"#);
            return None;
        }
        if method == "POST" && path == format!("{prefix}/done") {
            write_http(&mut stream, 200, "application/json", br#"{"ok":true}"#);
            return Some("done".into());
        }
    }

    write_http(&mut stream, 404, "text/plain", b"Not found");
    None
}

fn read_http_request(stream: &mut TcpStream) -> Result<(String, String, Vec<u8>)> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut req_line = String::new();
    reader.read_line(&mut req_line)?;
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_owned();
    let path = parts
        .next()
        .unwrap_or("")
        .split('?')
        .next()
        .unwrap_or("")
        .to_owned();
    let mut content_len = 0usize;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line)?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse().unwrap_or(0).min(64 * 1024);
            }
        }
    }
    let mut body = vec![0u8; content_len];
    if content_len > 0 {
        reader.read_exact(&mut body)?;
    }
    Ok((method, path, body))
}

fn write_http(stream: &mut TcpStream, status: u16, content_type: &str, body: &[u8]) {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        _ => "Error",
    };
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

struct Exposure {
    base_url: String,
    tailscale_port: Option<u16>,
    cloudflared: Option<Child>,
}

impl Drop for Exposure {
    fn drop(&mut self) {
        if let Some(p) = self.tailscale_port {
            let _ = Command::new("tailscale")
                .args(["serve", &format!("--https={p}"), "off"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        if let Some(mut child) = self.cloudflared.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn expose_url(port: u16, local_only: bool) -> Exposure {
    if local_only {
        return Exposure {
            base_url: format!("http://127.0.0.1:{port}"),
            tailscale_port: None,
            cloudflared: None,
        };
    }
    if let Ok(public) = std::env::var("YOHAKU_PUBLIC_URL") {
        let trimmed = public.trim();
        if !trimmed.is_empty() {
            return Exposure {
                base_url: trimmed.trim_end_matches('/').to_owned(),
                tailscale_port: None,
                cloudflared: None,
            };
        }
    }
    // 1. Private Tailscale HTTPS
    if let Ok(out) = Command::new("tailscale").args(["status", "--json"]).output() {
        if out.status.success() {
            if let Ok(val) = serde_json::from_slice::<Value>(&out.stdout) {
                let running = val["BackendState"].as_str() == Some("Running");
                if let Some(dns) = val["Self"]["DNSName"].as_str().map(|s| s.trim_end_matches('.')) {
                    if running && !dns.is_empty() {
                        let ts_port = 8443;
                        let ok = Command::new("tailscale")
                            .args(["serve", "--bg", &format!("--https={ts_port}"), &format!("http://127.0.0.1:{port}")])
                            .stdout(Stdio::null())
                            .stderr(Stdio::null())
                            .status()
                            .is_ok_and(|s| s.success());
                        if ok {
                            return Exposure {
                                base_url: format!("https://{dns}:{ts_port}"),
                                tailscale_port: Some(ts_port),
                                cloudflared: None,
                            };
                        }
                    }
                }
            }
        }
    }
    // 2. Ephemeral cloudflared quick tunnel
    if let Ok(mut child) = Command::new("cloudflared")
        .args(["tunnel", "--no-autoupdate", "--url", &format!("http://127.0.0.1:{port}")])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
    {
        if let Some(stderr) = child.stderr.take() {
            let (tx, rx) = std::sync::mpsc::channel();
            thread::spawn(move || {
                let reader = BufReader::new(stderr);
                for line in reader.lines().map_while(Result::ok) {
                    if let Some(url) = extract_trycloudflare(&line) {
                        let _ = tx.send(url);
                        break;
                    }
                }
            });
            if let Ok(url) = rx.recv_timeout(Duration::from_secs(10)) {
                return Exposure {
                    base_url: url,
                    tailscale_port: None,
                    cloudflared: Some(child),
                };
            }
        }
        let _ = child.kill();
        let _ = child.wait();
    }

    Exposure {
        base_url: format!("http://127.0.0.1:{port}"),
        tailscale_port: None,
        cloudflared: None,
    }
}

fn extract_trycloudflare(line: &str) -> Option<String> {
    let idx = line.find("https://")?;
    let rest = &line[idx..];
    let end = rest
        .find(|c: char| c.is_whitespace() || c == '|' || c == '"' || c == '\'')
        .unwrap_or(rest.len());
    let candidate = &rest[..end];
    if candidate.contains(".trycloudflare.com") {
        Some(candidate.trim_end_matches('/').to_owned())
    } else {
        None
    }
}

struct CdpTab {
    ws: tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<TcpStream>>,
    seq: u64,
    title: String,
}

impl CdpTab {
    fn connect(http_base: &str) -> Result<Self> {
        let client = Client::builder().timeout(Duration::from_secs(4)).build()?;
        let pages: Vec<Value> = client
            .get(format!("{}/json/list", http_base.trim_end_matches('/')))
            .send()
            .context("query Chrome CDP /json/list")?
            .json()?;
        let page = pages
            .iter()
            .find(|p| p["type"].as_str() == Some("page") && p["webSocketDebuggerUrl"].is_string())
            .or_else(|| pages.first())
            .context("no debuggable Chrome tab found")?;
        let ws_url = page["webSocketDebuggerUrl"]
            .as_str()
            .context("missing webSocketDebuggerUrl")?;
        let title = page["title"].as_str().unwrap_or("Chrome Tab").to_owned();
        let (ws, _) = connect(ws_url).context("connect CDP WebSocket")?;
        Ok(Self { ws, seq: 0, title })
    }

    fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.seq += 1;
        let id = self.seq;
        self.ws.send(Message::Text(
            json!({"id": id, "method": method, "params": params}).to_string().into(),
        ))?;
        loop {
            match self.ws.read()? {
                Message::Text(txt) => {
                    let msg: Value = serde_json::from_str(&txt)?;
                    if msg["id"].as_u64() == Some(id) {
                        if !msg["error"].is_null() {
                            bail!("CDP error: {}", msg["error"]);
                        }
                        return Ok(msg["result"].clone());
                    }
                }
                Message::Ping(p) => {
                    let _ = self.ws.send(Message::Pong(p));
                }
                Message::Close(_) => bail!("CDP WebSocket closed"),
                _ => {}
            }
        }
    }

    fn screenshot(&mut self) -> Result<(f64, f64, String)> {
        let metrics = self.call("Page.getLayoutMetrics", json!({}))?;
        let w = metrics["cssVisualViewport"]["clientWidth"].as_f64().unwrap_or(1280.0);
        let h = metrics["cssVisualViewport"]["clientHeight"].as_f64().unwrap_or(800.0);
        let shot = self.call("Page.captureScreenshot", json!({"format": "jpeg", "quality": 65}))?;
        let data = shot["data"].as_str().unwrap_or("").to_owned();
        Ok((w, h, data))
    }

    fn dispatch_input(&mut self, ev: &Value) -> Result<()> {
        match ev["kind"].as_str() {
            Some("click") => {
                let x = ev["x"].as_f64().unwrap_or(0.0);
                let y = ev["y"].as_f64().unwrap_or(0.0);
                self.call("Input.dispatchMouseEvent", json!({"type":"mousePressed","x":x,"y":y,"button":"left","clickCount":1}))?;
                self.call("Input.dispatchMouseEvent", json!({"type":"mouseReleased","x":x,"y":y,"button":"left","clickCount":1}))?;
            }
            Some("text") => {
                if let Some(t) = ev["text"].as_str() {
                    self.call("Input.insertText", json!({"text": t}))?;
                }
            }
            Some("key") => {
                if let Some(k) = ev["key"].as_str() {
                    self.call("Input.dispatchKeyEvent", json!({"type":"keyDown","key":k}))?;
                    self.call("Input.dispatchKeyEvent", json!({"type":"keyUp","key":k}))?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}

fn secret_page_html(name: &str, token: &str) -> String {
    format!(
        r#"<!doctype html><html><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>Yohaku Secret Handoff</title>
<style>body{{font-family:-apple-system,system-ui,sans-serif;background:#0f1115;color:#eef1f6;display:flex;align-items:center;justify-content:center;min-height:100vh;margin:0;padding:16px}}.card{{background:#181c24;border:1px solid #2a3040;border-radius:14px;padding:24px;width:100%;max-width:400px;box-sizing:border-box}}h2{{margin:0 0 8px;font-size:18px}}p{{margin:0 0 18px;color:#9aa4b5;font-size:14px;line-height:1.4}}code{{background:#232938;padding:2px 6px;border-radius:6px;color:#8cc8ff}}input{{width:100%;box-sizing:border-box;padding:12px;border-radius:10px;border:1px solid #353d52;background:#0f1218;color:#fff;font-size:16px;margin-bottom:14px}}button{{width:100%;padding:12px;border:0;border-radius:10px;background:#3b82f6;color:#fff;font-size:16px;font-weight:600;cursor:pointer}}button:disabled{{opacity:.5}}#msg{{margin-top:14px;font-size:14px;color:#6ee7b7}}</style></head><body><div class="card"><h2>One-Time Secret Drop</h2><p>Enter the value for <code>YOHAKU_SECRET_{name}</code>. It saves directly into your local vault and never touches Telegram or the LLM.</p><form id="f"><input id="v" type="password" autocomplete="off" placeholder="Enter secret value" required autofocus><button type="submit">Save &amp; Burn Link</button></form><div id="msg"></div></div><script>document.getElementById('f').onsubmit=async(e)=>{{e.preventDefault();const b=e.target.querySelector('button');b.disabled=true;const r=await fetch('/{token}',{{method:'POST',headers:{{'Content-Type':'application/json'}},body:JSON.stringify({{value:document.getElementById('v').value}})}});document.getElementById('v').value='';document.getElementById('msg').textContent=r.ok?'Saved securely. Link burned — you can close this tab.':'Failed to save secret.';}};</script></body></html>"#
    )
}

fn browser_page_html(token: &str, title: &str) -> String {
    let safe_title: String = title
        .chars()
        .filter(|c| !matches!(c, '<' | '>' | '&' | '"'))
        .collect();
    format!(
        r#"<!doctype html><html><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>Yohaku Live Browser Handoff</title>
<style>body{{font-family:-apple-system,system-ui,sans-serif;background:#0f1115;color:#eef1f6;margin:0;padding:12px;display:flex;flex-direction:column;gap:10px;align-items:center}}.bar{{display:flex;gap:8px;width:100%;max-width:960px;flex-wrap:wrap;align-items:center}}input{{flex:1;min-width:160px;padding:10px;border-radius:8px;border:1px solid #353d52;background:#181c24;color:#fff;font-size:15px}}button{{padding:10px 14px;border:0;border-radius:8px;background:#3b82f6;color:#fff;font-weight:600;cursor:pointer}}button.done{{background:#10b981}}button.sec{{background:#2b3245}}#view{{width:100%;max-width:960px;border:1px solid #2a3040;border-radius:10px;cursor:crosshair;background:#000}}</style></head><body><div class="bar"><strong>{safe_title}</strong><input id="txt" type="text" placeholder="Type text and press Send" autocomplete="off"><button onclick="sendText()">Send</button><button class="sec" onclick="sendKey('Enter')">Enter</button><button class="sec" onclick="sendKey('Backspace')">⌫</button><button class="done" onclick="finish()">Done — Hand Back</button></div><img id="view" alt="Live browser view" /><script>const img=document.getElementById('view');let meta={{w:1280,h:800}};async function refresh(){{try{{const r=await fetch('/{token}/frame');if(!r.ok)return;const d=await r.json();meta={{w:d.w,h:d.h}};img.src='data:image/jpeg;base64,'+d.jpeg;}}catch{{}}}}setInterval(refresh,700);refresh();img.onclick=async(e)=>{{const rc=img.getBoundingClientRect();const x=Math.round(((e.clientX-rc.left)/rc.width)*meta.w);const y=Math.round(((e.clientY-rc.top)/rc.height)*meta.h);await fetch('/{token}/input',{{method:'POST',headers:{{'Content-Type':'application/json'}},body:JSON.stringify({{kind:'click',x,y}})}});setTimeout(refresh,250);}};async function sendText(){{const el=document.getElementById('txt');if(!el.value)return;const text=el.value;el.value='';await fetch('/{token}/input',{{method:'POST',headers:{{'Content-Type':'application/json'}},body:JSON.stringify({{kind:'text',text}})}});setTimeout(refresh,250);}}async function sendKey(key){{await fetch('/{token}/input',{{method:'POST',headers:{{'Content-Type':'application/json'}},body:JSON.stringify({{kind:'key',key}})}});setTimeout(refresh,250);}}async function finish(){{await fetch('/{token}/done',{{method:'POST'}});document.body.innerHTML='<h2 style="margin-top:40px;color:#6ee7b7">Handed back to Yohaku. You can close this tab.</h2>';}}</script></body></html>"#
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
        let client = Client::new();

        let form = client.get(&session.url).send().unwrap();
        assert_eq!(form.status(), 200);
        assert!(form.text().unwrap().contains("YOHAKU_SECRET_WORKDAY_PASS"));

        let post = client
            .post(&session.url)
            .json(&json!({"value": "BurnAfterReading#1"}))
            .send()
            .unwrap();
        assert_eq!(post.status(), 200);
        assert_eq!(session.wait(), "saved");

        assert_eq!(secrets::list_names(&dir), vec!["WORKDAY_PASS"]);
        let resolved = secrets::resolve_all(&dir);
        assert_eq!(resolved.get("WORKDAY_PASS").map(String::as_str), Some("BurnAfterReading#1"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
