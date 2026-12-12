mod api;
#[cfg(test)]
mod tests;

pub use api::{deliver_proactive, markdown_to_telegram_html, png_has_transparency, send_proactive_text, send_reaction};

use crate::{
    chrome_cdp,
    daemon::{self, Request, Shared},
    handoff, memory, model, schedule, secrets,
    session::{self, env_str, floor_char_boundary, http_client, http_fast, now_ms, sanitize_session_id, SessionPaths},
};
use anyhow::{bail, Result};
use api::{send_files_api, send_text_api, tg_json_api};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::PathBuf,
    sync::{atomic::{AtomicBool, Ordering}, mpsc, Arc, Mutex},
    thread,
    time::Duration,
};

const MAX_FILE_BYTES: usize = 20 * 1024 * 1024;

pub struct TelegramBot {
    token: String,
    api_base: String,
    state_dir: PathBuf,
    shared: Arc<Shared>,
    owner_id: Mutex<Option<String>>,
    active_session: Mutex<String>,
    model_override: Mutex<Option<String>>,
    session_queues: Mutex<HashMap<String, mpsc::Sender<Value>>>,
}

impl TelegramBot {
    pub fn new(token: String, owner_id: Option<String>, state_dir: PathBuf, shared: Arc<Shared>) -> Result<Self> {
        let api_base = env_str("TELEGRAM_API_BASE").unwrap_or_else(|| "https://api.telegram.org".into()).trim_end_matches('/').to_owned();
        let initial = env_str("YOHAKU_TELEGRAM_SESSION").unwrap_or_else(|| "telegram".into());
        shared.set_telegram_auth(api_base.clone(), token.clone());
        Ok(Self { token, api_base, state_dir, shared, owner_id: Mutex::new(owner_id), active_session: Mutex::new(initial), model_override: Mutex::new(None), session_queues: Mutex::new(HashMap::new()) })
    }

    fn send_text(&self, chat_id: i64, text: &str, reply_to: Option<i64>) -> Result<()> {
        send_text_api(&self.api_base, &self.token, chat_id, text, reply_to)
    }

    fn authorize(&self, msg: &Value) -> Option<i64> {
        if msg["chat"]["type"].as_str() != Some("private") || msg["from"]["is_bot"].as_bool() == Some(true) { return None; }
        let (from_id, chat_id) = (msg["from"]["id"].as_i64()?.to_string(), msg["chat"]["id"].as_i64()?);
        let mut owner = self.owner_id.lock().unwrap();
        match owner.as_deref() {
            None => { eprintln!("Paired with Telegram owner {from_id}"); *owner = Some(from_id); }
            Some(expected) if expected != from_id => return None,
            _ => {}
        }
        Some(chat_id)
    }

    pub fn dispatch_incoming(self: &Arc<Self>, msg: Value) {
        let Some(chat_id) = self.authorize(&msg) else { return };
        let raw = msg["text"].as_str().unwrap_or("").trim();
        if extract_attachment(&msg).is_none() && raw.starts_with('/') {
            let (cmd, arg) = parse_slash(raw);
            if matches!(cmd, "new" | "use") && (cmd == "new" || !arg.is_empty()) {
                let name = if arg.is_empty() { format!("tg-{}", now_ms()) } else { arg.to_owned() };
                *self.active_session.lock().unwrap() = name.clone();
                let (bot, verb) = (self.clone(), if cmd == "new" { "Started" } else { "Switched to" });
                thread::spawn(move || { let _ = SessionPaths::from_root(&bot.shared.state_dir, &name).ensure_dirs(); let _ = bot.send_text(chat_id, &format!("{verb} session: `{name}`"), None); });
                return;
            }
            if matches!(cmd, "start" | "help" | "model" | "sessions" | "skills" | "memory" | "consolidate" | "schedules" | "secrets" | "handoff" | "reset" | "stop" | "meter" | "cdp") {
                let (text_owned, bot) = (raw.to_owned(), self.clone());
                thread::spawn(move || bot.handle_command(chat_id, &text_owned));
                return;
            }
        }
        let session = self.active_session.lock().unwrap().clone();
        if self.shared.is_steerable(&session) {
            let (bot, sess) = (self.clone(), session);
            thread::spawn(move || bot.handle_steer_or_enqueue(&sess, chat_id, msg));
            return;
        }
        self.enqueue_session_msg(&session, chat_id, msg);
    }

