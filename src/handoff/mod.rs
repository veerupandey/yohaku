mod cdp;
mod tunnel;
#[cfg(test)]
mod tests;

use cdp::CdpTab;
use crate::{chrome_cdp, secrets, session::{env_parse, env_str, random_token}};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::{collections::HashMap, io::{BufRead, BufReader, Read, Write}, net::{TcpListener, TcpStream}, path::{Path, PathBuf}, sync::{atomic::{AtomicBool, Ordering}, Arc, Mutex}, thread, time::{Duration, Instant}};
use tunnel::{ask_page_html, browser_page_html, expose_url, secret_page_html, Exposure};

type SharedCdp = Arc<Mutex<CdpTab>>;
pub type DoneHook = Arc<dyn Fn(&str) + Send + Sync>;
struct TokenEntry { mode: String, secret_name: Option<String>, cdp: Option<SharedCdp>, ask: Option<(String, Vec<String>)>, expires_at: Instant, on_done: Option<DoneHook> }
pub struct HandoffSession { pub url: String, pub mode: String, pub expires_in_s: u64, handle: Option<thread::JoinHandle<String>> }
impl HandoffSession { pub fn wait(mut self) -> String { self.handle.take().and_then(|h| h.join().ok()).unwrap_or_else(|| "stopped".into()) } }

pub struct HandoffHub {
    state_dir: PathBuf, tokens: Arc<Mutex<HashMap<String, TokenEntry>>>, exposure: Arc<Mutex<Option<Exposure>>>,
    tunnel_lock: Arc<Mutex<()>>, port: Mutex<Option<u16>>, last_used: Arc<Mutex<Instant>>, shutdown_flag: Arc<AtomicBool>,
}

impl HandoffHub {
    pub fn new(state_dir: PathBuf) -> Self {
        Self { state_dir, tokens: Arc::default(), exposure: Arc::default(), tunnel_lock: Arc::default(), port: Mutex::default(), last_used: Arc::new(Mutex::new(Instant::now())), shutdown_flag: Arc::default() }
    }

    fn ensure_listener(&self) -> Option<u16> {
        let mut p = self.port.lock().unwrap();
        if let Some(port) = *p { return Some(port); }
        let listener = TcpListener::bind(("127.0.0.1", 0)).ok()?;
        let port = listener.local_addr().ok()?.port();
        *p = Some(port);
        let (tokens, state_dir, stop) = (self.tokens.clone(), Arc::new(self.state_dir.clone()), self.shutdown_flag.clone());
        let _ = listener.set_nonblocking(true);
        let _ = thread::Builder::new().name("yohaku-handoff-hub".into()).spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let (t, s) = (tokens.clone(), state_dir.clone());
                        thread::spawn(move || { let _ = serve_one_http(stream, &t, &s); });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(40)),
                    Err(_) => break,
                }
            }
        });
        let (exp_slot, tlock, tokens2, last_used, stop2) = (self.exposure.clone(), self.tunnel_lock.clone(), self.tokens.clone(), self.last_used.clone(), self.shutdown_flag.clone());
        let idle_s = env_parse("YOHAKU_TUNNEL_IDLE_S", 900u64).clamp(60, 86_400);
        let _ = thread::Builder::new().name("yohaku-tunnel-reap".into()).spawn(move || {
            while !stop2.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_secs(30));
                let _tg = tlock.lock().unwrap();
                let empty = { let mut m = tokens2.lock().unwrap(); m.retain(|_, v| v.expires_at > Instant::now()); m.is_empty() };
                if empty && last_used.lock().unwrap().elapsed() >= Duration::from_secs(idle_s) && exp_slot.lock().unwrap().take().is_some() {
                    eprintln!("  handoff tunnel reaped after idle timeout");
                }
            }
        });
        Some(port)
    }

    pub fn shutdown(&self) {
        self.shutdown_flag.store(true, Ordering::Relaxed);
        let _tg = self.tunnel_lock.lock().unwrap();
        self.exposure.lock().unwrap().take();
    }

    pub fn register(&self, mode: &str, target_name: Option<&str>, cdp_http: Option<&str>, ttl_s: u64, on_done: Option<DoneHook>) -> Result<Option<(String, u64)>> {
        self.register_entry(new_token_entry(&self.state_dir, mode, target_name, cdp_http, None, ttl_s)?, on_done)
    }

    pub fn register_ask(&self, question: &str, options: Vec<String>, ttl_s: u64, on_done: Option<DoneHook>) -> Result<Option<(String, u64)>> {
        self.register_entry(new_token_entry(&self.state_dir, "ask", None, None, Some((question.to_owned(), options)), ttl_s)?, on_done)
    }

    fn register_entry(&self, (token, ttl_s, mut entry): (String, u64, TokenEntry), on_done: Option<DoneHook>) -> Result<Option<(String, u64)>> {
        let _tg = self.tunnel_lock.lock().unwrap();
        let live = {
            let mut g = self.exposure.lock().unwrap();
            if g.as_mut().is_some_and(Exposure::is_alive) { g.as_ref().map(|e| e.base_url.clone()) } else { *g = None; None }
        };
        let base_url = match live {
            Some(u) => u,
            None => {
                if env_str("YOHAKU_NO_TUNNEL").is_some() { return Ok(None); }
                let Some(port) = self.ensure_listener() else { return Ok(None); };
                let exp = expose_url(port, false);
                if exp.base_url.starts_with("http://127.0.0.1") { return Ok(None); }
                let url = exp.base_url.clone();
                eprintln!("  handoff tunnel ready: {url}");
                *self.exposure.lock().unwrap() = Some(exp);
                url
            }
        };
        *self.last_used.lock().unwrap() = Instant::now();
        entry.on_done = on_done;
        let mut map = self.tokens.lock().unwrap();
        map.retain(|_, v| v.expires_at > Instant::now());
        map.insert(token.clone(), entry);
        Ok(Some((format!("{}/{token}", base_url.trim_end_matches('/')), ttl_s)))
    }
}

