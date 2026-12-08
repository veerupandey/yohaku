use crate::{
    agent::{self, AgentOptions},
    chrome_cdp, handoff, memory,
    model::{ModelClient, ProviderConfig},
    schedule, secrets,
    session::{self, env_str, write_atomic, SessionPaths},
    telegram,
};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs,
    io::{BufRead, BufReader, ErrorKind, Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::{atomic::{AtomicBool, Ordering}, Arc, Mutex},
    thread,
    time::Duration,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonInfo { pub port: u16, pub token: String, pub pid: u32 }
#[derive(Debug, Deserialize)]
struct Envelope { token: String, #[serde(flatten)] request: Request }

#[derive(Debug, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Request {
    Say {
        session: String, text: String, #[serde(default)] images: Vec<String>,
        #[serde(default)] parent_session: Option<String>, #[serde(default)] model: Option<String>,
        #[serde(default)] max_rounds: Option<usize>, #[serde(default)] fresh: bool,
    },
    Steer { session: String, text: String, #[serde(default)] images: Vec<String> },
    Stop { #[serde(default)] session: String, #[serde(default)] all: bool },
    Reset { session: String },
    Meter { session: String },
    Sessions,
    Skills,
    Memory { #[serde(default)] session: Option<String> },
    Consolidate { #[serde(default)] session: Option<String> },
    Secrets,
    Cdp,
    React { session: String, emoji: String },
    Notify { session: String, text: String },
    Handoff { mode: String, #[serde(default)] name: Option<String>, #[serde(default)] cdp: Option<String>, #[serde(default)] ttl: Option<u64> },
    Ping,
}

#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Response { Ok { data: Value }, Error { message: String } }

pub struct Shared {
    pub state_dir: PathBuf, pub provider: ProviderConfig, pub options: AgentOptions,
    pub handoff_hub: Arc<handoff::HandoffHub>, pub consolidate_lock: Mutex<()>,
    token: String,
    session_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    active_cancels: Mutex<HashMap<String, Arc<AtomicBool>>>,
    steer_queues: Mutex<HashMap<String, agent::SteerQueue>>,
    child_sessions: Mutex<HashMap<String, HashSet<String>>>,
    session_depths: Mutex<HashMap<String, usize>>,
    telegram_auth: Mutex<Option<(String, String)>>,
    telegram_targets: Mutex<HashMap<String, (i64, i64)>>,
}

impl Shared {
    pub fn new(state_dir: PathBuf, provider: ProviderConfig, options: AgentOptions, token: String) -> Self {
        Self {
            handoff_hub: Arc::new(handoff::HandoffHub::new(state_dir.clone())),
            state_dir, provider, options, token, consolidate_lock: Mutex::new(()),
            session_locks: Mutex::new(HashMap::new()), active_cancels: Mutex::new(HashMap::new()),
            steer_queues: Mutex::new(HashMap::new()), child_sessions: Mutex::new(HashMap::new()),
            session_depths: Mutex::new(HashMap::new()), telegram_auth: Mutex::new(None),
            telegram_targets: Mutex::new(HashMap::new()),
        }
    }

    pub fn set_telegram_auth(&self, api_base: String, token: String) { *self.telegram_auth.lock().unwrap() = Some((api_base, token)); }
    pub fn set_telegram_target(&self, session: &str, chat_id: i64, message_id: i64) { self.telegram_targets.lock().unwrap().insert(session::sanitize_session_id(session), (chat_id, message_id)); }

    pub fn resolve_telegram_chat(&self, session: &str) -> Option<(String, String, i64)> {
        let (api_base, token) = self.telegram_auth.lock().unwrap().clone()?;
        let chat_id = self.telegram_targets.lock().unwrap().get(&session::sanitize_session_id(session)).map(|&(c, _)| c)
            .or_else(|| fs::read_to_string(self.state_dir.join("telegram-chat.txt")).ok().and_then(|s| s.trim().parse().ok()))
            .or_else(|| env_str("TELEGRAM_OWNER_ID").and_then(|s| s.parse().ok()))?;
        Some((api_base, token, chat_id))
    }

    pub fn session_lock(&self, session: &str) -> Arc<Mutex<()>> { self.session_locks.lock().unwrap().entry(session::sanitize_session_id(session)).or_default().clone() }
    pub fn active_sessions(&self) -> Vec<String> { let mut l: Vec<_> = self.active_cancels.lock().unwrap().keys().cloned().collect(); l.sort(); l }
    pub fn is_steerable(&self, session: &str) -> bool { self.steer_queues.lock().unwrap().contains_key(&session::sanitize_session_id(session)) }

    pub fn try_steer(&self, session: &str, text: String, images: Vec<String>) -> bool {
        let queues = self.steer_queues.lock().unwrap();
        let Some(q) = queues.get(&session::sanitize_session_id(session)) else { return false };
        q.lock().unwrap().push_back(agent::SteerMessage { text, images });
        true
    }

    fn attach_steer_queue(&self, session: &str) -> agent::SteerQueue {
        let q: agent::SteerQueue = Arc::new(Mutex::new(VecDeque::new()));
        self.steer_queues.lock().unwrap().insert(session.to_owned(), q.clone());
        q
    }

    fn detach_steer_queue(&self, session: &str) -> Vec<agent::SteerMessage> {
        self.steer_queues.lock().unwrap().remove(session).map(|q| q.lock().unwrap().drain(..).collect()).unwrap_or_default()
    }

    fn register_turn<'a>(&'a self, session: &str, parent: Option<&str>, flag: Arc<AtomicBool>) -> Result<TurnGuard<'a>> {
        self.register_turn_with_limits(session, parent, flag, env_str("YOHAKU_MAX_SUBAGENT_DEPTH").and_then(|s| s.parse().ok()).unwrap_or(1), env_str("YOHAKU_MAX_SUBAGENTS").and_then(|s| s.parse().ok()).unwrap_or(6))
    }

    fn register_turn_with_limits<'a>(&'a self, session: &str, parent: Option<&str>, flag: Arc<AtomicBool>, max_depth: usize, max_children: usize) -> Result<TurnGuard<'a>> {
        let clean_parent = parent.filter(|p| *p != session).map(str::to_owned);
        let depth = if let Some(ref p) = clean_parent {
            let next = self.session_depths.lock().unwrap().get(p).copied().unwrap_or(0) + 1;
            if next > max_depth { bail!("Subagent recursion limit reached (max depth {max_depth}); execute directly in bash."); }
            let mut graph = self.child_sessions.lock().unwrap();
            let entry = graph.entry(p.clone()).or_default();
            if !entry.contains(session) && entry.len() >= max_children { bail!("Active subagent limit ({max_children}) reached for parent '{p}'."); }
            entry.insert(session.to_owned());
            next
        } else { 0 };
        self.session_depths.lock().unwrap().insert(session.to_owned(), depth);
        self.active_cancels.lock().unwrap().insert(session.to_owned(), flag);
        Ok(TurnGuard { shared: self, session: session.to_owned(), parent: clean_parent })
    }

    fn cancel_tree(&self, root: &str, include_root: bool) -> Vec<String> {
        let targets = {
            let graph = self.child_sessions.lock().unwrap();
            let (mut seen, mut q, mut out) = (HashSet::from([root.to_owned()]), VecDeque::from([root.to_owned()]), Vec::new());
            if include_root { out.push(root.to_owned()); }
            while let Some(curr) = q.pop_front() {
                for child in graph.get(&curr).into_iter().flatten() { if seen.insert(child.clone()) { out.push(child.clone()); q.push_back(child.clone()); } }
            }
            out
        };
        let cancels = self.active_cancels.lock().unwrap();
        targets.into_iter().filter(|id| cancels.get(id).is_some_and(|f| { f.store(true, Ordering::Relaxed); true })).collect()
    }

    pub fn cancel(&self, session: &str) -> Vec<String> { self.cancel_tree(session, true) }
    pub fn cancel_all(&self) -> Vec<String> { let mut s: Vec<_> = self.active_cancels.lock().unwrap().iter().map(|(id, f)| { f.store(true, Ordering::Relaxed); id.clone() }).collect(); s.sort(); s }
}

struct TurnGuard<'a> { shared: &'a Shared, session: String, parent: Option<String> }
impl Drop for TurnGuard<'_> {
    fn drop(&mut self) {
        self.shared.steer_queues.lock().unwrap().remove(&self.session);
        self.shared.active_cancels.lock().unwrap().remove(&self.session);
        self.shared.session_depths.lock().unwrap().remove(&self.session);
        if let Some(ref p) = self.parent {
            let mut g = self.shared.child_sessions.lock().unwrap();
            if let Some(set) = g.get_mut(p) { set.remove(&self.session); if set.is_empty() { g.remove(p); } }
        }
    }
}

