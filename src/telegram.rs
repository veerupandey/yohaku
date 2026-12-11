use crate::{
    chrome_cdp,
    daemon::{self, Request, Shared},
    handoff, memory, model, schedule, secrets,
    session::{self, env_str, floor_char_boundary, http_client, http_fast, now_ms, sanitize_session_id, SessionPaths},
};
use anyhow::{bail, Context, Result};
use reqwest::blocking::multipart;
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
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
                    match self.shared.handoff_hub.register(mode, target, None, 300) {
                        Ok(Some((url, _))) => format!("{label} (expires in 5 min, burns after 1 use):\n{url}"),
                        Ok(None) => match handoff::start(&self.state_dir, mode, target, None, 300, false) {
                            Ok(s) => { let url = s.url.clone(); thread::spawn(move || { let _ = s.wait(); }); format!("{label} (expires in 5 min, burns after 1 use):\n{url}") }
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

fn tg_json_api(api_base: &str, token: &str, method: &str, body: &Value) -> Result<Value> {
    let resp = http_client().post(format!("{}/bot{token}/{method}", api_base.trim_end_matches('/'))).json(body).send().with_context(|| format!("Telegram {method} failed"))?;
    let (status, data) = (resp.status(), resp.json::<Value>().unwrap_or(Value::Null));
    if !status.is_success() || data["ok"].as_bool() != Some(true) { bail!("Telegram {method} HTTP {status}: {}", data["description"].as_str().unwrap_or("failed")); }
    Ok(data["result"].clone())
}

fn send_text_api(api_base: &str, token: &str, chat_id: i64, text: &str, reply_to: Option<i64>) -> Result<()> {
    let clean = text.replace('\0', "");
    let clean = if clean.trim().is_empty() { "Done." } else { clean.trim() };
    for (i, chunk) in split_chunks(clean, 3900).iter().enumerate() {
        let mut body = json!({"chat_id": chat_id, "text": markdown_to_telegram_html(chunk), "parse_mode": "HTML", "link_preview_options": {"is_disabled": true}});
        if i == 0 { if let Some(mid) = reply_to { body["reply_parameters"] = json!({"message_id": mid, "allow_sending_without_reply": true}); } }
        if tg_json_api(api_base, token, "sendMessage", &body).is_err() {
            body["text"] = json!(chunk);
            if let Some(obj) = body.as_object_mut() { obj.remove("parse_mode"); }
            tg_json_api(api_base, token, "sendMessage", &body)?;
        }
    }
    Ok(())
}

fn send_files_api(api_base: &str, token: &str, chat_id: i64, paths: &[String], reply_to: Option<i64>) -> Result<()> {
    let base = api_base.trim_end_matches('/');
    let (photos, others): (Vec<&str>, Vec<&str>) = paths.iter().map(String::as_str).partition(|p| is_sendable_photo(p));
    for (idx, batch) in photos.chunks(10).enumerate() {
        if batch.len() >= 2 {
            let mut form = multipart::Form::new().text("chat_id", chat_id.to_string());
            if idx == 0 { if let Some(mid) = reply_to { form = form.text("reply_parameters", json!({"message_id": mid, "allow_sending_without_reply": true}).to_string()); } }
            let mut media = Vec::new();
            for (i, path) in batch.iter().enumerate() {
                let f = format!("photo{i}");
                form = form.part(f.clone(), multipart::Part::bytes(fs::read(path)?).file_name(clean_filename(path)));
                media.push(json!({"type": "photo", "media": format!("attach://{f}")}));
            }
            let resp = http_client().post(format!("{base}/bot{token}/sendMediaGroup")).multipart(form.text("media", Value::Array(media).to_string())).send()?;
            if !resp.status().is_success() { bail!("Telegram sendMediaGroup HTTP {}", resp.status()); }
        } else if let Some(single) = batch.first() {
            send_single_file_api(base, token, chat_id, single, reply_to)?;
        }
    }
    for path in others { send_single_file_api(base, token, chat_id, path, reply_to)?; }
    Ok(())
}

fn send_single_file_api(base: &str, token: &str, chat_id: i64, path: &str, reply_to: Option<i64>) -> Result<()> {
    let name = clean_filename(path);
    let (method, field) = if is_sendable_photo(path) { ("sendPhoto", "photo") } else if name.to_ascii_lowercase().ends_with(".mp4") { ("sendVideo", "video") } else { ("sendDocument", "document") };
    let mut form = multipart::Form::new().text("chat_id", chat_id.to_string()).part(field, multipart::Part::bytes(fs::read(path)?).file_name(name));
    if let Some(mid) = reply_to { form = form.text("reply_parameters", json!({"message_id": mid, "allow_sending_without_reply": true}).to_string()); }
    let resp = http_client().post(format!("{base}/bot{token}/{method}")).multipart(form).send()?;
    if !resp.status().is_success() { bail!("Telegram {method} HTTP {}", resp.status()); }
    Ok(())
}

pub fn send_proactive_text(api_base: &str, token: &str, chat_id: i64, text: &str) -> Result<()> {
    if text.trim().is_empty() { Ok(()) } else { send_text_api(api_base, token, chat_id, text, None) }
}

pub fn deliver_proactive(api_base: &str, token: &str, chat_id: i64, reply: &str, files: &[String]) -> Result<()> {
    send_proactive_text(api_base, token, chat_id, reply)?;
    if !files.is_empty() { send_files_api(api_base, token, chat_id, files, None)?; }
    Ok(())
}

pub fn send_reaction(api_base: &str, token: &str, chat_id: i64, message_id: i64, emoji: &str) -> Result<String> {
    let e = emoji.trim();
    let e = if e.is_empty() { "👍" } else { e };
    tg_json_api(api_base, token, "setMessageReaction", &json!({"chat_id": chat_id, "message_id": message_id, "reaction": [{"type": "emoji", "emoji": e}]}))?;
    Ok(e.to_owned())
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

fn is_photo(path: &str) -> bool { let l = path.to_ascii_lowercase(); l.ends_with(".jpg") || l.ends_with(".jpeg") || l.ends_with(".png") || l.ends_with(".webp") }

fn is_sendable_photo(path: &str) -> bool {
    is_photo(path) && !(path.to_ascii_lowercase().ends_with(".png") && fs::read(path).is_ok_and(|b| png_has_transparency(&b)))
}

/// Streaming O(width) PNG alpha check: opaque RGBA screenshots stay photo albums while transparent PNGs send via `sendDocument`.
pub fn png_has_transparency(bytes: &[u8]) -> bool {
    use std::io::Read;
    if bytes.len() < 33 || &bytes[..8] != b"\x89PNG\r\n\x1a\n" { return false; }
    let (mut pos, mut w, mut h, mut depth, mut ctype, mut interlace, mut idat) = (8usize, 0u32, 0u32, 0u8, 0u8, 0u8, Vec::new());
    while pos + 12 <= bytes.len() {
        let len = u32::from_be_bytes(bytes[pos..pos + 4].try_into().unwrap()) as usize;
        let Some(end) = (pos + 8).checked_add(len).filter(|&e| e + 4 <= bytes.len()) else { break };
        let data = &bytes[pos + 8..end];
        match &bytes[pos + 4..pos + 8] {
            b"IHDR" if len >= 13 => { w = u32::from_be_bytes(data[0..4].try_into().unwrap()); h = u32::from_be_bytes(data[4..8].try_into().unwrap()); depth = data[8]; ctype = data[9]; interlace = data[12]; }
            b"tRNS" if (ctype == 3 && data.iter().any(|&a| a < 250)) || (matches!(ctype, 0 | 2) && !data.is_empty()) => return true,
            b"IDAT" if matches!(ctype, 4 | 6) => idat.extend_from_slice(data),
            b"IEND" => break,
            _ => {}
        }
        pos = end + 4;
    }
    if !matches!(ctype, 4 | 6) || w == 0 || h == 0 || w > 16_384 || h > 16_384 { return false; }
    if interlace != 0 { return true; }
    let (ch, bd) = match (ctype, depth) { (4, 8) => (2, 1), (4, 16) => (2, 2), (6, 8) => (4, 1), (6, 16) => (4, 2), _ => return false };
    let (bpp, row_bytes) = (ch * bd, (w as usize).saturating_mul(ch * bd));
    let (mut dec, mut prev, mut curr, mut flt) = (flate2::read::ZlibDecoder::new(idat.as_slice()), vec![0u8; row_bytes], vec![0u8; row_bytes], [0u8; 1]);
    for _ in 0..h {
        if dec.read_exact(&mut flt).is_err() || dec.read_exact(&mut curr).is_err() { return false; }
        for i in 0..row_bytes {
            let (a, b, c) = (if i >= bpp { curr[i - bpp] } else { 0 }, prev[i], if i >= bpp { prev[i - bpp] } else { 0 });
            let add = match flt[0] {
                0 => 0, 1 => a, 2 => b, 3 => ((u16::from(a) + u16::from(b)) / 2) as u8,
                4 => { let (ai, bi, ci) = (i32::from(a), i32::from(b), i32::from(c)); let p = ai + bi - ci; let (pa, pb, pc) = ((p - ai).abs(), (p - bi).abs(), (p - ci).abs()); if pa <= pb && pa <= pc { a } else if pb <= pc { b } else { c } }
                _ => return false,
            };
            curr[i] = curr[i].wrapping_add(add);
        }
        if curr.chunks_exact(bpp).any(|px| px[bpp - bd] < 250) { return true; }
        std::mem::swap(&mut prev, &mut curr);
    }
    false
}

fn clean_filename(path: &str) -> String {
    let name = Path::new(path).file_name().and_then(|s| s.to_str()).unwrap_or("file");
    name.split_once('-').filter(|(p, r)| p.len() >= 10 && p.chars().all(|c| c.is_ascii_digit()) && !r.is_empty()).map_or(name, |(_, r)| r).to_owned()
}

fn escape_html(s: &str) -> String { s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;") }

pub fn markdown_to_telegram_html(input: &str) -> String {
    let text = input.replace('\0', "").replace("\r\n", "\n");
    let (mut out, mut in_code, mut lang, mut code, mut first) = (String::with_capacity(text.len() + 32), false, String::new(), String::new(), true);
    let nl = |o: &mut String, f: &mut bool| { if !*f { o.push('\n'); } *f = false; };
    for line in text.lines() {
        if let Some(rest) = line.trim_start().strip_prefix("```") {
            if !in_code { in_code = true; lang = rest.trim().into(); code.clear(); } else {
                nl(&mut out, &mut first);
                let body = escape_html(code.trim_end_matches('\n'));
                out.push_str(&if lang.is_empty() { format!("<pre>{body}</pre>") } else { format!("<pre><code class=\"language-{}\">{body}</code></pre>", escape_html(&lang)) });
                in_code = false;
            }
            continue;
        }
        if in_code { code.push_str(line); code.push('\n'); continue; }
        nl(&mut out, &mut first);
        let t = line.trim_start();
        let h = t.bytes().take_while(|&b| b == b'#').count();
        if (1..=6).contains(&h) && t[h..].starts_with(' ') { out.push_str(&format!("<b>{}</b>", format_inline(&t[h + 1..]))); }
        else if let Some(rest) = t.strip_prefix("- ").or_else(|| t.strip_prefix("* ")) { out.push_str(&format!("{}• {}", &line[..line.len() - t.len()], format_inline(rest))); }
        else { out.push_str(&format_inline(line)); }
    }
    if in_code { nl(&mut out, &mut first); out.push_str(&format!("<pre>{}</pre>", escape_html(code.trim_end_matches('\n')))); }
    out
}

fn format_inline(line: &str) -> String {
    let (mut out, b, mut i) = (String::with_capacity(line.len() + 16), line.as_bytes(), 0);
    while i < b.len() {
        if b[i] == b'`' { if let Some(e) = line[i + 1..].find('`') { out.push_str(&format!("<code>{}</code>", escape_html(&line[i + 1..i + 1 + e]))); i += e + 2; continue; } }
        if b[i] == b'[' {
            if let Some(cb) = line[i + 1..].find(']') {
                let a = i + cb + 2;
                if let Some(cp) = line[a..].strip_prefix('(').and_then(|s| s.find(')')) {
                    let url = &line[a + 1..a + 1 + cp];
                    if url.starts_with("http://") || url.starts_with("https://") {
                        out.push_str(&format!("<a href=\"{}\">{}</a>", escape_html(url), escape_html(&line[i + 1..i + 1 + cb])));
                        i = a + cp + 2; continue;
                    }
                }
            }
        }
        if line[i..].starts_with("**") { if let Some(e) = line[i + 2..].find("**").filter(|&e| e > 0) { out.push_str(&format!("<b>{}</b>", escape_html(&line[i + 2..i + 2 + e]))); i += e + 4; continue; } }
        if b[i] == b'*' && (i == 0 || !b[i - 1].is_ascii_alphanumeric()) {
            if let Some(e) = line[i + 1..].find('*').filter(|&e| e > 0 && !line[i + 1..].starts_with(' ')) {
                out.push_str(&format!("<i>{}</i>", escape_html(&line[i + 1..i + 1 + e]))); i += e + 2; continue;
            }
        }
        let ch = line[i..].chars().next().unwrap();
        match ch { '&' => out.push_str("&amp;"), '<' => out.push_str("&lt;"), '>' => out.push_str("&gt;"), _ => out.push(ch) }
        i += ch.len_utf8();
    }
    out
}

fn split_chunks(text: &str, limit: usize) -> Vec<String> {
    if text.len() <= limit { return vec![text.to_owned()]; }
    let (mut chunks, mut rest) = (Vec::new(), text);
    while rest.len() > limit {
        let b = floor_char_boundary(rest, limit);
        let cut = rest[..b].rfind("\n\n").filter(|&p| p >= b / 2).or_else(|| rest[..b].rfind('\n').filter(|&p| p >= b / 2)).unwrap_or(b);
        chunks.push(rest[..cut].trim_end().to_owned());
        rest = rest[cut..].trim_start();
    }
    if !rest.is_empty() { chunks.push(rest.to_owned()); }
    chunks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markdown_to_html_formats_and_escapes() {
        let html = markdown_to_telegram_html("Role: **Senior Engineer** at *Acme Corp* (<script>).\nSee [careers](https://example.com) and `yohaku cdp`.\n```bash\necho 1 < 2\n```");
        assert!(html.contains("<b>Senior Engineer</b>") && html.contains("<i>Acme Corp</i>") && html.contains("&lt;script&gt;"));
        assert!(html.contains("<a href=\"https://example.com\">careers</a>") && html.contains("<code>yohaku cdp</code>") && html.contains("<pre><code class=\"language-bash\">echo 1 &lt; 2</code></pre>"));
    }

    #[test]
    fn build_user_prompt_includes_quote_and_attachment() {
        let p = build_user_prompt(&json!({"text": "123456", "reply_to_message": {"text": "Enter verification code"}}), Some("/tmp/resume.pdf"));
        assert!(p.contains("[Replying to:") && p.contains("123456") && p.contains("/tmp/resume.pdf"));
    }

    fn make_test_png(color_type: u8, rgba_or_rgb_pixels: &[u8], trns: Option<&[u8]>) -> Vec<u8> {
        use flate2::{write::ZlibEncoder, Compression};
        use std::io::Write;
        fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            out.extend_from_slice(kind);
            out.extend_from_slice(data);
            out.extend_from_slice(&[0, 0, 0, 0]);
        }
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&2u32.to_be_bytes());
        ihdr.extend_from_slice(&1u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, color_type, 0, 0, 0]);
        chunk(&mut png, b"IHDR", &ihdr);
        if let Some(t) = trns { chunk(&mut png, b"tRNS", t); }
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&[0u8]).unwrap();
        enc.write_all(rgba_or_rgb_pixels).unwrap();
        let compressed = enc.finish().unwrap();
        chunk(&mut png, b"IDAT", &compressed);
        chunk(&mut png, b"IEND", &[]);
        png
    }

    #[test]
    fn detects_transparent_pngs_without_misclassifying_opaque_rgba() {
        let opaque_rgb = make_test_png(2, &[255, 0, 0, 0, 255, 0], None);
        assert!(!png_has_transparency(&opaque_rgb));

        let opaque_rgba = make_test_png(6, &[255, 0, 0, 255, 0, 255, 0, 255], None);
        assert!(!png_has_transparency(&opaque_rgba));

        let transparent_rgba = make_test_png(6, &[255, 0, 0, 255, 0, 255, 0, 0], None);
        assert!(png_has_transparency(&transparent_rgba));

        let trns_palette = make_test_png(3, &[0, 1], Some(&[0, 255]));
        assert!(png_has_transparency(&trns_palette));

        let dir = std::env::temp_dir().join(format!("yh-png-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        let (p_op, p_tr) = (dir.join("opaque.png"), dir.join("cutout.png"));
        fs::write(&p_op, &opaque_rgba).unwrap();
        fs::write(&p_tr, &transparent_rgba).unwrap();
        assert!(is_sendable_photo(&p_op.display().to_string()));
        assert!(!is_sendable_photo(&p_tr.display().to_string()));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn telegram_dispatches_distinct_sessions_concurrently_without_blocking_commands() {
        use crate::{agent::AgentOptions, model::{Protocol, ProviderConfig}};
        use std::{io::{BufRead, BufReader, Read, Write}, net::TcpListener, sync::Barrier};

        let barrier = Arc::new(Barrier::new(2));
        let b2 = barrier.clone();
        let llm_l = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let llm_port = llm_l.local_addr().unwrap().port();
        thread::spawn(move || for mut st in llm_l.incoming().flatten() {
            let b = b2.clone();
            thread::spawn(move || {
                let mut r = BufReader::new(st.try_clone().unwrap());
                let (mut l, mut cl) = (String::new(), 0usize);
                while r.read_line(&mut l).unwrap_or(0) > 0 && !l.trim().is_empty() {
                    if let Some((k, v)) = l.trim().split_once(':') { if k.eq_ignore_ascii_case("content-length") { cl = v.trim().parse().unwrap_or(0); } }
                    l.clear();
                }
                let _ = r.read_exact(&mut vec![0u8; cl]);
                b.wait();
                let body = br#"{"choices":[{"message":{"role":"assistant","content":"ok"}}],"usage":{"prompt_tokens":10,"completion_tokens":2}}"#;
                let _ = st.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).as_bytes());
                let _ = st.write_all(body);
            });
        });

        let sent = Arc::new(Mutex::new(Vec::<String>::new()));
        let sent2 = sent.clone();
        let tg_l = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let tg_port = tg_l.local_addr().unwrap().port();
        thread::spawn(move || for mut st in tg_l.incoming().flatten() {
            let s = sent2.clone();
            thread::spawn(move || {
                let mut r = BufReader::new(st.try_clone().unwrap());
                let (mut first, mut l, mut cl) = (String::new(), String::new(), 0usize);
                let _ = r.read_line(&mut first);
                while r.read_line(&mut l).unwrap_or(0) > 0 && !l.trim().is_empty() {
                    if let Some((k, v)) = l.trim().split_once(':') { if k.eq_ignore_ascii_case("content-length") { cl = v.trim().parse().unwrap_or(0); } }
                    l.clear();
                }
                let mut buf = vec![0u8; cl];
                let _ = r.read_exact(&mut buf);
                if first.contains("/sendMessage") {
                    if let Ok(v) = serde_json::from_slice::<Value>(&buf) { if let Some(t) = v["text"].as_str() { s.lock().unwrap().push(t.to_owned()); } }
                }
                let ok = br#"{"ok":true,"result":{"message_id":1}}"#;
                let _ = st.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", ok.len()).as_bytes());
                let _ = st.write_all(ok);
            });
        });

        let dir = std::env::temp_dir().join(format!("yh-tg-par-{}", uuid::Uuid::new_v4().simple()));
        let shared = Arc::new(Shared::new(dir.clone(), ProviderConfig { protocol: Protocol::OpenAiCompat, url: format!("http://127.0.0.1:{llm_port}/v1/chat/completions"), api_key: String::new(), model: "mock".into(), effort: None }, AgentOptions::default(), "tok".into()));
        let bot = Arc::new(TelegramBot { token: "T".into(), api_base: format!("http://127.0.0.1:{tg_port}"), state_dir: dir.clone(), shared, owner_id: Mutex::new(Some("42".into())), active_session: Mutex::new("s1".into()), model_override: Mutex::new(None), session_queues: Mutex::new(HashMap::new()) });
        let mk = |id: i64, text: &str| json!({"message_id": id, "from": {"id": 42, "is_bot": false}, "chat": {"id": 42, "type": "private"}, "text": text});
        bot.dispatch_incoming(mk(1, "task one"));
        bot.dispatch_incoming(mk(2, "/new s2"));
        bot.dispatch_incoming(mk(3, "task two"));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while sent.lock().unwrap().iter().filter(|m| m.as_str() == "ok").count() < 2 && std::time::Instant::now() < deadline { thread::sleep(Duration::from_millis(25)); }
        assert_eq!(sent.lock().unwrap().iter().filter(|m| m.as_str() == "ok").count(), 2);
        let _ = fs::remove_dir_all(&dir);
    }
}
