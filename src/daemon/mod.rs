#[cfg(test)]
mod tests;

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
    Stop { #[serde(default)] session: String, #[serde(default)] all: bool },
    Reset { session: String },
    Consolidate { #[serde(default)] session: Option<String> },
    React { session: String, emoji: String },
    Notify { session: String, text: String },
    Handoff { mode: String, #[serde(default)] name: Option<String>, #[serde(default)] cdp: Option<String>, #[serde(default)] ttl: Option<u64>, #[serde(default)] session: Option<String> },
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

    pub fn handoff_done_hook(self: &Arc<Self>, session: Option<&str>, mode: &str, name: Option<&str>) -> Option<handoff::DoneHook> {
        let sid = session.map(str::trim).filter(|s| !s.is_empty()).map(session::sanitize_session_id)?;
        let (ack, text) = match (mode, name) {
            ("secret", Some(n)) => {
                let var = secrets::normalize_name(n).map(|k| secrets::env_var_name(&k)).unwrap_or_else(|_| secrets::env_var_name(n));
                ("Secret saved — resuming…", format!("[Handoff completed] User saved blind secret {var}. Continue the task."))
            }
            _ => ("Handed back — resuming…", "[Handoff completed] User clicked 'Done — Hand Back' in the browser handoff. Inspect the current browser state and continue the task.".into()),
        };
        let sh = self.clone();
        Some(Arc::new(move |_| {
            let tg = sh.resolve_telegram_chat(&sid);
            if let Some((ref base, ref tok, cid)) = tg { let _ = telegram::send_proactive_text(base, tok, cid, ack); }
            if sh.try_steer(&sid, text.clone(), Vec::new()) { return; }
            let stop_typing = tg.as_ref().map(|(base, tok, cid)| telegram::start_typing(base, tok, *cid));
            let req = Request::Say { session: sid.clone(), text: text.clone(), images: Vec::new(), parent_session: None, model: None, max_rounds: None, fresh: false };
            let res = dispatch(req, &sh);
            if let Some(flag) = stop_typing { flag.store(true, Ordering::Relaxed); }
            match res {
                Ok(res) => if let Some((base, tok, cid)) = tg.or_else(|| sh.resolve_telegram_chat(&sid)) {
                    let files: Vec<String> = res["files"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect();
                    let _ = telegram::deliver_proactive(&base, &tok, cid, res["reply"].as_str().unwrap_or("").trim(), &files);
                },
                Err(err) => {
                    eprintln!("handoff resume for '{sid}' failed: {err:#}");
                    if let Some((base, tok, cid)) = tg.or_else(|| sh.resolve_telegram_chat(&sid)) {
                        let _ = telegram::send_proactive_text(&base, &tok, cid, &format!("Handoff resume error: {err:#}"));
                    }
                }
            }
        }))
    }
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
            let res = match env.request {
                Request::Handoff { mode, name, cdp, ttl, session } => {
                    let hook = shared.handoff_done_hook(session.as_deref(), &mode, name.as_deref());
                    match shared.handoff_hub.register(&mode, name.as_deref(), cdp.as_deref(), ttl.unwrap_or(300), hook) {
                        Ok(Some((url, expires_in_s))) => Ok(json!({ "ready": true, "url": url, "mode": mode, "expires_in_s": expires_in_s })),
                        Ok(None) => Ok(json!({ "ready": false })),
                        Err(err) => Err(err),
                    }
                }
                other => dispatch_with_cancel(other, shared, cancel_ov),
            };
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
        Request::Handoff { mode, name, cdp, ttl, .. } => match shared.handoff_hub.register(&mode, name.as_deref(), cdp.as_deref(), ttl.unwrap_or(300), None)? {
            Some((url, expires_in_s)) => Ok(json!({ "ready": true, "url": url, "mode": mode, "expires_in_s": expires_in_s })),
            None => Ok(json!({ "ready": false })),
        },
        Request::Ping => Ok(json!({ "ok": true, "model": shared.provider.model })),
        Request::Consolidate { session } => {
            let _guard = shared.consolidate_lock.lock().unwrap();
            let summary = memory::consolidate(&shared.state_dir, &shared.provider, &shared.options, session.as_deref(), &shared.active_sessions(), "manual", Some(shared))?;
            Ok(json!({ "summary": summary }))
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
            if let Some(m) = model_ov.as_deref().map(str::trim).filter(|s| !s.is_empty()) { provider = provider.resolve_override(m)?; }
            let mut opts = shared.options.clone();
            if let Some(cap) = max_rounds { opts.max_rounds = cap.clamp(1, 1000); }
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
