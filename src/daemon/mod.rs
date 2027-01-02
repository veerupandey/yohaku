pub mod turns;
mod wake;
#[cfg(test)]
mod tests;

use crate::{
    agent::{self, AgentOptions}, chrome_cdp, config, control::acquire_flock, handoff, memory,
    model::ProviderConfig, schedule,
    session::{self, read_json, write_json, SessionPaths},
    telegram::{self, TelegramRuntime, TelegramState},
};
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet, VecDeque}, fs,
    io::{BufRead, BufReader, ErrorKind, Read, Write},
    net::{Shutdown, SocketAddr, TcpListener, TcpStream}, ops::Deref,
    path::{Path, PathBuf},
    sync::{atomic::{AtomicBool, Ordering}, mpsc, Arc, Mutex},
    thread, time::{Duration, Instant},
};
use turns::TurnRegistry;
use wake::{run_say_with_acks, spawn_detached_say, spawn_disconnect_watcher, try_lock_session, SayArgs};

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

#[derive(Debug, Default, Deserialize)]
pub struct SayRequest {
    #[serde(default)] pub request_id: Option<String>,
    pub session: String,
    pub text: String,
    #[serde(default)] pub images: Vec<String>,
    #[serde(default)] pub parent_session: Option<String>,
    #[serde(default)] pub model: Option<String>,
    #[serde(default)] pub max_rounds: Option<usize>,
    #[serde(default)] pub fresh: bool,
    #[serde(default)] pub workspace: Option<String>,
    #[serde(default)] pub detach: bool,
    #[serde(default)] pub route: Option<String>,
    #[serde(default)] pub route_mode: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Request {
    Say(SayRequest),
    Stop { #[serde(default)] session: String, #[serde(default)] all: bool },
    TurnProgress { request_id: String },
    Reset { session: String },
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
    TelegramStatus,
    TelegramConfigure,
    TelegramPairBegin,
    TelegramDisconnect,
    Ping,
}

#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Response { Ok { data: Value }, Error { message: String } }

pub struct Shared {
    pub state_dir: PathBuf, pub providers_dir: PathBuf, pub config_path: Option<PathBuf>,
    pub provider: ProviderConfig, pub options: AgentOptions,
    pub handoff_hub: Arc<handoff::HandoffHub>, pub consolidate_lock: Mutex<()>,
    token: String, session_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    pub(super) turns: Mutex<TurnRegistry>,
    pub(super) steer_queues: Mutex<HashMap<String, agent::SteerQueue>>,
    /// Single authoritative mutex for ALL Telegram state, transport auth, targets, and pairing.
    pub tg: Mutex<TelegramRuntime>,
    tg_reconfig: Mutex<Option<mpsc::Sender<()>>>,
    tg_enabled: AtomicBool,
    pub(super) pending_asks: Mutex<HashMap<String, PendingAsk>>, pub(super) events_lock: Mutex<()>,
    pub(super) draining_events: Mutex<HashSet<String>>, pub(super) claimed_events: Mutex<HashSet<PathBuf>>,
    pub(super) steer_claims: Mutex<HashMap<String, Vec<PathBuf>>>, event_log: Mutex<VecDeque<(u64, String, String)>>,
}

impl Shared {
    pub fn new(state_dir: PathBuf, provider: ProviderConfig, mut options: AgentOptions, token: String) -> Self {
        options.daemon_active = true;
        let tg = telegram::pairing::load_and_reconcile(&state_dir, None, None, None, None)
            .map(|(state, _)| TelegramRuntime { state, loaded: true, ..Default::default() })
            .unwrap_or_default();
        Self {
            handoff_hub: Arc::new(handoff::HandoffHub::new(state_dir.clone())),
            state_dir, providers_dir: crate::model::providers_dir(), config_path: None,
            provider, options, token, consolidate_lock: Mutex::default(),
            session_locks: Mutex::default(), turns: Mutex::default(), steer_queues: Mutex::default(),
            tg: Mutex::new(tg), tg_reconfig: Mutex::default(), tg_enabled: AtomicBool::new(true),
            pending_asks: Mutex::default(), events_lock: Mutex::default(), draining_events: Mutex::default(),
            claimed_events: Mutex::default(), steer_claims: Mutex::default(), event_log: Mutex::default(),
        }
    }