    fn enqueue_session_msg(self: &Arc<Self>, session: &str, chat_id: i64, msg: Value) {
        let tx = self.session_queues.lock().unwrap().entry(sanitize_session_id(session)).or_insert_with(|| {
            let (tx, rx) = mpsc::channel::<Value>();
            let (bot, sess) = (self.clone(), session.to_owned());
            thread::spawn(move || while let Ok(m) = rx.recv() { bot.handle_prompt(&sess, m["chat"]["id"].as_i64().unwrap_or(chat_id), &m); });
            tx
        }).clone();
        let _ = tx.send(msg);
    }

    fn handle_steer_or_enqueue(self: &Arc<Self>, session: &str, chat_id: i64, msg: Value) {
        let msg_id = msg["message_id"].as_i64();
        if let Some(mid) = msg_id { self.shared.set_telegram_target(session, chat_id, mid); }
        match self.prepare_prompt(session, msg_id, &msg, extract_attachment(&msg)) {
            Ok((p, imgs)) if !p.is_empty() => if !self.shared.try_steer(session, p, imgs) { self.enqueue_session_msg(session, chat_id, msg); },
            Ok(_) => {}
            Err(_) => self.enqueue_session_msg(session, chat_id, msg),
        }
    }

    fn prepare_prompt(&self, session: &str, msg_id: Option<i64>, msg: &Value, attachment: Option<Attachment>) -> Result<(String, Vec<String>)> {
        let (mut saved, mut images) = (None, Vec::new());
        if let Some(att) = attachment.filter(|a| a.size.is_none_or(|s| s as usize <= MAX_FILE_BYTES)) {
            if let Some(file_path) = tg_json_api(&self.api_base, &self.token, "getFile", &json!({"file_id": att.id}))?["file_path"].as_str() {
                let resp = http_client().get(format!("{}/file/bot{}/{file_path}", self.api_base, self.token)).send()?;
                if !resp.status().is_success() { bail!("Telegram file download HTTP {}", resp.status()); }
                let bytes = resp.bytes()?;
                let paths = SessionPaths::from_root(&self.shared.state_dir, session);
                paths.ensure_dirs()?;
                let ext = match att.kind { "photo" => ".jpg", "voice" => ".ogg", _ => "" };
                let raw_name = if att.filename.is_empty() { format!("{}-{}{ext}", att.kind, msg_id.unwrap_or(0)) } else { att.filename };
                let safe: String = raw_name.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '_' }).take(120).collect();
                let dest = paths.inbox.join(format!("{}-{safe}", now_ms()));
                fs::write(&dest, &bytes)?;
                if let Some(url) = model::encode_image_bytes(&bytes, &safe, &att.mime) { images.push(url); }
                saved = Some(dest.display().to_string());
            }
        }
        Ok((build_user_prompt(msg, saved.as_deref()), images))
    }

    fn handle_prompt(&self, session: &str, chat_id: i64, msg: &Value) {
        let (msg_id, attachment) = (msg["message_id"].as_i64(), extract_attachment(msg));
        let _ = fs::write(self.state_dir.join("telegram-chat.txt"), format!("{chat_id}\n"));
        if let Some(mid) = msg_id { self.shared.set_telegram_target(session, chat_id, mid); }

        let stop_typing = Arc::new(AtomicBool::new(false));
        let (flag, url) = (stop_typing.clone(), format!("{}/bot{}/sendChatAction", self.api_base, self.token));
        thread::spawn(move || while !flag.load(Ordering::Relaxed) {
            let _ = http_fast().post(&url).json(&json!({"chat_id": chat_id, "action": "typing"})).send();
            for _ in 0..40 { if flag.load(Ordering::Relaxed) { break; } thread::sleep(Duration::from_millis(100)); }
        });

        let result = (|| -> Result<()> {
            let (prompt, images) = self.prepare_prompt(session, msg_id, msg, attachment)?;
            if prompt.is_empty() { return Ok(()); }
            let model = self.model_override.lock().unwrap().clone();
            let res = daemon::dispatch(Request::Say { session: session.to_owned(), text: prompt, images, parent_session: None, model, max_rounds: None, fresh: false }, &self.shared)?;
            if let Some(reply) = res["reply"].as_str().filter(|s| !s.trim().is_empty()) { let _ = self.send_text(chat_id, reply, msg_id); }
            let files = str_array(&res["files"]);
            if !files.is_empty() { send_files_api(&self.api_base, &self.token, chat_id, &files, msg_id)?; }
            Ok(())
        })();
        stop_typing.store(true, Ordering::Relaxed);
        if let Err(err) = result { let _ = self.send_text(chat_id, &format!("Error: {err:#}"), msg_id); }
    }

    fn handle_command(&self, chat_id: i64, raw: &str) {
        let (cmd, arg) = parse_slash(raw);
        let active = self.active_session.lock().unwrap().clone();
        let bullet = |list: Vec<String>| list.iter().map(|s| format!("- `{s}`")).collect::<Vec<_>>().join("\n");
        let reply = match cmd {
            "start" | "help" => format!("Connected to Yohaku (session: `{active}`).\n\nCommands:\n- /model [provider[:model] [effort]|@effort|default] · /new [name] · /use <name> · /sessions\n- /memory · /consolidate · /skills\n- /schedules · /secrets · /handoff <secret NAME | browser>\n- /reset · /stop [session|all] · /meter · /cdp"),
            "model" => {
                let (mut ov, profiles) = (self.model_override.lock().unwrap(), model::list_provider_profiles());
                match arg {
                    "" => {
                        let cur = ov.as_deref().and_then(|s| self.shared.provider.resolve_override(s).ok()).unwrap_or_else(|| self.shared.provider.clone());
                        let list = if profiles.is_empty() { String::new() } else { format!("\nProviders: {}", profiles.iter().map(|p| format!("`{p}`")).collect::<Vec<_>>().join(", ")) };
                        format!("Model: `{}` (`{:?}`, effort: `{}`){list}\nUse `/model <provider[:model]> [effort]`, `/model @<effort>`, or `/model default`.", cur.model, cur.protocol, cur.effort.as_deref().unwrap_or("default"))
                    }
                    a if a.eq_ignore_ascii_case("default") => { *ov = None; format!("Reset model to `{}`.", self.shared.provider.model) }
                    a => {
                        let norm = match a.split_once(char::is_whitespace) { Some((l, r)) if !l.contains('@') => format!("{l}@{}", r.trim()), _ => a.to_owned() };
                        let spec = if norm.starts_with('@') {
                            format!("{}{norm}", ov.as_deref().map_or("", |s| s.split('@').next().unwrap_or("")))
                        } else {
                            let is_prof = profiles.iter().any(|p| p == norm.split([':', '@']).next().unwrap_or(""));
                            ov.as_deref().map(|s| s.split([':', '@']).next().unwrap_or("")).filter(|p| !is_prof && profiles.iter().any(|x| x == p)).map_or_else(|| norm.clone(), |p| format!("{p}:{norm}"))
                        };
                        match self.shared.provider.resolve_override(&spec) {
                            Ok(c) => { *ov = Some(spec); format!("Switched to `{}` (`{:?}`, effort: `{}`).", c.model, c.protocol, c.effort.as_deref().unwrap_or("default")) }
                            Err(e) => format!("Model error: {e:#}"),
                        }
                    }
                }
            }
            "sessions" => session::list_sessions(&self.shared.state_dir).map(|sessions| {
                let (cur, running) = (sanitize_session_id(&active), self.shared.active_sessions().into_iter().collect::<HashSet<_>>());
                let list: Vec<String> = sessions.into_iter().map(|s| {
                    let tags: Vec<&str> = [(s == cur, "active"), (running.contains(&s), "running")].into_iter().filter(|(b, _)| *b).map(|(_, l)| l).collect();
                    if tags.is_empty() { format!("- `{s}`") } else { format!("- `{s}` ({})", tags.join(", ")) }
                }).collect();
                if list.is_empty() { "No sessions yet.".into() } else { list.join("\n") }
            }).unwrap_or_else(|e| format!("Error: {e:#}")),
            "skills" => {
                let l = session::list_skills(&self.shared.state_dir);
                if l.is_empty() { "No skills learned yet.".into() } else { format!("**Learned skills**\n{}", bullet(l)) }
            }
            "memory" => memory::format_memory_overview(&self.shared.state_dir, &active),
            "consolidate" => {
                let target = if arg.eq_ignore_ascii_case("all") { None } else if !arg.is_empty() { Some(arg.to_owned()) } else { Some(active) };
                daemon::dispatch(Request::Consolidate { session: target }, &self.shared).map(|v| v["summary"].as_str().unwrap_or("Done.").to_owned()).unwrap_or_else(|e| format!("Consolidate error: {e:#}"))
            }
            "schedules" => schedule::format_summary(&schedule::load(&self.state_dir)),
            "secrets" => {
                let l: Vec<String> = secrets::list_names(&self.shared.state_dir).into_iter().map(|n| secrets::env_var_name(&n)).collect();
                if l.is_empty() { "No blind secrets stored. Use `/handoff secret <name>`.".into() } else { format!("**Blind secrets** (auto-redacted)\n{}", bullet(l)) }
            }
            "handoff" => {
                let mut parts = arg.split_whitespace();
                let (mode, target) = (parts.next().unwrap_or(""), parts.next());
                if mode != "browser" && !(mode == "secret" && target.is_some()) { "Usage: `/handoff secret <name>` or `/handoff browser`".into() } else {
                    let label = match (mode, target) { ("secret", Some(n)) => format!("One-time secret drop for `YOHAKU_SECRET_{}`", n.to_ascii_uppercase()), _ => "One-time live browser login".into() };
                    let hook = self.shared.handoff_done_hook(Some(&active), mode, target);
                    match self.shared.handoff_hub.register(mode, target, None, 300, hook.clone()) {
                        Ok(Some((url, _))) => format!("{label} (expires in 5 min, burns after 1 use):\n{url}"),
                        Ok(None) => match handoff::start(&self.state_dir, mode, target, None, 300, false) {
                            Ok(s) => {
                                let url = s.url.clone();
                                thread::spawn(move || { let out = s.wait(); if out != "expired" { if let Some(cb) = hook { cb(&out); } } });
                                format!("{label} (expires in 5 min, burns after 1 use):\n{url}")
                            }
                            Err(e) => format!("Handoff failed: {e:#}"),
                        },
                        Err(e) => format!("Handoff failed: {e:#}"),
                    }
                }
            }
            "reset" => { let _ = daemon::dispatch(Request::Reset { session: active.clone() }, &self.shared); format!("Reset session `{active}`.") }
            "stop" => {
                let (session, all) = if arg.eq_ignore_ascii_case("all") { (String::new(), true) } else if !arg.is_empty() { (arg.to_owned(), false) } else { (active, false) };
                let cancelled = daemon::dispatch(Request::Stop { session, all }, &self.shared).ok().map(|v| str_array(&v["cancelled"])).unwrap_or_default();
                if cancelled.is_empty() { "Nothing is running.".into() } else { format!("Stopping: {}", cancelled.iter().map(|s| format!("`{s}`")).collect::<Vec<_>>().join(", ")) }
            }
            "meter" => format!("**{active}**\n`{}`", SessionPaths::from_root(&self.shared.state_dir, &active).load_meter().summary_line()),
            "cdp" => match chrome_cdp::discover(Some(&self.shared.state_dir), self.shared.options.chrome_cdp.as_deref(), self.shared.options.chrome_data_dir.as_deref()) {
                Some(ep) => format!("Chrome CDP connected:\n`{}`", ep.ws_url),
                None => "No signed-in Chrome CDP detected. Run `yohaku browser`.".into(),
            },
            _ => return,
        };
        let _ = self.send_text(chat_id, &reply, None);
    }
}

