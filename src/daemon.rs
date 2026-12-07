use crate::{
    agent::{self, AgentOptions},
    chrome_cdp,
    model::{ModelClient, ProviderConfig},
    schedule, secrets,
    session::{self, SessionPaths},
    telegram,
};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    fs,
    io::{BufRead, BufReader, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::Duration,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonInfo {
    pub port: u16,
    pub token: String,
    pub pid: u32,
}

#[derive(Debug, Deserialize)]
struct Envelope {
    token: String,
    #[serde(flatten)]
    request: Request,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Request {
    Say {
        session: String,
        text: String,
        #[serde(default)]
        images: Vec<String>,
    },
    Stop {
        session: String,
    },
    Reset {
        session: String,
    },
    Meter {
        session: String,
    },
    SessionInfo {
        session: String,
    },
    Sessions,
    Skills,
    Secrets,
    Cdp,
    React {
        session: String,
        emoji: String,
    },
    Notify {
        session: String,
        text: String,
    },
    Ping,
}

#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Response {
    Ok { data: Value },
    Error { message: String },
}

pub struct Shared {
    pub state_dir: PathBuf,
    pub provider: ProviderConfig,
    pub options: AgentOptions,
    token: String,
    session_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    active_cancels: Mutex<HashMap<String, Arc<AtomicBool>>>,
    telegram_auth: Mutex<Option<(String, String)>>,
    telegram_targets: Mutex<HashMap<String, (i64, i64)>>,
}

impl Shared {
    pub fn set_telegram_auth(&self, api_base: String, token: String) {
        *self.telegram_auth.lock().unwrap() = Some((api_base, token));
    }

    pub fn set_telegram_target(&self, session: &str, chat_id: i64, message_id: i64) {
        let key = session::sanitize_session_id(session);
        self.telegram_targets
            .lock()
            .unwrap()
            .insert(key, (chat_id, message_id));
    }

    pub fn resolve_telegram_chat(&self, session: &str) -> Option<(String, String, i64)> {
        let (api_base, token) = self.telegram_auth.lock().unwrap().clone()?;
        let key = session::sanitize_session_id(session);
        if let Some((chat_id, _)) = self.telegram_targets.lock().unwrap().get(&key).copied() {
            return Some((api_base, token, chat_id));
        }
        let persisted = fs::read_to_string(self.state_dir.join("telegram-chat.txt"))
            .ok()
            .and_then(|s| s.trim().parse::<i64>().ok())
            .or_else(|| {
                std::env::var("TELEGRAM_OWNER_ID")
                    .ok()
                    .and_then(|s| s.trim().parse::<i64>().ok())
            })?;
        Some((api_base, token, persisted))
    }
    fn lock_for(&self, session: &str) -> Arc<Mutex<()>> {
        let mut map = self.session_locks.lock().unwrap();
        map.entry(session.to_owned())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    fn set_cancel(&self, session: &str, flag: Arc<AtomicBool>) {
        self.active_cancels
            .lock()
            .unwrap()
            .insert(session.to_owned(), flag);
    }

    fn clear_cancel(&self, session: &str) {
        self.active_cancels.lock().unwrap().remove(session);
    }

    fn cancel(&self, session: &str) -> bool {
        if let Some(flag) = self.active_cancels.lock().unwrap().get(session) {
            flag.store(true, Ordering::Relaxed);
            true
        } else {
            false
        }
    }
}

pub fn daemon_info_path(state_dir: &Path) -> PathBuf {
    state_dir.join("daemon.json")
}

pub fn serve(
    state_dir: PathBuf,
    port: u16,
    provider: ProviderConfig,
    options: AgentOptions,
    enable_telegram: bool,
) -> Result<()> {
    fs::create_dir_all(&state_dir)?;
    let listener = TcpListener::bind(("127.0.0.1", port))
        .with_context(|| format!("bind loopback TCP 127.0.0.1:{port}"))?;
    let actual_port = listener.local_addr()?.port();
    let token = format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());

    let info = DaemonInfo {
        port: actual_port,
        token: token.clone(),
        pid: std::process::id(),
    };
    write_daemon_info(&state_dir, &info)?;

    let chrome = chrome_cdp::discover(
        Some(&state_dir),
        options.chrome_cdp.as_deref(),
        options.chrome_data_dir.as_deref(),
    );
    eprintln!("Yohaku ready on 127.0.0.1:{actual_port}");
    eprintln!("  model: {} ({:?})", provider.model, provider.protocol);
    eprintln!("  state: {}", state_dir.display());
    match &chrome {
        Some(ep) => eprintln!("  chrome CDP: {}", ep.ws_url),
        None => eprintln!("  chrome CDP: none detected (agent can launch/connect on its own)"),
    }

    let shared = Arc::new(Shared {
        state_dir: state_dir.clone(),
        provider,
        options,
        token,
        session_locks: Mutex::new(HashMap::new()),
        active_cancels: Mutex::new(HashMap::new()),
        telegram_auth: Mutex::new(None),
        telegram_targets: Mutex::new(HashMap::new()),
    });

    if enable_telegram {
        if let Ok(bot_token) = std::env::var("TELEGRAM_BOT_TOKEN") {
            let bot_token = bot_token.trim().to_owned();
            if !bot_token.is_empty() {
                let owner_id = std::env::var("TELEGRAM_OWNER_ID")
                    .ok()
                    .map(|v| v.trim().to_owned())
                    .filter(|v| !v.is_empty());
                let tg_shared = shared.clone();
                let tg_state = state_dir.clone();
                thread::Builder::new()
                    .name("yohaku-telegram".into())
                    .spawn(move || {
                        telegram::run_forever(bot_token, owner_id, tg_state, tg_shared);
                    })?;
            }
        }
    }

    {
        let sched_state = state_dir.clone();
        let sched_shared = shared.clone();
        thread::Builder::new()
            .name("yohaku-schedule".into())
            .spawn(move || schedule::run_ticker(sched_state, sched_shared))?;
    }

    for incoming in listener.incoming() {
        match incoming {
            Ok(stream) => {
                let shared = shared.clone();
                thread::spawn(move || {
                    if let Err(err) = handle_connection(stream, &shared) {
                        eprintln!("client error: {err:#}");
                    }
                });
            }
            Err(err) => eprintln!("accept error: {err}"),
        }
    }

    Ok(())
}

/// Send one authenticated JSON-line request to the local `yohaku serve` daemon.
pub fn call(state_dir: &Path, payload: &Value) -> Result<Value> {
    let raw = fs::read_to_string(daemon_info_path(state_dir))
        .context("daemon is not running (no daemon.json)")?;
    let info: DaemonInfo = serde_json::from_str(&raw)?;
    call_addr(info.port, &info.token, payload)
}

pub fn call_addr(port: u16, token: &str, payload: &Value) -> Result<Value> {
    let mut stream = TcpStream::connect_timeout(
        &format!("127.0.0.1:{port}").parse()?,
        Duration::from_secs(2),
    )
    .with_context(|| format!("connect to 127.0.0.1:{port}"))?;
    let mut req = payload.clone();
    if let Some(obj) = req.as_object_mut() {
        obj.insert("token".into(), json!(token));
    }
    writeln!(stream, "{}", serde_json::to_string(&req)?)?;
    stream.flush()?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    let n = reader.read_line(&mut line)?;
    if n == 0 {
        bail!("empty reply from daemon");
    }
    let reply: Value = serde_json::from_str(&line)?;
    if reply["status"].as_str() != Some("ok") {
        bail!("{}", reply["message"].as_str().unwrap_or("daemon error"));
    }
    Ok(reply["data"].clone())
}

fn handle_connection(mut stream: TcpStream, shared: &Shared) -> Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    let n = reader.read_line(&mut line)?;
    if n == 0 {
        return Ok(());
    }

    let response = match serde_json::from_str::<Envelope>(&line) {
        Ok(env) if constant_time_eq(env.token.as_bytes(), shared.token.as_bytes()) => {
            match dispatch(env.request, shared) {
                Ok(data) => Response::Ok { data },
                Err(err) => Response::Error {
                    message: format!("{err:#}"),
                },
            }
        }
        Ok(_) => Response::Error {
            message: "unauthorized daemon token".into(),
        },
        Err(err) => Response::Error {
            message: format!("invalid request: {err}"),
        },
    };

    writeln!(stream, "{}", serde_json::to_string(&response)?)?;
    stream.flush()?;
    Ok(())
}