    pub fn log_event(&self, session: &str, msg: &str) {
        let mut g = self.event_log.lock().unwrap();
        if g.len() >= 200 { g.pop_front(); }
        g.push_back((session::now_ms(), session.to_owned(), msg.to_owned()));
    }

    /// Transactional Telegram state update: stages persistent changes against immutable runtime,
    /// durably saves `telegram.json`, and commits persistent + live runtime mutations ONLY on disk success.
    pub fn tg_mutate<R>(&self, stage: impl FnOnce(&TelegramRuntime, &mut TelegramState) -> Result<(bool, R)>) -> Result<R> {
        self.tg_mutate_commit(stage, |_, _| {})
    }

    pub fn tg_mutate_commit<R>(&self, stage: impl FnOnce(&TelegramRuntime, &mut TelegramState) -> Result<(bool, R)>, commit: impl FnOnce(&mut TelegramRuntime, &R)) -> Result<R> {
        let mut tg = self.tg.lock().unwrap();
        if !tg.loaded && telegram::pairing::state_path(&self.state_dir).exists() {
            let (st, _) = telegram::pairing::load_and_reconcile(&self.state_dir, None, None, None, None)?;
            tg.state = st;
            tg.loaded = true;
        }
        let mut next = tg.state.clone();
        let (persist, out) = stage(&tg, &mut next)?;
        if persist {
            telegram::pairing::save_state(&self.state_dir, &next)?;
            tg.state = next;
            tg.loaded = true;
            commit(&mut tg, &out);
        }
        Ok(out)
    }

    #[cfg(test)]
    pub fn set_telegram_auth(&self, api_base: String, token: String) { self.tg.lock().unwrap().auth = Some((api_base, token)); }
    pub fn clear_telegram_binding(&self) {
        { let mut tg = self.tg.lock().unwrap(); tg.auth = None; tg.targets.clear(); }
        self.clear_pending_asks();
    }
    pub fn clear_pending_asks(&self) { self.pending_asks.lock().unwrap().clear(); }
    pub fn notify_telegram_reconfigure(&self) { if let Some(tx) = self.tg_reconfig.lock().unwrap().as_ref() { let _ = tx.send(()); } }

    #[cfg(test)]
    pub fn set_telegram_model_override(&self, ov: Option<String>) { let p = crate::model::active_profile_in(&self.providers_dir, ov.as_deref()); self.set_telegram_model_state(ov, p); }
    #[cfg(test)]
    pub fn set_telegram_model_state(&self, ov: Option<String>, profile: Option<String>) { let mut tg = self.tg.lock().unwrap(); tg.state.model_override = ov; tg.state.model_profile = profile; }
    pub fn telegram_model_state(&self) -> (Option<String>, Option<String>) { let tg = self.tg.lock().unwrap(); (tg.state.model_override.clone(), tg.state.model_profile.clone()) }
    pub fn set_telegram_target(&self, session: &str, chat_id: i64, message_id: i64) { self.tg.lock().unwrap().targets.insert(session::sanitize_session_id(session), (chat_id, message_id)); }
    pub fn resolve_telegram_send_ctx(&self, session: &str) -> Option<telegram::TelegramSendCtx> { self.tg.lock().unwrap().resolve_send_ctx(session) }
    pub fn send_telegram(&self, ctx: &telegram::TelegramSendCtx, session: &str, text: &str, files: &[String]) -> Result<()> {
        telegram::deliver_proactive(&ctx.api_base, &ctx.token, ctx.chat_id, text, files, &mut |ids| self.record_telegram_messages(ctx, session, ids))
    }
    pub fn record_telegram_messages(&self, ctx: &telegram::TelegramSendCtx, session: &str, ids: &[i64]) {
        if ids.is_empty() { return; }
        if let Err(e) = self.tg_mutate(|tg, next| {
            let live = tg.gen == ctx.gen
                && tg.state.epoch == ctx.epoch
                && tg.auth.as_ref().is_some_and(|(_, t)| t == &ctx.token)
                && next.owner.is_some_and(|o| o.chat_id == ctx.chat_id);
            if !live { return Ok((false, ())); }
            Ok((next.remember_messages(ids, session), ()))
        }) {
            eprintln!("Telegram message route save failed: {e:#}");
        }
    }