pub fn daemon_info_path(state_dir: &Path) -> PathBuf { state_dir.join("daemon.json") }

pub fn serve(state_dir: PathBuf, port: u16, provider: ProviderConfig, options: AgentOptions, enable_telegram: bool) -> Result<()> {
    fs::create_dir_all(&state_dir)?;
    let listener = TcpListener::bind(("127.0.0.1", port)).with_context(|| format!("bind 127.0.0.1:{port}"))?;
    let actual_port = listener.local_addr()?.port();
    let token = format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
    write_atomic(&daemon_info_path(&state_dir), &serde_json::to_vec_pretty(&DaemonInfo { port: actual_port, token: token.clone(), pid: std::process::id() })?, true)?;

    let chrome = chrome_cdp::discover(Some(&state_dir), options.chrome_cdp.as_deref(), options.chrome_data_dir.as_deref());
    eprintln!("Yohaku ready on 127.0.0.1:{actual_port}\n  model: {} ({:?})\n  state: {}", provider.model, provider.protocol, state_dir.display());
    eprintln!("  chrome CDP: {}", chrome.as_ref().map(|e| e.ws_url.as_str()).unwrap_or("none detected"));

    let shared = Arc::new(Shared::new(state_dir.clone(), provider, options, token));
    if enable_telegram && env_str("YOHAKU_NO_TUNNEL").is_none() && !env_str("TELEGRAM_API_BASE").is_some_and(|u| u.contains("127.0.0.1")) {
        shared.handoff_hub.start_background();
    }
    if enable_telegram {
        if let Some(bot_token) = env_str("TELEGRAM_BOT_TOKEN") {
            let (owner, sh, st) = (env_str("TELEGRAM_OWNER_ID"), shared.clone(), state_dir.clone());
            thread::Builder::new().name("yohaku-telegram".into()).spawn(move || telegram::run_forever(bot_token, owner, st, sh))?;
        }
    }
    {
        let (st, sh) = (state_dir.clone(), shared.clone());
        thread::Builder::new().name("yohaku-schedule".into()).spawn(move || schedule::run_ticker(st, sh))?;
    }
    {
        let (st, sh) = (state_dir.clone(), shared.clone());
        thread::Builder::new().name("yohaku-memory".into()).spawn(move || memory::run_idle_ticker(st, sh))?;
    }

    for stream in listener.incoming().flatten() {
        let sh = shared.clone();
        thread::spawn(move || { if let Err(err) = handle_connection(stream, &sh) { eprintln!("client error: {err:#}"); } });
    }
    Ok(())
}

