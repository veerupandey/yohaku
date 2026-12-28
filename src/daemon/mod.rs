mod wake;
#[cfg(test)]
mod tests;

use crate::{agent::{self, AgentOptions}, chrome_cdp, handoff, memory, model::ProviderConfig, schedule, session::{self, env_str, read_json, write_json, SessionPaths}, telegram};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::{HashMap, HashSet, VecDeque}, fs, io::{BufRead, BufReader, ErrorKind, Write}, net::{TcpListener, TcpStream}, ops::Deref, path::{Path, PathBuf}, sync::{atomic::{AtomicBool, Ordering}, Arc, Mutex}, thread, time::{Duration, Instant}};
use wake::{run_say, spawn_detached_say, spawn_disconnect_watcher};

#[cfg(unix)]
static SHUTDOWN: AtomicBool = AtomicBool::new(false);
#[cfg(unix)]
extern "C" fn handle_shutdown_signal(_: libc::c_int) { SHUTDOWN.store(true, Ordering::SeqCst); }

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonInfo { pub port: u16, pub token: String, pub pid: u32 }
#[derive(Debug, Deserialize)]
struct Envelope { token: String, #[serde(flatten)] request: Request }

pub(super) struct PendingAsk {
    pub(super) session: String, pub(super) question: String, pub(super) options: Vec<String>,
    pub(super) expires_at: Instant, pub(super) chat_id: i64, pub(super) message_id: i64,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Request {
    Say {
        session: String, text: String, #[serde(default)] images: Vec<String>,
        #[serde(default)] parent_session: Option<String>, #[serde(default)] model: Option<String>,
        #[serde(default)] max_rounds: Option<usize>, #[serde(default)] fresh: bool,
        #[serde(default)] workspace: Option<String>, #[serde(default)] detach: bool,
        #[serde(default)] control: Option<String>, #[serde(default)] route: Option<String>, #[serde(default)] route_mode: Option<String>,
    },
    Stop { #[serde(default)] session: String, #[serde(default)] all: bool },
    Reset { session: String },
    Rewind { session: String, #[serde(default)] to: Option<usize>, #[serde(default)] nogood: Option<String>, #[serde(default)] apply: bool },
    Consolidate { #[serde(default)] session: Option<String> },
    React { session: String, emoji: String },
    Notify { session: String, #[serde(default)] text: String, #[serde(default)] files: Vec<String> },
    Handoff { mode: String, #[serde(default)] name: Option<String>, #[serde(default)] cdp: Option<String>, #[serde(default)] ttl: Option<u64>, #[serde(default)] session: Option<String> },
    Ask { session: String, question: String, options: Vec<String>, #[serde(default)] ttl: Option<u64> },
    Emit { session: String, #[serde(default)] source: String, #[serde(default)] text: String, #[serde(default)] files: Vec<String> },
    Status { #[serde(default)] session: Option<String> },
    Tail { #[serde(default)] session: Option<String>, #[serde(default)] limit: Option<usize> },
    ScheduleAdd { session: String, prompt: String, #[serde(default)] id: Option<String>, #[serde(default)] in_s: Option<u64>, #[serde(default)] every_s: Option<u64>, #[serde(default)] when: Option<String>, #[serde(default)] workspace: Option<String> },
    ScheduleRemove { id: String },
    Ping,
}

#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Response { Ok { data: Value }, Error { message: String } }

pub struct Shared {
    pub state_dir: PathBuf, pub providers_dir: PathBuf, pub provider: ProviderConfig, pub options: AgentOptions,
    pub handoff_hub: Arc<handoff::HandoffHub>, pub consolidate_lock: Mutex<()>, pub schedule_lock: Mutex<()>,
    token: String, session_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    pub(super) active_cancels: Mutex<HashMap<String, Arc<AtomicBool>>>, pub(super) detached_sessions: Mutex<HashSet<String>>,
    pub(super) steer_queues: Mutex<HashMap<String, agent::SteerQueue>>, pub(super) child_sessions: Mutex<HashMap<String, HashSet<String>>>,
    pub(super) session_depths: Mutex<HashMap<String, usize>>, telegram_auth: Mutex<Option<(String, String)>>,
    telegram_targets: Mutex<HashMap<String, (i64, i64)>>, pub(super) telegram_model_override: Mutex<(Option<String>, Option<String>)>,
    pub(super) pending_asks: Mutex<HashMap<String, PendingAsk>>, pub(super) events_lock: Mutex<()>,
    pub(super) draining_events: Mutex<HashSet<String>>, pub(super) claimed_events: Mutex<HashSet<PathBuf>>,
    pub(super) steer_claims: Mutex<HashMap<String, Vec<PathBuf>>>, event_log: Mutex<VecDeque<(u64, String, String)>>,
}

impl Shared {
    pub fn new(state_dir: PathBuf, provider: ProviderConfig, options: AgentOptions, token: String) -> Self {
        Self {
            handoff_hub: Arc::new(handoff::HandoffHub::new(state_dir.clone())),
            state_dir, providers_dir: crate::model::providers_dir(), provider, options, token, consolidate_lock: Mutex::default(), schedule_lock: Mutex::default(),
            session_locks: Mutex::default(), active_cancels: Mutex::default(), detached_sessions: Mutex::default(),
            steer_queues: Mutex::default(), child_sessions: Mutex::default(), session_depths: Mutex::default(),
            telegram_auth: Mutex::default(), telegram_targets: Mutex::default(), telegram_model_override: Mutex::default(),
            pending_asks: Mutex::default(), events_lock: Mutex::default(), draining_events: Mutex::default(),
            claimed_events: Mutex::default(), steer_claims: Mutex::default(), event_log: Mutex::default(),
        }
    }

    pub fn log_event(&self, session: &str, msg: &str) {
        let mut g = self.event_log.lock().unwrap();
        if g.len() >= 200 { g.pop_front(); }
        g.push_back((session::now_ms(), session.to_owned(), msg.to_owned()));
    }

    pub fn set_telegram_auth(&self, api_base: String, token: String) { *self.telegram_auth.lock().unwrap() = Some((api_base, token)); }
    pub fn set_telegram_model_override(&self, ov: Option<String>) { let p = crate::model::active_profile_in(&self.providers_dir, ov.as_deref()); self.set_telegram_model_state(ov, p); }
    pub fn set_telegram_model_state(&self, ov: Option<String>, profile: Option<String>) { *self.telegram_model_override.lock().unwrap() = (ov, profile); }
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

    pub(super) fn is_telegram_session(&self, session: &str) -> bool {
        let sid = session::sanitize_session_id(session);
        sid == "telegram" || sid.starts_with("tg-") || self.telegram_targets.lock().unwrap().contains_key(&sid)
    }

    pub fn try_steer(&self, session: &str, text: String, images: Vec<String>) -> bool { self.try_steer_with_acks(session, text, images, Vec::new(), None) }

    pub fn try_steer_with_ack(&self, session: &str, text: String, images: Vec<String>) -> Option<std::sync::mpsc::Receiver<()>> {
        let (tx, rx) = std::sync::mpsc::channel();
        self.try_steer_with_acks(session, text, images, Vec::new(), Some(tx)).then_some(rx)
    }

    pub(super) fn try_steer_with_acks(&self, session: &str, text: String, images: Vec<String>, ack_items: Vec<(PathBuf, String)>, adopted: Option<std::sync::mpsc::Sender<()>>) -> bool {
        let sid = session::sanitize_session_id(session);
        let queues = self.steer_queues.lock().unwrap();
        let Some(q) = queues.get(&sid) else { return false };
        if !ack_items.is_empty() { self.steer_claims.lock().unwrap().entry(sid).or_default().extend(ack_items.iter().map(|(p, _)| p.clone())); }
        q.lock().unwrap().push_back(agent::SteerMessage { text, images, ack_items, adopted });
        true
    }

    pub(super) fn attach_steer_queue(&self, session: &str) -> agent::SteerQueue {
        let q: agent::SteerQueue = Arc::new(Mutex::new(VecDeque::new()));
        self.steer_queues.lock().unwrap().insert(session.to_owned(), q.clone());
        q
    }

    pub(super) fn detach_steer_queue_keeping_claims(&self, session: &str) -> (Vec<agent::SteerMessage>, Vec<PathBuf>) {
        let drained = self.steer_queues.lock().unwrap().remove(session).map(|q| q.lock().unwrap().drain(..).collect()).unwrap_or_default();
        let claims = self.steer_claims.lock().unwrap().remove(session).unwrap_or_default();
        (drained, claims)
    }

    pub(super) fn register_turn<'a>(&'a self, session: &str, parent: Option<&str>, flag: Arc<AtomicBool>) -> Result<TurnGuard<&'a Shared>> {
        self.register_turn_with_limits(session, parent, flag, session::env_parse("YOHAKU_MAX_SUBAGENT_DEPTH", 1), session::env_parse("YOHAKU_MAX_SUBAGENTS", 6))
    }

    pub(super) fn register_detached_turn(self: &Arc<Self>, session: &str, parent: Option<&str>, flag: Arc<AtomicBool>) -> Result<TurnGuard<Arc<Shared>>> {
        let parent = self.reserve_turn_slot(session, parent, flag.clone(), session::env_parse("YOHAKU_MAX_SUBAGENT_DEPTH", 1), session::env_parse("YOHAKU_MAX_SUBAGENTS", 6), true)?;
        Ok(TurnGuard { shared: self.clone(), session: session.to_owned(), parent, flag })
    }

    fn register_turn_with_limits<'a>(&'a self, session: &str, parent: Option<&str>, flag: Arc<AtomicBool>, max_depth: usize, max_children: usize) -> Result<TurnGuard<&'a Shared>> {
        let parent = self.reserve_turn_slot(session, parent, flag.clone(), max_depth, max_children, false)?;
        Ok(TurnGuard { shared: self, session: session.to_owned(), parent, flag })
    }

    pub(super) fn cancel_tree(&self, root: &str, include_root: bool, include_detached: bool) -> Vec<String> {
        let detached = (!include_detached).then(|| self.detached_sessions.lock().unwrap().clone());
        let targets = {
            let graph = self.child_sessions.lock().unwrap();
            let (mut seen, mut q, mut out) = (HashSet::from([root.to_owned()]), VecDeque::from([root.to_owned()]), include_root.then(|| root.to_owned()).into_iter().collect::<Vec<_>>());
            while let Some(curr) = q.pop_front() {
                for child in graph.get(&curr).into_iter().flatten() {
                    if !detached.as_ref().is_some_and(|d| d.contains(child)) && seen.insert(child.clone()) { out.push(child.clone()); q.push_back(child.clone()); }
                }
            }
            out
        };
        let cancels = self.active_cancels.lock().unwrap();
        targets.into_iter().filter(|id| cancels.get(id).is_some_and(|f| { f.store(true, Ordering::Relaxed); true })).collect()
    }

    pub fn cancel(&self, session: &str) -> Vec<String> { self.cancel_tree(session, true, true) }
    pub fn cancel_all(&self) -> Vec<String> { let mut s: Vec<_> = self.active_cancels.lock().unwrap().iter().map(|(id, f)| { f.store(true, Ordering::Relaxed); id.clone() }).collect(); s.sort(); s }
}

pub(super) struct TurnGuard<S: Deref<Target = Shared>> { shared: S, session: String, parent: Option<String>, flag: Arc<AtomicBool> }
impl<S: Deref<Target = Shared>> Drop for TurnGuard<S> { fn drop(&mut self) { self.shared.unregister_turn(&self.session, self.parent.as_deref(), &self.flag); } }

pub fn daemon_info_path(state_dir: &Path) -> PathBuf { state_dir.join("daemon.json") }

pub fn serve(state_dir: PathBuf, port: u16, provider: ProviderConfig, options: AgentOptions, enable_telegram: bool) -> Result<()> {
    fs::create_dir_all(&state_dir)?;
    let listener = TcpListener::bind(("127.0.0.1", port)).with_context(|| format!("bind 127.0.0.1:{port}"))?;
    let (actual_port, token) = (listener.local_addr()?.port(), session::random_token());
    write_json(&daemon_info_path(&state_dir), &DaemonInfo { port: actual_port, token: token.clone(), pid: std::process::id() }, true)?;

    let chrome = chrome_cdp::discover(Some(&state_dir), options.chrome_cdp.as_deref(), options.chrome_data_dir.as_deref());
    eprintln!("Yohaku ready on 127.0.0.1:{actual_port}\n  model: {} ({:?})\n  state: {}", provider.model, provider.protocol, state_dir.display());
    eprintln!("  chrome CDP: {}", chrome.as_ref().map_or("none detected", |e| e.ws_url.as_str()));

    let shared = Arc::new(Shared::new(state_dir.clone(), provider, options, token));
    if enable_telegram {
        if let Some(bot_token) = env_str("TELEGRAM_BOT_TOKEN") {
            let (owner, sh, st) = (env_str("TELEGRAM_OWNER_ID"), shared.clone(), state_dir.clone());
            thread::Builder::new().name("yohaku-telegram".into()).spawn(move || telegram::run_forever(bot_token, owner, &st, sh))?;
        }
    }
    let (st, sh) = (state_dir.clone(), shared.clone());
    thread::Builder::new().name("yohaku-schedule".into()).spawn(move || schedule::run_ticker(&st, &sh))?;
    let sh = shared.clone();
    thread::Builder::new().name("yohaku-memory".into()).spawn(move || memory::run_idle_ticker(&state_dir, &sh))?;

    #[cfg(unix)]
    unsafe {
        SHUTDOWN.store(false, Ordering::SeqCst);
        libc::signal(libc::SIGINT, handle_shutdown_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGTERM, handle_shutdown_signal as *const () as libc::sighandler_t);
    }
    let _ = listener.set_nonblocking(true);
    loop {
        #[cfg(unix)]
        if SHUTDOWN.load(Ordering::SeqCst) {
            eprintln!("Yohaku shutting down cleanly...");
            shared.cancel_all();
            shared.handoff_hub.shutdown();
            let deadline = Instant::now() + Duration::from_secs(2);
            while !shared.active_sessions().is_empty() && Instant::now() < deadline { thread::sleep(Duration::from_millis(25)); }
            break;
        }
        match listener.accept() {
            Ok((stream, _)) => {
                let _ = stream.set_nonblocking(false);
                let sh = shared.clone();
                thread::spawn(move || { if let Err(err) = handle_connection(stream, &sh) { eprintln!("client error: {err:#}"); } });
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(60)),
            Err(_) => break,
        }
    }
    Ok(())
}

pub fn call(state_dir: &Path, payload: &Value) -> Result<Value> {
    let info: DaemonInfo = serde_json::from_str(&fs::read_to_string(daemon_info_path(state_dir)).context("daemon is not running (no daemon.json)")?)?;
    call_addr(info.port, &info.token, payload)
}

pub fn call_addr(port: u16, token: &str, payload: &Value) -> Result<Value> {
    let mut stream = TcpStream::connect_timeout(&format!("127.0.0.1:{port}").parse()?, Duration::from_secs(2)).with_context(|| format!("connect to 127.0.0.1:{port}"))?;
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
            let (done_flag, cancel_ov) = match &env.request {
                Request::Say { session, detach: false, .. } => spawn_disconnect_watcher(&stream, shared, session),
                _ => (None, None),
            };
            let res = match env.request {
                Request::Handoff { mode, name, cdp, ttl, session } => {
                    let hook = shared.handoff_done_hook(session.as_deref(), &mode, name.as_deref());
                    shared.register_handoff(&mode, name.as_deref(), cdp.as_deref(), ttl, hook)
                }
                Request::Ask { session, question, options, ttl } => shared.start_ask(&session, question, options, ttl),
                Request::Emit { session, source, text, files } => shared.emit_external_event(&session, source, text, files),
                Request::Say { session, text, images, parent_session, model, max_rounds, fresh, workspace, detach: true, control, route, route_mode } => {
                    spawn_detached_say(shared, session, text, images, parent_session, model, max_rounds, fresh, workspace, control, route, route_mode)
                }
                other => dispatch_with_cancel(other, shared, cancel_ov),
            };
            if let Some(d) = done_flag { d.store(true, Ordering::Relaxed); }
            match res { Ok(data) => Response::Ok { data }, Err(err) => Response::Error { message: format!("{err:#}") } }
        }
        Ok(_) => Response::Error { message: "unauthorized daemon token".into() },
        Err(err) => Response::Error { message: format!("invalid request: {err}") },
    };
    writeln!(stream, "{}", serde_json::to_string(&response)?)?;
    stream.flush()?;
    Ok(())
}

pub fn status_snapshot(state_dir: &Path, session: Option<&str>, active: &[String], model: Option<&str>) -> Value {
    if let Some(raw) = session.map(str::trim).filter(|s| !s.is_empty()) {
        let p = SessionPaths::from_root(state_dir, raw);
        json!({"session": p.session_id, "running": active.iter().any(|a| a == &p.session_id), "meter": p.load_meter(), "turn_state": read_json::<Value>(&p.turn_state_path()), "last_turn": read_json::<Value>(&p.last_turn_path())})
    } else {
        let mut out = json!({"active": active, "sessions": session::list_sessions(state_dir).unwrap_or_default()});
        if let Some(m) = model { out["model"] = json!(m); } else { out["daemon"] = json!("stopped"); }
        out
    }
}

pub fn dispatch(req: Request, shared: &Shared) -> Result<Value> { dispatch_with_cancel(req, shared, None) }

fn dispatch_with_cancel(req: Request, shared: &Shared, external_cancel: Option<Arc<AtomicBool>>) -> Result<Value> {
    match req {
        Request::React { session, emoji } => {
            let target = shared.telegram_targets.lock().unwrap().get(&session::sanitize_session_id(&session)).copied();
            match (shared.telegram_auth.lock().unwrap().clone(), target) {
                (Some((base, tok)), Some((cid, mid))) => Ok(json!({ "ok": true, "emoji": telegram::send_reaction(&base, &tok, cid, mid, &emoji)? })),
                _ => Ok(json!({ "ok": false, "reason": "no active Telegram message for this session" })),
            }
        }
        Request::Notify { session, text, files } => {
            let (base, tok, cid) = shared.resolve_telegram_chat(&session).context("no Telegram chat configured")?;
            telegram::deliver_proactive(&base, &tok, cid, &text, &files)?;
            Ok(json!({ "ok": true, "files": files.len() }))
        }
        Request::Handoff { mode, name, cdp, ttl, .. } => shared.register_handoff(&mode, name.as_deref(), cdp.as_deref(), ttl, None),
        Request::Ask { .. } | Request::Emit { .. } => bail!("use daemon socket for ask/emit"),
        Request::Status { session } => Ok(status_snapshot(&shared.state_dir, session.as_deref(), &shared.active_sessions(), Some(&shared.provider.model))),
        Request::Tail { session, limit } => {
            let filt = session.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(session::sanitize_session_id);
            let items: Vec<Value> = shared.event_log.lock().unwrap().iter().rev()
                .filter(|(_, s, _)| filt.as_deref().is_none_or(|f| f == s)).take(limit.unwrap_or(30).clamp(1, 200))
                .map(|(ts, s, m)| json!({"ts_ms": ts, "session": s, "message": m})).collect::<Vec<_>>().into_iter().rev().collect();
            Ok(json!({"events": items}))
        }
        Request::ScheduleAdd { session, prompt, id, in_s, every_s, when, workspace } => { let _g = shared.schedule_lock.lock().unwrap(); Ok(serde_json::to_value(schedule::add(&shared.state_dir, id.as_deref(), &session, &prompt, in_s, every_s, when.as_deref(), workspace.as_deref())?)?) }
        Request::ScheduleRemove { id } => { let _g = shared.schedule_lock.lock().unwrap(); Ok(json!({"removed": schedule::remove(&shared.state_dir, &id)?})) }
        Request::Ping => Ok(json!({ "ok": true, "model": shared.provider.model, "protocol": format!("{:?}", shared.provider.protocol), "effort": shared.provider.effort })),
        Request::Consolidate { session } => { let _g = shared.consolidate_lock.lock().unwrap(); Ok(json!({ "summary": memory::consolidate(&shared.state_dir, &shared.provider, &shared.options, session.as_deref(), &shared.active_sessions(), "manual", Some(shared))? })) }
        Request::Stop { session, all } => {
            let cancelled = if all { shared.cancel_all() } else { shared.cancel(&session::sanitize_session_id(&session)) };
            Ok(json!({ "all": all, "session": session, "stopped": !cancelled.is_empty(), "cancelled": cancelled }))
        }
        Request::Reset { session } => {
            let paths = SessionPaths::from_root(&shared.state_dir, &session);
            let lock = shared.session_lock(&paths.session_id);
            let _g = lock.lock().unwrap();
            paths.ensure_dirs()?; paths.reset()?;
            Ok(json!({ "session": paths.session_id, "reset": true }))
        }
        Request::Rewind { session, to, nogood, apply } => {
            let paths = SessionPaths::from_root(&shared.state_dir, &session);
            if !apply {
                return crate::control::rewind_session(&paths, to, nogood.as_deref(), false);
            }
            if shared.active_cancels.lock().unwrap().contains_key(&paths.session_id) {
                bail!("session '{}' is currently running; stop it first before rewinding", paths.session_id);
            }
            let lock = shared.session_lock(&paths.session_id);
            let _g = lock.lock().unwrap();
            if shared.active_cancels.lock().unwrap().contains_key(&paths.session_id) {
                bail!("session '{}' is currently running; stop it first before rewinding", paths.session_id);
            }
            crate::control::rewind_session(&paths, to, nogood.as_deref(), true)
        }
        Request::Say { session, text, images, parent_session, model, max_rounds, fresh, workspace, control, route, route_mode, .. } => run_say(shared, session, text, images, parent_session, model, max_rounds, fresh, workspace, control, route, route_mode, external_cancel),
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool { a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0 }