    pub fn session_lock(&self, session: &str) -> Arc<Mutex<()>> { self.session_locks.lock().unwrap().entry(session::sanitize_session_id(session)).or_default().clone() }
    pub fn active_sessions(&self) -> Vec<String> { self.turns.lock().unwrap().active_sessions() }
    pub fn is_steerable(&self, session: &str) -> bool { self.steer_queues.lock().unwrap().contains_key(&session::sanitize_session_id(session)) }

    pub(super) fn is_telegram_session(&self, session: &str) -> bool {
        let sid = session::sanitize_session_id(session);
        sid == "telegram" || sid.starts_with("tg-") || self.tg.lock().unwrap().targets.contains_key(&sid)
    }

    #[cfg(test)]
    pub fn try_steer(&self, session: &str, text: String, images: Vec<String>) -> bool { self.try_steer_with_acks(session, text, images, Vec::new(), None) }
    pub fn try_steer_with_ack(&self, session: &str, text: String, images: Vec<String>) -> Option<mpsc::Receiver<()>> {
        let (tx, rx) = mpsc::channel();
        self.try_steer_with_acks(session, text, images, Vec::new(), Some(tx)).then_some(rx)
    }
    pub(super) fn try_steer_with_acks(&self, session: &str, text: String, images: Vec<String>, ack_items: Vec<(PathBuf, String)>, adopted: Option<mpsc::Sender<()>>) -> bool {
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

    fn subagent_limits() -> (usize, usize) { (session::env_parse("YOHAKU_MAX_SUBAGENT_DEPTH", 1), session::env_parse("YOHAKU_MAX_SUBAGENTS", 6)) }

    pub(super) fn register_turn<S: Deref<Target = Shared>>(holder: S, rid: String, expected_gen: Option<u64>, session: &str, parent: Option<&str>, flag: Arc<AtomicBool>, detached: bool) -> Result<TurnGuard<S>> {
        let (md, mc) = Self::subagent_limits();
        let gen = holder.turns.lock().unwrap().activate(&rid, expected_gen, session, parent, flag, md, mc, detached)?;
        Ok(TurnGuard { shared: holder, rid, gen, session: session::sanitize_session_id(session) })
    }
    #[cfg(test)]
    fn register_turn_with_limits<'a>(&'a self, session: &str, parent: Option<&str>, flag: Arc<AtomicBool>, max_depth: usize, max_children: usize) -> Result<TurnGuard<&'a Shared>> {
        let rid = TurnRegistry::gen_rid();
        let gen = self.turns.lock().unwrap().activate(&rid, None, session, parent, flag, max_depth, max_children, false)?;
        Ok(TurnGuard { shared: self, rid, gen, session: session::sanitize_session_id(session) })
    }

    pub fn cancel(&self, session: &str) -> Vec<String> { self.turns.lock().unwrap().cancel_session(session, true) }
    pub fn cancel_all(&self) -> Vec<String> { self.turns.lock().unwrap().cancel_all() }
}

pub(super) struct TurnGuard<S: Deref<Target = Shared>> { shared: S, rid: String, gen: u64, session: String }
impl<S: Deref<Target = Shared>> Drop for TurnGuard<S> {
    fn drop(&mut self) {
        self.shared.turns.lock().unwrap().finish(&self.rid, self.gen);
        self.shared.steer_queues.lock().unwrap().remove(&self.session);
        if let Some(paths) = self.shared.steer_claims.lock().unwrap().remove(&self.session) {
            let mut c = self.shared.claimed_events.lock().unwrap();
            for p in paths { c.remove(&p); }
        }
    }
}