pub fn call(state_dir: &Path, payload: &Value) -> Result<Value> {
    let info: DaemonInfo = serde_json::from_str(&fs::read_to_string(daemon_info_path(state_dir)).context("daemon is not running (no daemon.json)")?)?;
    call_addr(info.port, &info.token, payload)
}

pub fn call_addr(port: u16, token: &str, payload: &Value) -> Result<Value> {
    let mut stream = TcpStream::connect_timeout(&format!("127.0.0.1:{port}").parse()?, Duration::from_secs(2))
        .with_context(|| format!("connect to 127.0.0.1:{port}"))?;
    let mut req = payload.clone();
    if let Some(obj) = req.as_object_mut() { obj.insert("token".into(), json!(token)); }
    writeln!(stream, "{}", serde_json::to_string(&req)?)?;
    stream.flush()?;
    let mut line = String::new();
    if BufReader::new(stream).read_line(&mut line)? == 0 { bail!("empty reply from daemon"); }
    let reply: Value = serde_json::from_str(&line)?;
    if reply["status"].as_str() != Some("ok") { bail!("{}", reply["message"].as_str().unwrap_or("daemon error")); }
    Ok(reply["data"].clone())
}

fn handle_connection(mut stream: TcpStream, shared: &Arc<Shared>) -> Result<()> {
    let mut line = String::new();
    if BufReader::new(stream.try_clone()?).read_line(&mut line)? == 0 { return Ok(()); }
    let response = match serde_json::from_str::<Envelope>(&line) {
        Ok(env) if constant_time_eq(env.token.as_bytes(), shared.token.as_bytes()) => {
            let (done_flag, cancel_ov) = if let Request::Say { ref session, .. } = env.request {
                let (cancel, done) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
                if let Ok(mut probe) = stream.try_clone() {
                    let (d, c, sh, sid) = (done.clone(), cancel.clone(), shared.clone(), session::sanitize_session_id(session));
                    thread::spawn(move || {
                        let _ = probe.set_read_timeout(Some(Duration::from_millis(120)));
                        let mut buf = [0u8; 1];
                        while !d.load(Ordering::Relaxed) {
                            match probe.read(&mut buf) {
                                Ok(0) => { c.store(true, Ordering::Relaxed); sh.cancel_tree(&sid, false); break; }
                                Err(e) if !matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted) => {
                                    c.store(true, Ordering::Relaxed); sh.cancel_tree(&sid, false); break;
                                }
                                _ => {}
                            }
                        }
                    });
                }
                (Some(done), Some(cancel))
            } else { (None, None) };
            let res = dispatch_with_cancel(env.request, shared, cancel_ov);
            if let Some(d) = done_flag { d.store(true, Ordering::Relaxed); }
            match res {
                Ok(data) => Response::Ok { data },
                Err(err) => Response::Error { message: format!("{err:#}") },
            }
        }
        Ok(_) => Response::Error { message: "unauthorized daemon token".into() },
        Err(err) => Response::Error { message: format!("invalid request: {err}") },
    };
    writeln!(stream, "{}", serde_json::to_string(&response)?)?;
    stream.flush()?;
    Ok(())
}