pub fn start(state_dir: &Path, mode: &str, target_name: Option<&str>, cdp_http: Option<&str>, ttl_s: u64, local_only: bool) -> Result<HandoffSession> {
    start_entry(state_dir, new_token_entry(state_dir, mode, target_name, cdp_http, None, ttl_s)?, local_only)
}

pub fn start_ask(state_dir: &Path, question: &str, options: Vec<String>, ttl_s: u64, local_only: bool) -> Result<HandoffSession> {
    start_entry(state_dir, new_token_entry(state_dir, "ask", None, None, Some((question.to_owned(), options)), ttl_s)?, local_only)
}

fn start_entry(state_dir: &Path, (token, ttl_s, entry): (String, u64, TokenEntry), local_only: bool) -> Result<HandoffSession> {
    let (mode, listener) = (entry.mode.clone(), TcpListener::bind(("127.0.0.1", 0))?);
    let port = listener.local_addr()?.port();
    listener.set_nonblocking(true)?;
    let tokens = Arc::new(Mutex::new(HashMap::from([(token.clone(), entry)])));
    let (stop, outcome, exp_slot) = (Arc::new(AtomicBool::new(false)), Arc::new(Mutex::new(None::<String>)), Arc::new(Mutex::new(None::<Exposure>)));
    let (ec, stc) = (exp_slot.clone(), Arc::new(state_dir.to_path_buf()));
    let handle = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(ttl_s);
        while !stop.load(Ordering::Relaxed) && Instant::now() < deadline {
            match listener.accept() {
                Ok((stream, _)) => {
                    let (t, s, st, out) = (tokens.clone(), stc.clone(), stop.clone(), outcome.clone());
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
        outcome.lock().unwrap().clone().unwrap_or_else(|| "expired".into())
    });
    let exposure = expose_url(port, local_only);
    let url = format!("{}/{token}", exposure.base_url.trim_end_matches('/'));
    *exp_slot.lock().unwrap() = Some(exposure);
    Ok(HandoffSession { url, mode, expires_in_s: ttl_s, handle: Some(handle) })
}

fn new_token_entry(state_dir: &Path, mode: &str, target_name: Option<&str>, cdp_http: Option<&str>, ask: Option<(String, Vec<String>)>, ttl_s: u64) -> Result<(String, u64, TokenEntry)> {
    if !matches!(mode, "secret" | "browser" | "ask") { bail!("handoff mode must be 'secret', 'browser', or 'ask'"); }
    let secret_name = (mode == "secret").then(|| secrets::normalize_name(target_name.context("secret mode requires a secret name")?)).transpose()?;
    let cdp = (mode == "browser").then(|| -> Result<_> {
        let base = cdp_http.map(str::to_owned).or_else(|| chrome_cdp::discover(Some(state_dir), None, None).map(|ep| ep.http_url)).unwrap_or_else(|| "http://127.0.0.1:9222".into());
        Ok(Arc::new(Mutex::new(CdpTab::connect(&base, target_name)?)))
    }).transpose()?;
    if mode == "ask" && ask.as_ref().is_none_or(|(q, opts)| q.trim().is_empty() || opts.is_empty()) {
        bail!("ask mode requires a question and at least one option");
    }
    let (ttl_s, token) = (ttl_s.clamp(30, 1800), random_token());
    Ok((token, ttl_s, TokenEntry { mode: mode.to_owned(), secret_name, cdp, ask, expires_at: Instant::now() + Duration::from_secs(ttl_s), on_done: None }))
}

fn serve_one_http(mut stream: TcpStream, tokens: &Mutex<HashMap<String, TokenEntry>>, state_dir: &Path) -> Option<String> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let (method, path, body) = read_http_request(&mut stream).ok()?;
    if method == "GET" && path == "/_health" { write_http(&mut stream, 200, "text/plain", "", b"ok"); return None; }
    let token = path.trim_start_matches('/').split('/').next().unwrap_or("");
    let entry = {
        let mut map = tokens.lock().unwrap();
        map.retain(|_, v| v.expires_at > Instant::now());
        map.get(token).map(|e| (e.mode.clone(), e.secret_name.clone(), e.cdp.clone(), e.ask.clone()))
    };
    let Some((mode, secret_name, cdp, ask)) = entry else { write_http(&mut stream, 404, "text/plain", "", b"Expired or invalid link."); return None; };
    let sub = path.strip_prefix(&format!("/{token}")).unwrap_or("");
    let claimed_done: Option<(String, Option<DoneHook>)> = match (mode.as_str(), method.as_str(), sub) {
        ("secret", "GET", "") => { write_http(&mut stream, 200, "text/html; charset=utf-8", "", secret_page_html(secret_name.as_deref()?, token).as_bytes()); None }
        ("secret", "POST", "") => {
            let val = serde_json::from_slice::<Value>(&body).ok()?["value"].as_str().unwrap_or("").to_owned();
            if val.trim().is_empty() { write_http(&mut stream, 400, "text/plain", "", b"Missing secret value"); None }
            else {
                let Some(claimed) = tokens.lock().unwrap().remove(token) else { write_http(&mut stream, 404, "text/plain", "", b"Expired or already used."); return None; };
                match secrets::set(state_dir, secret_name.as_deref()?, &val) {
                    Ok(_) => { write_http(&mut stream, 200, "application/json", "", br#"{"ok":true}"#); Some(("saved".into(), claimed.on_done)) }
                    Err(e) => { write_http(&mut stream, 500, "text/plain", "", format!("{e:#}").as_bytes()); None }
                }
            }
        }
        ("ask", "GET", "") => { let (q, opts) = ask.as_ref()?; write_http(&mut stream, 200, "text/html; charset=utf-8", "", ask_page_html(q, opts, token).as_bytes()); None }
        ("ask", "POST", "") => {
            let choice = serde_json::from_slice::<Value>(&body).ok()?["choice"].as_str().unwrap_or("").trim().to_owned();
            if !ask.as_ref()?.1.iter().any(|o| o == &choice) { write_http(&mut stream, 400, "text/plain", "", b"Invalid option"); None }
            else {
                let Some(claimed) = tokens.lock().unwrap().remove(token) else { write_http(&mut stream, 404, "text/plain", "", b"Expired or already answered."); return None; };
                write_http(&mut stream, 200, "application/json", "", br#"{"ok":true}"#);
                Some((choice, claimed.on_done))
            }
        }
        ("browser", "GET", "") => { write_http(&mut stream, 200, "text/html; charset=utf-8", "", browser_page_html(token).as_bytes()); None }
        ("browser", "GET", "/frame") => {
            if let Some((w, h, jpeg, alert, tid)) = cdp.as_ref()?.lock().ok().and_then(|mut t| { let (w, h, j) = t.screenshot().ok()?; Some((w, h, j, t.active_alert().map(str::to_owned), t.target_id().to_owned())) }) {
                let mut hdr = format!("X-Viewport-W: {w}\r\nX-Viewport-H: {h}\r\nX-Target-Id: {tid}\r\n");
                if let Some(a) = alert { hdr.push_str(&format!("X-Alert: {a}\r\n")); }
                write_http(&mut stream, 200, "image/jpeg", &hdr, &jpeg);
            } else { write_http(&mut stream, 500, "text/plain", "", b"CDP frame error"); }
            None
        }
        ("browser", "GET", "/tabs") => {
            match cdp.as_ref()?.lock().ok().and_then(|t| t.tabs_json().ok()) {
                Some(v) => write_http(&mut stream, 200, "application/json", "", v.to_string().as_bytes()),
                None => write_http(&mut stream, 502, "application/json", "", br#"{"ok":false,"error":"CDP tab enumeration failed"}"#),
            }
            None
        }
        ("browser", "POST", "/tab") => {
            let ok = serde_json::from_slice::<Value>(&body).ok().and_then(|v| v["id"].as_str().map(str::to_owned)).and_then(|id| cdp.as_ref()?.lock().ok().map(|mut t| t.connect_tab(Some(&id)).is_ok())).unwrap_or(false);
            write_http(&mut stream, if ok { 200 } else { 500 }, "application/json", "", if ok { br#"{"ok":true}"# } else { br#"{"ok":false}"# }); None
        }
        ("browser", "POST", "/input") => {
            if !tokens.lock().unwrap().contains_key(token) { write_http(&mut stream, 404, "text/plain", "", b"Expired or handed back."); return None; }
            let Ok(ev) = serde_json::from_slice::<Value>(&body) else { write_http(&mut stream, 400, "application/json", "", br#"{"ok":false,"error":"invalid input JSON"}"#); return None; };
            let Ok(mut t) = cdp.as_ref()?.lock() else { write_http(&mut stream, 502, "application/json", "", br#"{"ok":false,"error":"CDP lock poisoned"}"#); return None; };
            if !tokens.lock().unwrap().contains_key(token) { write_http(&mut stream, 404, "text/plain", "", b"Expired or handed back."); return None; }
            if ev["target_id"].as_str().is_some_and(|w| !w.is_empty() && w != t.target_id()) {
                write_http(&mut stream, 409, "application/json", "", json!({"ok": false, "error": "active tab changed; refresh tabs", "active_target_id": t.target_id()}).to_string().as_bytes());
                return None;
            }
            match t.dispatch_input(&ev) {
                Ok(Some(s)) => write_http(&mut stream, 200, "application/json", "", json!({"ok": true, "select": s}).to_string().as_bytes()),
                Ok(None) => write_http(&mut stream, 200, "application/json", "", br#"{"ok":true}"#),
                Err(err) => write_http(&mut stream, 502, "application/json", "", json!({"ok": false, "error": format!("{err:#}"), "delivery_uncertain": true}).to_string().as_bytes()),
            }
            None
        }
        ("browser", "POST", "/done") => {
            let Some(claimed) = tokens.lock().unwrap().remove(token) else { write_http(&mut stream, 404, "text/plain", "", b"Expired or already handed back."); return None; };
            if let Ok(mut t) = cdp.as_ref()?.lock() {
                let _ = t.call("Emulation.clearDeviceMetricsOverride", &json!({}));
                let _ = t.call("Emulation.setFocusEmulationEnabled", &json!({"enabled": false}));
            }
            write_http(&mut stream, 200, "application/json", "", br#"{"ok":true}"#);
            Some(("done".into(), claimed.on_done))
        }
        _ => { write_http(&mut stream, 404, "text/plain", "", b"Not found"); None }
    };
    if let Some((outcome, cb)) = claimed_done {
        if let Some(cb) = cb { let o = outcome.clone(); thread::spawn(move || cb(&o)); }
        return Some(outcome);
    }
    None
}

fn read_http_request(stream: &mut TcpStream) -> Result<(String, String, Vec<u8>)> {
    let (mut reader, mut line, mut hdr_bytes, mut cl) = (BufReader::new(stream.try_clone()?), String::new(), 0usize, 0usize);
    let n = (&mut reader).take(4096).read_line(&mut line)?;
    if n == 0 || line.len() >= 4096 { bail!("invalid HTTP request line"); }
    hdr_bytes += n;
    let mut parts = line.split_whitespace();
    let (method, path) = (parts.next().unwrap_or("").to_owned(), parts.next().unwrap_or("").split('?').next().unwrap_or("").to_owned());
    for _ in 0..64 {
        line.clear();
        let n = (&mut reader).take(4096).read_line(&mut line)?;
        hdr_bytes += n;
        if n == 0 || line.trim().is_empty() { break; }
        if hdr_bytes > 16 * 1024 { bail!("HTTP headers too large"); }
        if let Some((k, v)) = line.trim().split_once(':') { if k.eq_ignore_ascii_case("content-length") { cl = v.trim().parse().unwrap_or(0).min(64 * 1024); } }
    }
    let mut body = vec![0u8; cl];
    if cl > 0 { reader.read_exact(&mut body)?; }
    Ok((method, path, body))
}

fn write_http(stream: &mut TcpStream, status: u16, ct: &str, extra: &str, body: &[u8]) {
    let reason = match status { 200 => "OK", 400 => "Bad Request", 404 => "Not Found", 409 => "Conflict", _ => "Error" };
    let _ = stream.write_all(format!("HTTP/1.1 {status} {reason}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\n{extra}Cache-Control: no-store\r\nConnection: close\r\n\r\n", body.len()).as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}