pub fn daemon_info_path(state_dir: &Path) -> PathBuf { state_dir.join("daemon.json") }
pub fn ping(state_dir: &Path, timeout_ms: u64) -> Option<Value> {
    call_with_timeout(state_dir, &json!({"action": "ping"}), Some(Duration::from_millis(timeout_ms))).ok()
}

/// Readiness-driven wait on the listening socket (<0.1 ms wakeup on Unix via `poll`, 4 idle ticks/s).
#[cfg(unix)]
fn wait_listener_ready(listener: &TcpListener, timeout_ms: i32) {
    use std::os::unix::io::AsRawFd;
    let mut pfd = libc::pollfd { fd: listener.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    unsafe { libc::poll(&mut pfd, 1, timeout_ms); }
}

pub fn serve(state_dir: PathBuf, port: u16, provider: ProviderConfig, options: AgentOptions, enable_telegram: bool) -> Result<()> {
    fs::create_dir_all(&state_dir)?;
    let _daemon_lock = acquire_flock(&state_dir.join(".daemon.lock"), 0, "another yohaku daemon is already running for this state directory")?;
    let listener = TcpListener::bind(("127.0.0.1", port)).with_context(|| format!("bind 127.0.0.1:{port}"))?;
    let (actual_port, token) = (listener.local_addr()?.port(), session::random_token());

    let mut sh = Shared::new(state_dir.clone(), provider, options, token.clone());
    sh.config_path = Some(config::default_config_path());
    sh.tg_enabled.store(enable_telegram, Ordering::Relaxed);
    let shared = Arc::new(sh);
    if enable_telegram {
        let (tx, rx) = mpsc::channel();
        *shared.tg_reconfig.lock().unwrap() = Some(tx);
        let (st, s2) = (state_dir.clone(), shared.clone());
        thread::Builder::new().name("yohaku-telegram".into()).spawn(move || telegram::run_supervisor(st, s2, rx))?;
    }
    let (st, s2) = (state_dir.clone(), shared.clone());
    thread::Builder::new().name("yohaku-schedule".into()).spawn(move || schedule::run_ticker(&st, &s2))?;
    let (st_m, s2) = (state_dir.clone(), shared.clone());
    thread::Builder::new().name("yohaku-memory".into()).spawn(move || memory::run_idle_ticker(&st_m, &s2))?;

    #[cfg(unix)]
    unsafe {
        SHUTDOWN.store(false, Ordering::SeqCst);
        libc::signal(libc::SIGINT, handle_shutdown_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGTERM, handle_shutdown_signal as *const () as libc::sighandler_t);
    }
    #[cfg(unix)]
    let _ = listener.set_nonblocking(true);

    // Publish daemon.json RIGHT BEFORE entering accept loop (zero startup stall on Chrome CDP probe!).
    let info_path = daemon_info_path(&state_dir);
    let my_pid = std::process::id();
    write_json(&info_path, &DaemonInfo { port: actual_port, token, pid: my_pid }, true)?;
    struct DaemonInfoGuard(PathBuf, u32);
    impl Drop for DaemonInfoGuard {
        fn drop(&mut self) { if read_json::<DaemonInfo>(&self.0).is_some_and(|i| i.pid == self.1) { let _ = fs::remove_file(&self.0); } }
    }
    let _info_guard = DaemonInfoGuard(info_path, my_pid);
    eprintln!("Yohaku ready on 127.0.0.1:{actual_port}\n  model: {} ({:?})\n  state: {}", shared.provider.model, shared.provider.protocol, state_dir.display());
    {
        let (sd, cdp, cdir) = (state_dir.clone(), shared.options.chrome_cdp.clone(), shared.options.chrome_data_dir.clone());
        thread::spawn(move || {
            if let Some(ep) = chrome_cdp::discover(Some(&sd), cdp.as_deref(), cdir.as_deref()) { eprintln!("  chrome CDP: {}", ep.ws_url); }
        });
    }

    loop {
        #[cfg(unix)]
        if SHUTDOWN.load(Ordering::SeqCst) {
            eprintln!("Yohaku shutting down cleanly...");
            *shared.tg_reconfig.lock().unwrap() = None;
            shared.cancel_all();
            shared.handoff_hub.shutdown();
            let dl = Instant::now() + Duration::from_secs(2);
            while !shared.active_sessions().is_empty() && Instant::now() < dl { thread::sleep(Duration::from_millis(25)); }
            break;
        }
        match listener.accept() {
            Ok((stream, _)) => {
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_nodelay(true);
                let s = shared.clone();
                thread::spawn(move || { if let Err(e) = handle_connection(stream, &s) { eprintln!("client error: {e:#}"); } });
            }
            #[cfg(unix)]
            Err(e) if e.kind() == ErrorKind::WouldBlock => wait_listener_ready(&listener, 250),
            Err(e) if matches!(e.kind(), ErrorKind::Interrupted | ErrorKind::ConnectionAborted) => continue,
            Err(e) => { eprintln!("daemon accept error: {e}"); thread::sleep(Duration::from_millis(50)); }
        }
    }
    Ok(())
}

pub fn load_daemon_info(state_dir: &Path) -> Result<DaemonInfo> {
    Ok(serde_json::from_str(&fs::read_to_string(daemon_info_path(state_dir)).context("daemon is not running (no daemon.json)")?)?)
}

fn connect_and_send_with(port: u16, token: &str, timeout: Option<Duration>, make_payload: impl FnOnce() -> Value) -> Result<(TcpStream, Option<Instant>)> {
    let deadline = timeout.map(|t| Instant::now() + t);
    let budget = || deadline.map(|d| d.saturating_duration_since(Instant::now()).max(Duration::from_millis(1)));
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut s = TcpStream::connect_timeout(&addr, budget().unwrap_or(Duration::from_secs(2)).min(Duration::from_secs(2))).with_context(|| format!("connect to {addr}"))?;
    let _ = s.set_nodelay(true);
    let _ = s.set_write_timeout(Some(budget().unwrap_or(Duration::from_secs(2)).min(Duration::from_secs(2))));
    let mut req = make_payload();
    if let Some(o) = req.as_object_mut() { o.insert("token".into(), json!(token)); }
    let mut wire = serde_json::to_vec(&req)?;
    wire.push(b'\n');
    s.write_all(&wire)?;
    Ok((s, deadline))
}

fn decode_reply(line: &str) -> Result<Value> {
    let mut reply: Value = serde_json::from_str(line).context("invalid JSON reply from daemon")?;
    if reply["status"].as_str() != Some("ok") { bail!("{}", reply["message"].as_str().unwrap_or("daemon error")); }
    Ok(reply["data"].take())
}

fn read_reply_line(s: TcpStream, deadline: Option<Instant>) -> Result<Value> {
    let _ = s.set_read_timeout(deadline.map(|d| d.saturating_duration_since(Instant::now()).max(Duration::from_millis(1))));
    let mut line = String::new();
    if BufReader::new(s).read_line(&mut line)? == 0 { bail!("empty reply from daemon"); }
    decode_reply(&line)
}

pub fn call(state_dir: &Path, payload: &Value) -> Result<Value> { call_with_timeout(state_dir, payload, None) }
pub fn call_with_timeout(state_dir: &Path, payload: &Value, read_timeout: Option<Duration>) -> Result<Value> {
    let info = load_daemon_info(state_dir)?;
    call_addr_with_timeout(info.port, &info.token, payload, read_timeout)
}
pub fn call_addr(port: u16, token: &str, payload: &Value) -> Result<Value> { call_addr_with_timeout(port, token, payload, None) }
pub fn call_addr_with_timeout(port: u16, token: &str, payload: &Value, read_timeout: Option<Duration>) -> Result<Value> {
    let (s, dl) = connect_and_send_with(port, token, read_timeout, || payload.clone())?;
    read_reply_line(s, dl)
}

/// Connects and sends a daemon RPC lazily (`make_payload` runs ONLY after connect succeeds — D15).
pub fn call_after_connect(state_dir: &Path, make_payload: impl FnOnce() -> Value, read_timeout: Option<Duration>) -> Result<Value> {
    let info = load_daemon_info(state_dir)?;
    let (s, dl) = connect_and_send_with(info.port, &info.token, read_timeout, make_payload)?;
    read_reply_line(s, dl)
}

/// Opens and sends a cancellable daemon `Say` RPC (D15 connect-before-consume), awaiting reply
/// with linear O(B) newline framing and TCP half-close on Ctrl-C.
pub fn call_cancellable_after_connect(state_dir: &Path, make_payload: impl FnOnce() -> Value, cancel: &AtomicBool, grace: Duration) -> Result<Option<Value>> {
    let info = load_daemon_info(state_dir)?;
    let (mut s, _) = connect_and_send_with(info.port, &info.token, None, make_payload)?;
    let _ = s.set_read_timeout(Some(Duration::from_millis(20)));

    let (mut raw, mut buf, mut cancel_at) = (Vec::with_capacity(1024), [0u8; 4096], None::<Instant>);
    loop {
        if cancel_at.is_none() && cancel.load(Ordering::Acquire) {
            cancel_at = Some(Instant::now());
            let _ = s.shutdown(Shutdown::Write);
        }
        if cancel_at.is_some_and(|t| t.elapsed() >= grace) { return Ok(None); }
        match s.read(&mut buf) {
            Ok(0) => return if raw.is_empty() { if cancel_at.is_some() { Ok(None) } else { bail!("empty reply from daemon") } } else { Ok(Some(decode_reply(String::from_utf8_lossy(&raw).lines().next().unwrap_or(""))?)) },
            Ok(n) => {
                let chunk = &buf[..n];
                if let Some(nl) = chunk.iter().position(|&b| b == b'\n') {
                    raw.extend_from_slice(&chunk[..nl]);
                    return Ok(Some(decode_reply(&String::from_utf8_lossy(&raw))?));
                }
                raw.extend_from_slice(chunk);
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted) => continue,
            Err(e) => return Err(e.into()),
        }
    }
}

struct QueueCleanup<'a>(&'a Shared, String, u64);
impl Drop for QueueCleanup<'_> { fn drop(&mut self) { self.0.turns.lock().unwrap().finish(&self.1, self.2); } }