pub fn run_forever(token: String, owner_id: Option<String>, state_dir: PathBuf, shared: Arc<Shared>) {
    let Ok(bot) = TelegramBot::new(token, owner_id, state_dir.clone(), shared).map(Arc::new) else { return };
    eprintln!("Telegram bot polling active");
    let offset_file = state_dir.join("telegram-offset.txt");
    let mut offset: i64 = fs::read_to_string(&offset_file).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0);
    loop {
        match tg_json_api(&bot.api_base, &bot.token, "getUpdates", &json!({"offset": offset, "timeout": 25, "allowed_updates": ["message"]})) {
            Ok(updates) => for u in updates.as_array().into_iter().flatten() {
                if let Some(uid) = u["update_id"].as_i64() { offset = offset.max(uid + 1); let _ = fs::write(&offset_file, format!("{offset}\n")); }
                if let Some(msg) = u.get("message").filter(|m| m.is_object()) { bot.dispatch_incoming(msg.clone()); }
            },
            Err(err) => { eprintln!("Telegram polling error: {err:#}"); thread::sleep(Duration::from_secs(3)); }
        }
    }
}

fn str_array(v: &Value) -> Vec<String> { v.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect() }

fn parse_slash(raw: &str) -> (&str, &str) {
    let mut p = raw.splitn(2, char::is_whitespace);
    let cmd = p.next().unwrap_or("").trim_start_matches('/');
    (cmd.split('@').next().unwrap_or(cmd), p.next().unwrap_or("").trim())
}