pub fn dispatch(req: Request, shared: &Shared) -> Result<Value> {
    match req {
        Request::React { session, emoji } => {
            let key = session::sanitize_session_id(&session);
            let target = shared.telegram_targets.lock().unwrap().get(&key).copied();
            let auth = shared.telegram_auth.lock().unwrap().clone();
            match (auth, target) {
                (Some((api_base, token)), Some((chat_id, msg_id))) => {
                    let applied = telegram::send_reaction(&api_base, &token, chat_id, msg_id, &emoji)?;
                    Ok(json!({ "ok": true, "emoji": applied }))
                }
                _ => Ok(json!({ "ok": false, "reason": "no active Telegram message for this session" })),
            }
        }
        Request::Notify { session, text } => {
            match shared.resolve_telegram_chat(&session) {
                Some((api_base, token, chat_id)) => {
                    telegram::send_proactive_text(&api_base, &token, chat_id, &text)?;
                    Ok(json!({ "ok": true }))
                }
                None => Ok(json!({ "ok": false, "reason": "no Telegram chat configured" })),
            }
        }
        Request::Ping => Ok(json!({ "ok": true, "model": shared.provider.model })),
        Request::Cdp => {
            let ep = chrome_cdp::discover(
                Some(&shared.state_dir),
                shared.options.chrome_cdp.as_deref(),
                shared.options.chrome_data_dir.as_deref(),
            );
            Ok(match ep {
                Some(ep) => json!({ "connected": true, "ws_url": ep.ws_url, "http_url": ep.http_url }),
                None => json!({ "connected": false }),
            })
        }
        Request::Secrets => {
            let names: Vec<String> = secrets::list_names(&shared.state_dir)
                .into_iter()
                .map(|n| secrets::env_var_name(&n))
                .collect();
            Ok(json!({ "secrets": names }))
        }
        Request::Sessions => {
            let list = session::list_sessions(&shared.state_dir)?;
            Ok(json!({ "sessions": list }))
        }
        Request::Skills => {
            let list = session::list_skills(&shared.state_dir);
            Ok(json!({ "skills": list, "dir": shared.state_dir.join("skills") }))
        }
        Request::SessionInfo { session } => {
            let paths = SessionPaths::from_root(&shared.state_dir, &session);
            paths.ensure_dirs()?;
            Ok(json!({
                "session": paths.session_id,
                "workspace": paths.workspace,
                "inbox": paths.inbox,
                "outbox": paths.outbox,
                "history": paths.history,
                "memory": paths.memory,
            }))
        }
        Request::Meter { session } => {
            let paths = SessionPaths::from_root(&shared.state_dir, &session);
            let meter = paths.load_meter();
            Ok(json!({
                "session": paths.session_id,
                "meter": meter,
                "summary": meter.summary_line(),
            }))
        }
        Request::Stop { session } => {
            let id = session::sanitize_session_id(&session);
            let stopped = shared.cancel(&id);
            Ok(json!({ "session": id, "stopped": stopped }))
        }
        Request::Reset { session } => {
            let paths = SessionPaths::from_root(&shared.state_dir, &session);
            let lock = shared.lock_for(&paths.session_id);
            let _guard = lock.lock().unwrap();
            paths.ensure_dirs()?;
            paths.reset()?;
            Ok(json!({ "session": paths.session_id, "reset": true }))
        }
        Request::Say {
            session,
            text,
            images,
        } => {
            let paths = SessionPaths::from_root(&shared.state_dir, &session);
            let lock = shared.lock_for(&paths.session_id);
            let _guard = lock.lock().unwrap();
            let cancel = Arc::new(AtomicBool::new(false));
            shared.set_cancel(&paths.session_id, cancel.clone());
            let model = ModelClient::new(shared.provider.clone())?;
            let result = agent::run_turn(
                &model,
                &paths,
                &shared.options,
                &text,
                images,
                &cancel,
                |_| {},
            );
            shared.clear_cancel(&paths.session_id);
            let out = result?;
            Ok(serde_json::to_value(out)?)
        }
    }
}