fn handle_connection(mut stream: TcpStream, shared: &Arc<Shared>) -> Result<()> {
    const MAX_RPC_BYTES: u64 = 16 * 1024 * 1024;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut line = String::new();
    let n = BufReader::new(stream.try_clone()?.take(MAX_RPC_BYTES + 1)).read_line(&mut line)?;
    let _ = stream.set_read_timeout(None);
    if n == 0 { return Ok(()); }
    let response = if (line.len() as u64) > MAX_RPC_BYTES {
        Response::Error { message: "request exceeds 16 MiB limit".into() }
    } else {
        match serde_json::from_str::<Envelope>(&line) {
            Ok(env) if constant_time_eq(env.token.as_bytes(), shared.token.as_bytes()) => {
                let res: Result<Value> = match env.request {
                    Request::Say(mut req) if !req.detach => {
                        let rid = req.request_id.take().filter(|s| !s.trim().is_empty()).unwrap_or_else(TurnRegistry::gen_rid);
                        let cancel = Arc::new(AtomicBool::new(false));
                        let admitted = shared.turns.lock().unwrap().admit_queued(rid.clone(), &req.session, cancel.clone(), false);
                        match admitted {
                            Err(e) => Err(e),
                            Ok(gen) => {
                                let _cleanup = QueueCleanup(shared, rid.clone(), gen);
                                let done = spawn_disconnect_watcher(&stream, shared, rid.clone(), gen, cancel.clone());
                                req.request_id = Some(rid);
                                let r = run_say_with_acks(shared, SayArgs::from_req(req, Some(gen), Some(cancel)));
                                if let Some(d) = done { d.store(true, Ordering::Release); }
                                r
                            }
                        }
                    }
                    Request::Say(req) => spawn_detached_say(shared, SayArgs::from_req(req, None, None)),
                    Request::Handoff { mode, name, cdp, ttl, session } => {
                        let hook = shared.handoff_done_hook(session.as_deref(), &mode, name.as_deref());
                        shared.register_handoff(&mode, name.as_deref(), cdp.as_deref(), ttl, hook)
                    }
                    Request::Ask { session, question, options, ttl } => shared.start_ask(&session, question, options, ttl),
                    Request::Emit { session, source, text, files } => shared.emit_external_event(&session, source, text, files),
                    other => dispatch(other, shared),
                };
                match res { Ok(data) => Response::Ok { data }, Err(err) => Response::Error { message: format!("{err:#}") } }
            }
            Ok(_) => Response::Error { message: "unauthorized daemon token".into() },
            Err(err) => Response::Error { message: format!("invalid request: {err}") },
        }
    };
    let mut wire = serde_json::to_vec(&response)?;
    wire.push(b'\n');
    stream.write_all(&wire)?;
    Ok(())
}