pub fn dispatch(req: Request, shared: &Shared) -> Result<Value> {
    dispatch_with_cancel(req, shared, None)
}

fn dispatch_with_cancel(req: Request, shared: &Shared, external_cancel: Option<Arc<AtomicBool>>) -> Result<Value> {
    match req {
        Request::React { session, emoji } => {
            let target = shared.telegram_targets.lock().unwrap().get(&session::sanitize_session_id(&session)).copied();
            let auth = shared.telegram_auth.lock().unwrap().clone();
            match (auth, target) {
                (Some((base, tok)), Some((cid, mid))) => Ok(json!({ "ok": true, "emoji": telegram::send_reaction(&base, &tok, cid, mid, &emoji)? })),
                _ => Ok(json!({ "ok": false, "reason": "no active Telegram message for this session" })),
            }
        }
        Request::Notify { session, text } => match shared.resolve_telegram_chat(&session) {
            Some((base, tok, cid)) => { telegram::send_proactive_text(&base, &tok, cid, &text)?; Ok(json!({ "ok": true })) }
            None => Ok(json!({ "ok": false, "reason": "no Telegram chat configured" })),
        },
        Request::Handoff { mode, name, cdp, ttl } => match shared.handoff_hub.register(&mode, name.as_deref(), cdp.as_deref(), ttl.unwrap_or(300))? {
            Some((url, expires_in_s)) => Ok(json!({ "ready": true, "url": url, "mode": mode, "expires_in_s": expires_in_s })),
            None => Ok(json!({ "ready": false })),
        },
        Request::Ping => Ok(json!({ "ok": true, "model": shared.provider.model })),
        Request::Cdp => Ok(match chrome_cdp::discover(Some(&shared.state_dir), shared.options.chrome_cdp.as_deref(), shared.options.chrome_data_dir.as_deref()) {
            Some(ep) => json!({ "connected": true, "ws_url": ep.ws_url, "http_url": ep.http_url }),
            None => json!({ "connected": false }),
        }),
        Request::Secrets => Ok(json!({ "secrets": secrets::list_names(&shared.state_dir).into_iter().map(|n| secrets::env_var_name(&n)).collect::<Vec<_>>() })),
        Request::Sessions => Ok(json!({ "sessions": session::list_sessions(&shared.state_dir)?, "active": shared.active_sessions() })),
        Request::Skills => Ok(json!({ "skills": session::list_skills(&shared.state_dir), "dir": shared.state_dir.join("skills") })),
        Request::Memory { session } => {
            let sid = session.unwrap_or_else(|| "default".into());
            let (files, omitted) = memory::list_memory_files(&shared.state_dir, 30);
            Ok(json!({ "session": session::sanitize_session_id(&sid), "overview": memory::format_memory_overview(&shared.state_dir, &sid), "files": files, "omitted": omitted }))
        }
        Request::Consolidate { session } => {
            let _guard = shared.consolidate_lock.lock().unwrap();
            let summary = memory::consolidate(&shared.state_dir, &shared.provider, &shared.options, session.as_deref(), &shared.active_sessions(), "manual", Some(shared))?;
            Ok(json!({ "summary": summary }))
        }
        Request::Meter { session } => {
            let paths = SessionPaths::from_root(&shared.state_dir, &session);
            let meter = paths.load_meter();
            Ok(json!({ "session": paths.session_id, "meter": meter, "summary": meter.summary_line() }))
        }
        Request::Steer { session, text, images } => {
            let steered = shared.try_steer(&session, text, images);
            Ok(json!({ "session": session::sanitize_session_id(&session), "steered": steered }))
        }
        Request::Stop { session, all } => {
            let cancelled = if all { shared.cancel_all() } else { shared.cancel(&session::sanitize_session_id(&session)) };
            Ok(json!({ "all": all, "session": session, "stopped": !cancelled.is_empty(), "cancelled": cancelled }))
        }
        Request::Reset { session } => {
            let paths = SessionPaths::from_root(&shared.state_dir, &session);
            let lock = shared.session_lock(&paths.session_id);
            let _g = lock.lock().unwrap();
            paths.ensure_dirs()?;
            paths.reset()?;
            Ok(json!({ "session": paths.session_id, "reset": true }))
        }
        Request::Say { session, text, images, parent_session, model: model_ov, max_rounds, fresh } => {
            let paths = SessionPaths::from_root(&shared.state_dir, &session);
            let lock = shared.session_lock(&paths.session_id);
            let _g = lock.lock().unwrap();
            let cancel = external_cancel.unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
            let clean_parent = parent_session.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(session::sanitize_session_id);
            if clean_parent.as_deref().is_some_and(|p| shared.active_cancels.lock().unwrap().get(p).is_some_and(|f| f.load(Ordering::Relaxed))) {
                cancel.store(true, Ordering::Relaxed);
            }
            if cancel.load(Ordering::Relaxed) {
                let meter = paths.load_meter();
                return Ok(serde_json::to_value(agent::TurnOutput { session: paths.session_id, reply: "Stopped.".into(), files: Vec::new(), meter, cancelled: true })?);
            }
            let _turn_guard = shared.register_turn(&paths.session_id, clean_parent.as_deref(), cancel.clone())?;
            if fresh { paths.ensure_dirs()?; paths.reset()?; }
            let mut provider = shared.provider.clone();
            if let Some(m) = model_ov.as_deref().map(str::trim).filter(|s| !s.is_empty()) { provider.model = m.to_owned(); }
            let mut opts = shared.options.clone();
            if let Some(cap) = max_rounds { opts.max_rounds = cap.clamp(1, 200); }
            let effective_text = if clean_parent.is_some() {
                format!("[Subagent worker: complete your task directly in bash; do NOT spawn nested `yohaku chat` subagents, and do NOT modify `$YOHAKU_GLOBAL_MEMORY`, `$YOHAKU_MEMORY_DIR`, or `$YOHAKU_SKILLS`—return findings to your parent.]\n{text}")
            } else {
                text
            };
            let allow_steer = clean_parent.is_none() && !effective_text.starts_with("[Scheduled task:");
            let client = ModelClient::new(provider)?;
            if allow_steer { opts.steer_queue = Some(shared.attach_steer_queue(&paths.session_id)); }
            let mut result = agent::run_turn(&client, &paths, &opts, &effective_text, images, &cancel, |_| {});
            if !allow_steer { return Ok(serde_json::to_value(result?)?); }
            let mut merged: Option<agent::TurnOutput> = None;
            loop {
                let leftovers = shared.detach_steer_queue(&paths.session_id);
                let stop = cancel.load(Ordering::Relaxed);
                match result {
                    Ok(o) => {
                        let cancelled = o.cancelled;
                        match &mut merged {
                            Some(prev) => { prev.files.extend(o.files); prev.reply = o.reply; prev.meter = o.meter; prev.cancelled = cancelled; }
                            None => merged = Some(o),
                        }
                        if leftovers.is_empty() || cancelled || stop { return Ok(serde_json::to_value(merged.unwrap())?); }
                    }
                    Err(err) if leftovers.is_empty() || stop => return Err(err),
                    Err(_) => {}
                }
                let text = leftovers.iter().map(|m| m.text.as_str()).filter(|s| !s.is_empty()).collect::<Vec<_>>().join("\n\n");
                let imgs: Vec<String> = leftovers.into_iter().flat_map(|m| m.images).collect();
                opts.steer_queue = Some(shared.attach_steer_queue(&paths.session_id));
                result = agent::run_turn(&client, &paths, &opts, &text, imgs, &cancel, |_| {});
            }
        }
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Protocol;

    fn spawn_mock_llm(handler: impl Fn(Value) -> Value + Send + Sync + 'static) -> String {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let handler = Arc::new(handler);
        thread::spawn(move || for mut stream in listener.incoming().flatten() {
            let h = handler.clone();
            thread::spawn(move || {
                let mut r = BufReader::new(stream.try_clone().unwrap());
                let (mut l, mut cl) = (String::new(), 0usize);
                while r.read_line(&mut l).unwrap_or(0) > 0 && !l.trim().is_empty() {
                    if let Some((k, v)) = l.trim().split_once(':') { if k.eq_ignore_ascii_case("content-length") { cl = v.trim().parse().unwrap_or(0); } }
                    l.clear();
                }
                let mut body = vec![0u8; cl];
                let _ = r.read_exact(&mut body);
                let resp = serde_json::to_vec(&h(serde_json::from_slice(&body).unwrap_or(Value::Null))).unwrap();
                let _ = stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", resp.len()).as_bytes());
                let _ = stream.write_all(&resp);
            });
        });
        format!("http://127.0.0.1:{port}/v1/chat/completions")
    }

    #[test]
    fn loopback_tcp_auth_rejects_bad_token_and_handles_ping() {
        let dir = std::env::temp_dir().join(format!("yh-daemon-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let shared = Arc::new(Shared::new(dir.clone(), ProviderConfig { protocol: Protocol::OpenAiCompat, url: "http://127.0.0.1:1".into(), api_key: String::new(), model: "test-model".into() }, AgentOptions::default(), "secret-tok".into()));
        let s2 = shared.clone();
        thread::spawn(move || for st in listener.incoming().take(2).flatten() { let _ = handle_connection(st, &s2); });
        assert!(call_addr(port, "wrong-token", &json!({"action": "ping"})).is_err());
        assert_eq!(call_addr(port, "secret-tok", &json!({"action": "ping"})).unwrap()["model"], "test-model");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn runs_distinct_sessions_concurrently_and_applies_fresh_and_model_override() {
        let dir = std::env::temp_dir().join(format!("yh-par-{}", uuid::Uuid::new_v4().simple()));
        let s1 = SessionPaths::from_root(&dir, "s1");
        s1.ensure_dirs().unwrap();
        s1.save_history(&[json!({"role": "user", "content": "stale"})]).unwrap();
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let b2 = barrier.clone();
        let url = spawn_mock_llm(move |req| {
            b2.wait();
            json!({"choices": [{"message": {"role": "assistant", "content": format!("model={} msgs={}", req["model"].as_str().unwrap_or("?"), req["messages"].as_array().map(|a| a.len()).unwrap_or(0))}}], "usage": {"prompt_tokens": 10, "completion_tokens": 5}})
        });
        let shared = Arc::new(Shared::new(dir.clone(), ProviderConfig { protocol: Protocol::OpenAiCompat, url, api_key: String::new(), model: "default-model".into() }, AgentOptions::default(), "tok".into()));
        let (sh1, sh2) = (shared.clone(), shared.clone());
        let t1 = thread::spawn(move || dispatch(Request::Say { session: "s1".into(), text: "hi 1".into(), images: vec![], parent_session: None, model: Some("fast-model".into()), max_rounds: Some(5), fresh: true }, &sh1).unwrap());
        let t2 = thread::spawn(move || dispatch(Request::Say { session: "s2".into(), text: "hi 2".into(), images: vec![], parent_session: None, model: None, max_rounds: None, fresh: false }, &sh2).unwrap());
        assert_eq!(t1.join().unwrap()["reply"], "model=fast-model msgs=2");
        assert_eq!(t2.join().unwrap()["reply"], "model=default-model msgs=2");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancelling_parent_recursively_cancels_child_and_grandchild() {
        let shared = Shared::new(std::env::temp_dir(), ProviderConfig { protocol: Protocol::OpenAiCompat, url: "http://127.0.0.1:1".into(), api_key: String::new(), model: "m".into() }, AgentOptions::default(), "tok".into());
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
        let shared = Shared::new(std::env::temp_dir(), ProviderConfig { protocol: Protocol::OpenAiCompat, url: "http://127.0.0.1:1".into(), api_key: String::new(), model: "m".into() }, AgentOptions::default(), "tok".into());
        let f = || Arc::new(AtomicBool::new(false));
        let _root = shared.register_turn_with_limits("root", None, f(), 1, 2).unwrap();
        let _c1 = shared.register_turn_with_limits("w1", Some("root"), f(), 1, 2).unwrap();
        let _c2 = shared.register_turn_with_limits("w2", Some("root"), f(), 1, 2).unwrap();
        // Depth 2 rejected (prevents subagent fork bombs)
        assert!(shared.register_turn_with_limits("nested", Some("w1"), f(), 1, 2).is_err());
        // 3rd concurrent child rejected (cap = 2)
        assert!(shared.register_turn_with_limits("w3", Some("root"), f(), 1, 2).is_err());
        drop(_c2);
        // Once a slot frees up, a new worker succeeds
        let _c3 = shared.register_turn_with_limits("w3", Some("root"), f(), 1, 2).unwrap();
    }

    #[test]
    fn tcp_client_disconnect_cancels_running_daemon_turn() {
        let dir = std::env::temp_dir().join(format!("yh-disc-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        let sleep_cmd = if cfg!(windows) { "Start-Sleep -Seconds 30" } else { "sleep 30" };
        let url = spawn_mock_llm(move |_| json!({"choices": [{"message": {"role": "assistant", "content": null, "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "bash", "arguments": json!({"command": sleep_cmd, "timeout_s": 30}).to_string()}}]}}], "usage": {"prompt_tokens": 10, "completion_tokens": 5}}));
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let shared = Arc::new(Shared::new(dir.clone(), ProviderConfig { protocol: Protocol::OpenAiCompat, url, api_key: String::new(), model: "m".into() }, AgentOptions::default(), "disc-tok".into()));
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
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn daemon_consolidates_session_and_updates_memory() {
        use std::sync::atomic::AtomicUsize;

        let dir = std::env::temp_dir().join(format!("yh-cons-{}", uuid::Uuid::new_v4().simple()));
        let s1 = SessionPaths::from_root(&dir, "work");
        s1.ensure_dirs().unwrap();
        s1.save_history(&[
            json!({"role": "user", "content": "Always use snake_case in Python"}),
            json!({"role": "assistant", "content": "Noted."}),
        ]).unwrap();
        s1.save_meter(&session::Meter { turns: 2, ..session::Meter::default() }).unwrap();

        let step = Arc::new(AtomicUsize::new(0));
        let st2 = step.clone();
        let write_cmd = if cfg!(windows) {
            r#"Add-Content -Path $env:YOHAKU_GLOBAL_MEMORY -Value "- Use snake_case in Python"; Set-Content -Path (Join-Path $env:YOHAKU_MEMORY_DIR "style.md") -Value "snake_case""#
        } else {
            r#"echo "- Use snake_case in Python" >> "$YOHAKU_GLOBAL_MEMORY" && echo "snake_case" > "$YOHAKU_MEMORY_DIR/style.md""#
        }.to_owned();

        let url = spawn_mock_llm(move |_| {
            if st2.fetch_add(1, Ordering::SeqCst) == 0 {
                json!({"choices": [{"message": {"role": "assistant", "content": null, "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "bash", "arguments": json!({"command": write_cmd, "timeout_s": 10}).to_string()}}]}}], "usage": {"prompt_tokens": 50, "completion_tokens": 10}})
            } else {
                json!({"choices": [{"message": {"role": "assistant", "content": "Saved Python style preference."}}], "usage": {"prompt_tokens": 60, "completion_tokens": 10}})
            }
        });

        let shared = Shared::new(dir.clone(), ProviderConfig { protocol: Protocol::OpenAiCompat, url, api_key: String::new(), model: "mock".into() }, AgentOptions::default(), "tok".into());
        let report = dispatch(Request::Consolidate { session: Some("work".into()) }, &shared).unwrap();
        assert_eq!(report["summary"], "Saved Python style preference.");

        let mem = dispatch(Request::Memory { session: Some("work".into()) }, &shared).unwrap();
        assert!(mem["overview"].as_str().unwrap().contains("snake_case"));
        assert!(mem["files"].as_array().unwrap().iter().any(|v| v.as_str() == Some("style.md")));

        // Internal _memory_consolidator session stays hidden from user session list
        let sessions = dispatch(Request::Sessions, &shared).unwrap();
        assert!(!sessions["sessions"].as_array().unwrap().iter().any(|v| v.as_str() == Some(memory::CONSOLIDATOR_SESSION)));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn mid_turn_steer_is_injected_before_next_model_round() {
        use std::sync::atomic::AtomicUsize;

        let dir = std::env::temp_dir().join(format!("yh-steer-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();

        let step = Arc::new(AtomicUsize::new(0));
        let st2 = step.clone();
        let in_tool = Arc::new(AtomicBool::new(false));
        let in_tool2 = in_tool.clone();
        let release_tool = Arc::new(AtomicBool::new(false));
        let rel2 = release_tool.clone();
        let sleep_cmd = if cfg!(windows) { "Start-Sleep -Milliseconds 150" } else { "sleep 0.15" }.to_owned();

        let url = spawn_mock_llm(move |req| {
            if st2.fetch_add(1, Ordering::SeqCst) == 0 {
                in_tool2.store(true, Ordering::SeqCst);
                while !rel2.load(Ordering::SeqCst) { thread::sleep(Duration::from_millis(10)); }
                json!({"choices": [{"message": {"role": "assistant", "content": null, "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "bash", "arguments": json!({"command": sleep_cmd, "timeout_s": 10}).to_string()}}]}}], "usage": {"prompt_tokens": 50, "completion_tokens": 10}})
            } else {
                let saw_steer = serde_json::to_string(&req).unwrap().contains("focus on pricing");
                json!({"choices": [{"message": {"role": "assistant", "content": if saw_steer { "STEERED_OK" } else { "MISSED_STEER" }}}], "usage": {"prompt_tokens": 70, "completion_tokens": 10}})
            }
        });

        let shared = Arc::new(Shared::new(dir.clone(), ProviderConfig { protocol: Protocol::OpenAiCompat, url, api_key: String::new(), model: "mock".into() }, AgentOptions::default(), "tok".into()));
        let sh1 = shared.clone();
        let worker = thread::spawn(move || {
            dispatch(Request::Say { session: "live".into(), text: "audit site".into(), images: vec![], parent_session: None, model: None, max_rounds: None, fresh: false }, &sh1).unwrap()
        });

        for _ in 0..100 { if in_tool.load(Ordering::SeqCst) { break; } thread::sleep(Duration::from_millis(10)); }
        assert!(in_tool.load(Ordering::SeqCst));
        let steer_res = dispatch(Request::Steer { session: "live".into(), text: "focus on pricing".into(), images: vec![] }, &shared).unwrap();
        assert_eq!(steer_res["steered"], true);
        release_tool.store(true, Ordering::SeqCst);

        let reply = worker.join().unwrap();
        assert_eq!(reply["reply"], "STEERED_OK");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn consolidator_stages_and_atomically_prunes_high_context_session() {
        use std::sync::atomic::AtomicUsize;

        let dir = std::env::temp_dir().join(format!("yh-prune-{}", uuid::Uuid::new_v4().simple()));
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

        let step = Arc::new(AtomicUsize::new(0));
        let st2 = step.clone();
        let saw_staged = Arc::new(AtomicBool::new(false));
        let saw2 = saw_staged.clone();
        // Write pruned copy including an orphaned tool result to verify orphan cleanup
        let pruned_json = r#"[{"role":"tool","tool_call_id":"orphan","content":"drop me"},{"role":"user","content":"recent question"},{"role":"assistant","content":"recent answer"}]"#;
        let prune_cmd = if cfg!(windows) {
            format!("Set-Content -Path (Join-Path $env:YOHAKU_WORKSPACE 'prune-big.json') -Value '{pruned_json}'")
        } else {
            format!("printf '%s' '{pruned_json}' > \"$YOHAKU_WORKSPACE/prune-big.json\"")
        };

        let url = spawn_mock_llm(move |req| {
            if st2.fetch_add(1, Ordering::SeqCst) == 0 {
                if serde_json::to_string(&req).unwrap().contains("prune-big.json") { saw2.store(true, Ordering::SeqCst); }
                json!({"choices": [{"message": {"role": "assistant", "content": null, "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "bash", "arguments": json!({"command": prune_cmd, "timeout_s": 10}).to_string()}}]}}], "usage": {"prompt_tokens": 50, "completion_tokens": 10}})
            } else {
                json!({"choices": [{"message": {"role": "assistant", "content": "Pruned stale output."}}], "usage": {"prompt_tokens": 60, "completion_tokens": 10}})
            }
        });

        let shared = Shared::new(dir.clone(), ProviderConfig { protocol: Protocol::OpenAiCompat, url, api_key: String::new(), model: "gpt-6.1-terra".into() }, AgentOptions::default(), "tok".into());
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
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn consolidator_aborts_prune_swap_on_concurrent_history_change() {
        use std::sync::atomic::AtomicUsize;

        let dir = std::env::temp_dir().join(format!("yh-cas-{}", uuid::Uuid::new_v4().simple()));
        let s1 = SessionPaths::from_root(&dir, "race");
        s1.ensure_dirs().unwrap();
        s1.save_history(&[
            json!({"role": "user", "content": "old"}),
            json!({"role": "assistant", "content": "Z".repeat(5_000)}),
        ]).unwrap();
        s1.save_meter(&session::Meter { turns: 4, last_context_tokens: 220_000, ..session::Meter::default() }).unwrap();

        let step = Arc::new(AtomicUsize::new(0));
        let st2 = step.clone();
        let live_hist = s1.history.clone();
        let prune_cmd = if cfg!(windows) {
            r#"Set-Content -Path (Join-Path $env:YOHAKU_WORKSPACE 'prune-race.json') -Value '[{"role":"user","content":"pruned"}]'"#
        } else {
            r#"printf '[{"role":"user","content":"pruned"}]' > "$YOHAKU_WORKSPACE/prune-race.json""#
        }.to_owned();

        let url = spawn_mock_llm(move |_| {
            let n = st2.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                // Simulate a live user turn modifying history.json while consolidation is running
                let _ = fs::write(&live_hist, r#"[{"role":"user","content":"concurrent live message"}]"#);
                json!({"choices": [{"message": {"role": "assistant", "content": null, "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "bash", "arguments": json!({"command": prune_cmd, "timeout_s": 10}).to_string()}}]}}], "usage": {"prompt_tokens": 50, "completion_tokens": 10}})
            } else {
                json!({"choices": [{"message": {"role": "assistant", "content": "Done."}}], "usage": {"prompt_tokens": 60, "completion_tokens": 10}})
            }
        });

        let shared = Shared::new(dir.clone(), ProviderConfig { protocol: Protocol::OpenAiCompat, url, api_key: String::new(), model: "gpt-6.1-terra".into() }, AgentOptions::default(), "tok".into());
        dispatch(Request::Consolidate { session: Some("race".into()) }, &shared).unwrap();

        let after = s1.load_history().unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0]["content"], "concurrent live message");
        assert_eq!(s1.load_meter().context_edits, 0);
        let archives = fs::read_dir(&s1.session_dir).unwrap().filter_map(Result::ok).filter(|e| e.file_name().to_string_lossy().starts_with("history.archive.")).count();
        assert_eq!(archives, 0);
        let _ = fs::remove_dir_all(&dir);
    }
}