fn write_daemon_info(state_dir: &Path, info: &DaemonInfo) -> Result<()> {
    let path = daemon_info_path(state_dir);
    let tmp = path.with_extension(format!("tmp.{}", uuid::Uuid::new_v4().simple()));
    fs::write(&tmp, serde_json::to_vec_pretty(info)?)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
    }
    fs::rename(&tmp, &path)?;
    Ok(())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Protocol;

    #[test]
    fn loopback_tcp_auth_rejects_bad_token_and_handles_ping() {
        let dir = std::env::temp_dir().join(format!("yh-daemon-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let token = "secret-test-token".to_owned();
        let shared = Arc::new(Shared {
            state_dir: dir.clone(),
            provider: ProviderConfig {
                protocol: Protocol::OpenAiCompat,
                url: "http://127.0.0.1:1".into(),
                api_key: String::new(),
                model: "test-model".into(),
            },
            options: AgentOptions::default(),
            token: token.clone(),
            session_locks: Mutex::new(HashMap::new()),
            active_cancels: Mutex::new(HashMap::new()),
            telegram_auth: Mutex::new(None),
            telegram_targets: Mutex::new(HashMap::new()),
        });
        let s2 = shared.clone();
        thread::spawn(move || {
            for stream in listener.incoming().take(2).flatten() {
                let _ = handle_connection(stream, &s2);
            }
        });

        assert!(call_addr(port, "wrong-token", &json!({"action": "ping"})).is_err());
        let ok = call_addr(port, &token, &json!({"action": "ping"})).unwrap();
        assert_eq!(ok["model"], "test-model");
        let _ = fs::remove_dir_all(&dir);
    }
}