pub fn status_snapshot(state_dir: &Path, session: Option<&str>, active: &[String], model: Option<&str>) -> Value {
    if let Some(raw) = session.map(str::trim).filter(|s| !s.is_empty()) {
        let p = SessionPaths::from_root(state_dir, raw);
        let running = active.iter().any(|a| a == &p.session_id);
        let mut ts = read_json::<Value>(&p.turn_state_path());
        if !running {
            if let Some(o) = ts.as_mut().and_then(Value::as_object_mut) { if o.get("state").and_then(Value::as_str) == Some("running") { o.insert("state".into(), json!("interrupted")); } }
        }
        json!({"session": p.session_id, "running": running, "meter": p.load_meter(), "turn_state": ts, "last_turn": read_json::<Value>(&p.last_turn_path())})
    } else {
        let mut out = json!({"active": active, "sessions": session::list_sessions(state_dir).unwrap_or_default()});
        if let Some(m) = model { out["model"] = json!(m); } else { out["daemon"] = json!("stopped"); }
        out
    }
}

pub fn dispatch(req: Request, shared: &Shared) -> Result<Value> {
    match req {
        Request::React { session, emoji } => {
            let info = { let tg = shared.tg.lock().unwrap(); tg.auth.clone().zip(tg.targets.get(&session::sanitize_session_id(&session)).copied()) };
            match info {
                Some(((base, tok), (cid, mid))) => Ok(json!({ "ok": true, "emoji": telegram::send_reaction(&base, &tok, cid, mid, &emoji)? })),
                None => Ok(json!({ "ok": false, "reason": "no active Telegram message for this session" })),
            }
        }
        Request::Notify { session, text, files } => {
            let ctx = shared.resolve_telegram_send_ctx(&session).context("no Telegram chat configured")?;
            shared.send_telegram(&ctx, &session, &text, &files)?;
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
        Request::ScheduleAdd { session, prompt, id, in_s, every_s, when, workspace } => Ok(serde_json::to_value(schedule::add(&shared.state_dir, id.as_deref(), &session, &prompt, in_s, every_s, when.as_deref(), workspace.as_deref())?)?),
        Request::ScheduleRemove { id } => Ok(json!({"removed": schedule::remove(&shared.state_dir, &id)?})),
        Request::Ping => Ok(json!({"ok": true, "model": shared.provider.model, "protocol": format!("{:?}", shared.provider.protocol), "effort": shared.provider.effort, "telegram_enabled": shared.tg_enabled.load(Ordering::Relaxed), "capabilities": ["telegram_control_v1", "scoped_cancel_v1", "turn_progress_v1"]})),
        Request::Consolidate { session } => { let _g = shared.consolidate_lock.lock().unwrap(); Ok(json!({ "summary": memory::consolidate(&shared.state_dir, &shared.provider, &shared.options, session.as_deref(), &shared.active_sessions(), "manual", Some(shared))? })) }
        Request::Stop { session, all } => {
            let cancelled = if all { shared.cancel_all() } else { shared.cancel(&session::sanitize_session_id(&session)) };
            Ok(json!({ "all": all, "session": session, "stopped": !cancelled.is_empty(), "cancelled": cancelled }))
        }
        Request::TurnProgress { request_id } => {
            let snap = shared.turns.lock().unwrap().snapshot(&request_id);
            Ok(turns::build_progress_json(snap, &shared.state_dir))
        }
        Request::TelegramStatus => {
            let cfg = telegram::read_configured_token().is_some();
            Ok(serde_json::to_value(shared.tg.lock().unwrap().status(cfg, Instant::now()))?)
        }
        Request::TelegramConfigure => {
            ensure!(shared.tg_enabled.load(Ordering::Relaxed), "daemon started with --no-telegram; restart without --no-telegram");
            let tok = telegram::read_configured_token().context("TELEGRAM_BOT_TOKEN not saved in config.env")?;
            let base = telegram::telegram_api_base();
            let id = telegram::verify_telegram_token_at(&base, &tok)?;
            if let Ok(Some(hook)) = telegram::get_webhook_info(&base, &tok) { bail!("Telegram webhook active ({hook}); remove it or use a dedicated bot token"); }
            shared.tg_mutate_commit(
                |_, next| {
                    let switched = next.bot_id.is_some_and(|prev| prev != id.id);
                    if switched { telegram::pairing::revoke_owner(next, true)?; }
                    next.bot_id = Some(id.id); next.bot_username = Some(id.username.clone());
                    Ok((true, switched))
                },
                |tg, &switched| {
                    if switched { tg.pending = None; tg.targets.clear(); tg.gen = tg.gen.wrapping_add(1); }
                    tg.conflict = None;
                },
            )?;
            shared.clear_pending_asks();
            shared.notify_telegram_reconfigure();
            Ok(serde_json::to_value(shared.tg.lock().unwrap().status(true, Instant::now()))?)
        }
        Request::TelegramPairBegin => {
            ensure!(shared.tg_enabled.load(Ordering::Relaxed), "daemon started with --no-telegram");
            ensure!(telegram::read_configured_token().is_some(), "TELEGRAM_BOT_TOKEN not configured");
            let t = shared.tg.lock().unwrap().begin_pair(Instant::now())?;
            Ok(serde_json::to_value(t)?)
        }
        Request::TelegramDisconnect => {
            let new_ep = shared.tg_mutate_commit(
                |_, next| Ok((true, telegram::pairing::revoke_owner(next, false)?)),
                |tg, _| { tg.pending = None; tg.targets.clear(); tg.gen = tg.gen.wrapping_add(1); },
            )?;
            shared.clear_pending_asks();
            if let Some(ref cfg) = shared.config_path { if cfg.is_file() { let _ = config::config_set(cfg, "TELEGRAM_OWNER_ID", None); } }
            Ok(json!({"disconnected": true, "epoch": new_ep}))
        }
        Request::Reset { session } => {
            let paths = SessionPaths::from_root(&shared.state_dir, &session);
            let lock = shared.session_lock(&paths.session_id);
            let Some(_g) = try_lock_session(&lock, None, Some(Instant::now() + Duration::from_millis(1_500))) else {
                bail!("session '{}' is currently running; stop it first (`/stop`) or retry", paths.session_id);
            };
            paths.ensure_dirs()?; paths.reset()?;
            Ok(json!({ "session": paths.session_id, "reset": true }))
        }
        Request::Say(req) => run_say_with_acks(shared, SayArgs::from_req(req, None, None)),
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool { use subtle::ConstantTimeEq; a.len() == b.len() && bool::from(a.ct_eq(b)) }