struct Attachment { kind: &'static str, id: String, size: Option<u64>, filename: String, mime: String }

fn extract_attachment(msg: &Value) -> Option<Attachment> {
    for (kind, item) in [("photo", msg["photo"].as_array().and_then(|a| a.last())), ("document", msg.get("document")), ("voice", msg.get("voice")), ("audio", msg.get("audio")), ("video", msg.get("video")), ("animation", msg.get("animation"))] {
        if let Some(id) = item.and_then(|o| o["file_id"].as_str()).filter(|s| !s.is_empty()) {
            let obj = item.unwrap();
            return Some(Attachment { kind, id: id.into(), size: obj["file_size"].as_u64(), filename: obj["file_name"].as_str().unwrap_or("").into(), mime: obj["mime_type"].as_str().unwrap_or("").into() });
        }
    }
    None
}

pub fn build_user_prompt(msg: &Value, saved_path: Option<&str>) -> String {
    let mut parts = Vec::new();
    let quote = msg["reply_to_message"]["text"].as_str().or_else(|| msg["reply_to_message"]["caption"].as_str()).map(str::trim).unwrap_or("");
    if !quote.is_empty() { parts.push(format!("[Replying to: {}]", json!(&quote[..floor_char_boundary(quote, 600)]))); }
    let text = msg["text"].as_str().or_else(|| msg["caption"].as_str()).map(str::trim).unwrap_or("");
    if !text.is_empty() { parts.push(text.to_owned()); }
    if let Some(p) = saved_path { parts.push(format!("[Incoming attachment saved at: {p}]")); }
    parts.join("\n\n")
}
