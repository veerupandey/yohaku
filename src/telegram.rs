use crate::{
    daemon::{self, Request, Shared},
    handoff, schedule,
    session::{env_str, floor_char_boundary, http_client, http_fast, now_ms, sanitize_session_id, SessionPaths},
};
use anyhow::{bail, Context, Result};
use base64::Engine;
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
const ALLOWED_REACTIONS: &[&str] = &[
    "👍", "👎", "❤", "🔥", "🥰", "👏", "😁", "🤔", "🤯", "😱", "🎉", "🤩",
    "🙏", "👌", "🕊", "😍", "💯", "🤣", "⚡", "🏆", "🤨", "😐", "😇", "🤝",
    "✍", "🤗", "🫡", "😎", "👾", "👨‍💻", "👀", "🙈", "🤓",
];

pub struct TelegramBot {
    token: String,
    api_base: String,
    state_dir: PathBuf,
    shared: Arc<Shared>,
    owner_id: Mutex<Option<String>>,
    active_session: Mutex<String>,
    session_queues: Mutex<HashMap<String, mpsc::Sender<Value>>>,
}

impl TelegramBot {
    pub fn new(token: String, owner_id: Option<String>, state_dir: PathBuf, shared: Arc<Shared>) -> Result<Self> {
        let api_base = env_str("TELEGRAM_API_BASE").unwrap_or_else(|| "https://api.telegram.org".into()).trim_end_matches('/').to_owned();
        let initial = env_str("YOHAKU_TELEGRAM_SESSION").unwrap_or_else(|| "telegram".into());
        shared.set_telegram_auth(api_base.clone(), token.clone());
        Ok(Self { token, api_base, state_dir, shared, owner_id: Mutex::new(owner_id), active_session: Mutex::new(initial), session_queues: Mutex::new(HashMap::new()) })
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

    /// Route slash commands immediately (updating `active_session` synchronously on `/new` & `/use`)
    /// and fan out prompts into per-session FIFO worker threads so distinct sessions run concurrently.
    pub fn dispatch_incoming(self: &Arc<Self>, msg: Value) {
        let Some(chat_id) = self.authorize(&msg) else { return };
        let raw = msg["text"].as_str().unwrap_or("").trim();

        if extract_attachment(&msg).is_none() && raw.starts_with('/') {
            let (cmd, arg) = parse_slash(raw);
            if matches!(cmd, "new" | "use") && (cmd == "new" || !arg.is_empty()) {
                let name = if arg.is_empty() { format!("tg-{}", now_ms()) } else { arg.to_owned() };
                *self.active_session.lock().unwrap() = name.clone();
                let (bot, verb) = (self.clone(), if cmd == "new" { "Started" } else { "Switched to" });
                thread::spawn(move || {
                    let _ = SessionPaths::from_root(&bot.shared.state_dir, &name).ensure_dirs();
                    let _ = bot.send_text(chat_id, &format!("{verb} session: `{name}`"), None);
                });
                return;
            }
            if matches!(cmd, "start" | "help" | "sessions" | "skills" | "schedules" | "secrets" | "handoff" | "reset" | "stop" | "meter" | "cdp") {
                let (text_owned, bot) = (raw.to_owned(), self.clone());
                thread::spawn(move || bot.handle_command(chat_id, &text_owned));
                return;
            }
        }

        let session = self.active_session.lock().unwrap().clone();
        let tx = self.session_queues.lock().unwrap().entry(sanitize_session_id(&session)).or_insert_with(|| {
            let (tx, rx) = mpsc::channel::<Value>();
            let (bot, sess) = (self.clone(), session.clone());
            thread::spawn(move || while let Ok(m) = rx.recv() {
                bot.handle_prompt(&sess, m["chat"]["id"].as_i64().unwrap_or(chat_id), &m);
            });
            tx
        }).clone();
        let _ = tx.send(msg);
    }

    fn handle_prompt(&self, session: &str, chat_id: i64, msg: &Value) {
        let (msg_id, attachment) = (msg["message_id"].as_i64(), extract_attachment(msg));
        let _ = fs::write(self.state_dir.join("telegram-chat.txt"), format!("{chat_id}\n"));

        if let Some(mid) = msg_id {
            self.shared.set_telegram_target(session, chat_id, mid);
            let emoji = pick_arrival_reaction(msg["text"].as_str().or_else(|| msg["caption"].as_str()).unwrap_or(""), attachment.is_some(), mid);
            let (base, tok) = (self.api_base.clone(), self.token.clone());
            thread::spawn(move || { let _ = send_reaction(&base, &tok, chat_id, mid, emoji); });
        }

        let stop_typing = Arc::new(AtomicBool::new(false));
        let (flag, url) = (stop_typing.clone(), format!("{}/bot{}/sendChatAction", self.api_base, self.token));
        thread::spawn(move || while !flag.load(Ordering::Relaxed) {
            let _ = http_fast().post(&url).json(&json!({"chat_id": chat_id, "action": "typing"})).send();
            for _ in 0..40 { if flag.load(Ordering::Relaxed) { break; } thread::sleep(Duration::from_millis(100)); }
        });

        let result = (|| -> Result<()> {
            let (mut saved, mut transcript, mut images) = (None, None, Vec::new());
            if let Some(att) = attachment {
                if att.size.is_none_or(|s| s as usize <= MAX_FILE_BYTES) {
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
                        if let Some(url) = image_data_url(&bytes, &safe, &att.mime) { images.push(url); }
                        if matches!(att.kind, "voice" | "audio") { transcript = transcribe_audio(&bytes, &safe); }
                        saved = Some(dest.display().to_string());
                    }
                }
            }
            let prompt = build_user_prompt_with_transcript(msg, saved.as_deref(), transcript.as_deref());
            if prompt.is_empty() { return Ok(()); }
            let res = daemon::dispatch(
                Request::Say { session: session.to_owned(), text: prompt, images, parent_session: None, model: None, max_rounds: None, fresh: false },
                &self.shared,
            )?;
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
        let reply = match cmd {
            "start" | "help" => format!(
                "Connected to Yohaku (session: `{active}`).\n\nCommands:\n\
                 - /new [name] · /use <name> · /sessions\n- /skills · /schedules · /secrets\n\
                 - /handoff <secret NAME | browser>\n- /reset · /stop [session|all] · /meter · /cdp"
            ),
            "sessions" => match daemon::dispatch(Request::Sessions, &self.shared) {
                Ok(v) => {
                    let cur = sanitize_session_id(&active);
                    let running: HashSet<String> = str_array(&v["active"]).into_iter().collect();
                    let list: Vec<String> = str_array(&v["sessions"]).into_iter().map(|s| {
                        let tags: Vec<&str> = [(s == cur, "active"), (running.contains(&s), "running")].into_iter().filter(|(b, _)| *b).map(|(_, l)| l).collect();
                        if tags.is_empty() { format!("- `{s}`") } else { format!("- `{s}` ({})", tags.join(", ")) }
                    }).collect();
                    if list.is_empty() { "No sessions yet.".into() } else { list.join("\n") }
                }
                Err(e) => format!("Error: {e:#}"),
            },
            "skills" => match daemon::dispatch(Request::Skills, &self.shared) {
                Ok(v) => {
                    let list = str_array(&v["skills"]);
                    if list.is_empty() { "No skills learned yet.".into() } else { format!("**Learned skills**\n{}", list.iter().map(|s| format!("- `{s}`")).collect::<Vec<_>>().join("\n")) }
                }
                Err(e) => format!("Error: {e:#}"),
            },
            "schedules" => schedule::format_summary(&schedule::load(&self.state_dir)),
            "secrets" => match daemon::dispatch(Request::Secrets, &self.shared) {
                Ok(v) => {
                    let list = str_array(&v["secrets"]);
                    if list.is_empty() { "No blind secrets stored. Use `/handoff secret <name>`.".into() } else { format!("**Blind secrets** (auto-redacted)\n{}", list.iter().map(|s| format!("- `{s}`")).collect::<Vec<_>>().join("\n")) }
                }
                Err(e) => format!("Error: {e:#}"),
            },
            "handoff" => {
                let mut parts = arg.split_whitespace();
                let (mode, target) = (parts.next().unwrap_or(""), parts.next());
                if mode != "browser" && !(mode == "secret" && target.is_some()) {
                    "Usage:\n- `/handoff secret <name>`\n- `/handoff browser`".into()
                } else {
                    let label = match (mode, target) {
                        ("secret", Some(n)) => format!("One-time secret drop for `YOHAKU_SECRET_{}`", n.to_ascii_uppercase()),
                        _ => "One-time live browser login".into(),
                    };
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
                match cancelled.len() {
                    0 => "Nothing is running.".into(),
                    1 => format!("Stopping `{}`.", cancelled[0]),
                    _ => format!("Stopping: {}", cancelled.iter().map(|s| format!("`{s}`")).collect::<Vec<_>>().join(", ")),
                }
            }
            "meter" => match daemon::dispatch(Request::Meter { session: active.clone() }, &self.shared) {
                Ok(v) => format!("**{active}**\n`{}`", v["summary"].as_str().unwrap_or("")),
                Err(e) => format!("Error: {e:#}"),
            },
            "cdp" => match daemon::dispatch(Request::Cdp, &self.shared) {
                Ok(v) if v["connected"].as_bool() == Some(true) => format!("Chrome CDP connected:\n`{}`", v["ws_url"].as_str().unwrap_or("")),
                Ok(_) => "No signed-in Chrome CDP detected. Run `yohaku connect browser`.".into(),
                Err(e) => format!("Error: {e:#}"),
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

fn str_array(v: &Value) -> Vec<String> {
    v.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect()
}

fn parse_slash(raw: &str) -> (&str, &str) {
    let mut p = raw.splitn(2, char::is_whitespace);
    let cmd = p.next().unwrap_or("").trim_start_matches('/');
    (cmd.split('@').next().unwrap_or(cmd), p.next().unwrap_or("").trim())
}

fn tg_json_api(api_base: &str, token: &str, method: &str, body: &Value) -> Result<Value> {
    let resp = http_client().post(format!("{}/bot{token}/{method}", api_base.trim_end_matches('/'))).json(body).send().with_context(|| format!("Telegram {method} failed"))?;
    let status = resp.status();
    let data: Value = resp.json().unwrap_or(Value::Null);
    if !status.is_success() || data["ok"].as_bool() != Some(true) {
        bail!("Telegram {method} HTTP {status}: {}", data["description"].as_str().unwrap_or("failed"));
    }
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
    let (photos, others): (Vec<&str>, Vec<&str>) = paths.iter().map(String::as_str).partition(|p| is_photo(p));
    let base = api_base.trim_end_matches('/');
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
    let (method, field) = if is_photo(&name) { ("sendPhoto", "photo") } else if name.to_ascii_lowercase().ends_with(".mp4") { ("sendVideo", "video") } else { ("sendDocument", "document") };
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

pub fn build_user_prompt_with_transcript(msg: &Value, saved_path: Option<&str>, transcript: Option<&str>) -> String {
    let mut parts = Vec::new();
    let quote = msg["reply_to_message"]["text"].as_str().or_else(|| msg["reply_to_message"]["caption"].as_str()).map(str::trim).unwrap_or("");
    if !quote.is_empty() { parts.push(format!("[Replying to: {}]", json!(&quote[..floor_char_boundary(quote, 600)]))); }
    let text = msg["text"].as_str().or_else(|| msg["caption"].as_str()).map(str::trim).unwrap_or("");
    if !text.is_empty() { parts.push(text.to_owned()); }
    if let Some(t) = transcript.map(str::trim).filter(|s| !s.is_empty()) { parts.push(format!("[Voice transcript]: {t}")); }
    if let Some(p) = saved_path { parts.push(format!("[Incoming attachment saved at: {p}]")); }
    parts.join("\n\n")
}

fn transcribe_audio(bytes: &[u8], filename: &str) -> Option<String> {
    let key = env_str("OPENAI_API_KEY").or_else(|| {
        (env_str("YOHAKU_MODEL_URL").is_some_and(|u| u.contains("api.openai.com")) || env_str("YOHAKU_MODEL_PROTOCOL").as_deref() == Some("openai_responses"))
            .then(|| env_str("YOHAKU_MODEL_KEY")).flatten()
    })?;
    for model in ["gpt-4o-mini-transcribe", "whisper-1"] {
        let form = multipart::Form::new().text("model", model).part("file", multipart::Part::bytes(bytes.to_vec()).file_name(filename.to_owned()));
        if let Some(t) = http_client().post("https://api.openai.com/v1/audio/transcriptions").bearer_auth(&key).multipart(form).send().ok()
            .filter(|r| r.status().is_success())
            .and_then(|r| r.json::<Value>().ok())
            .and_then(|d| d["text"].as_str().map(|s| s.trim().to_owned()))
            .filter(|s| !s.is_empty())
        {
            return Some(t);
        }
    }
    None
}

fn image_data_url(bytes: &[u8], name: &str, mime: &str) -> Option<String> {
    let media = if bytes.starts_with(&[0xff, 0xd8, 0xff]) { "image/jpeg" }
        else if bytes.starts_with(&[0x89, 0x50, 0x4e, 0x47]) { "image/png" }
        else if mime.eq_ignore_ascii_case("image/webp") || name.to_ascii_lowercase().ends_with(".webp") { "image/webp" }
        else if mime.eq_ignore_ascii_case("image/gif") || name.to_ascii_lowercase().ends_with(".gif") { "image/gif" }
        else { return None };
    Some(format!("data:{media};base64,{}", base64::engine::general_purpose::STANDARD.encode(bytes)))
}

fn is_photo(path: &str) -> bool {
    let l = path.to_ascii_lowercase();
    l.ends_with(".jpg") || l.ends_with(".jpeg") || l.ends_with(".png") || l.ends_with(".webp")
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
            if !in_code { in_code = true; lang = rest.trim().into(); code.clear(); }
            else {
                nl(&mut out, &mut first);
                let body = escape_html(code.trim_end_matches('\n'));
                if lang.is_empty() { out.push_str(&format!("<pre>{body}</pre>")); }
                else { out.push_str(&format!("<pre><code class=\"language-{}\">{body}</code></pre>", escape_html(&lang))); }
                in_code = false;
            }
            continue;
        }
        if in_code { code.push_str(line); code.push('\n'); continue; }
        nl(&mut out, &mut first);
        let t = line.trim_start();
        let h = t.bytes().take_while(|&b| b == b'#').count();
        if (1..=6).contains(&h) && t[h..].starts_with(' ') { out.push_str(&format!("<b>{}</b>", format_inline(&t[h + 1..]))); }
        else if let Some(rest) = t.strip_prefix("- ").or_else(|| t.strip_prefix("* ")) {
            out.push_str(&format!("{}• {}", &line[..line.len() - t.len()], format_inline(rest)));
        } else { out.push_str(&format_inline(line)); }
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
                        i = a + cp + 2;
                        continue;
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

pub fn normalize_reaction_emoji(raw: &str) -> &'static str {
    let (t, s) = (raw.trim(), raw.trim().trim_end_matches('\u{fe0f}'));
    ALLOWED_REACTIONS.iter().copied().find(|&a| t == a || s == a)
        .or_else(|| ["👍", "🙏", "👏", "👌", "✍"].into_iter().find(|p| t.starts_with(p)))
        .unwrap_or("👍")
}

pub fn pick_arrival_reaction(text: &str, has_attachment: bool, msg_id: i64) -> &'static str {
    let (l, idx) = (text.trim().to_ascii_lowercase(), (msg_id.unsigned_abs() as usize) % 2);
    if has_attachment { return ["👀", "👌"][idx]; }
    if ["thank", "awesome", "love it"].iter().any(|k| l.contains(k)) { return ["🙏", "🔥"][idx]; }
    if ["http://", "https://", "linkedin", "apply", "screenshot", "check"].iter().any(|k| l.contains(k)) { return ["👀", "🫡"][idx]; }
    if ["fix", "bug", "error", "build", "code", "git"].iter().any(|k| l.contains(k)) { return ["👨‍💻", "⚡"][idx]; }
    if ["write", "draft", "email"].iter().any(|k| l.contains(k)) { return "✍"; }
    if l.ends_with('?') || ["how ", "why ", "what "].iter().any(|k| l.starts_with(k)) { return ["🤔", "👀"][idx]; }
    if l.len() <= 20 && (l.chars().all(|c| c.is_ascii_digit() || c.is_whitespace()) || matches!(l.as_str(), "yes" | "ok" | "okay" | "sure" | "go ahead" | "do it" | "yep")) {
        return ["👍", "⚡"][idx];
    }
    ["👀", "👍", "👌", "⚡"][(msg_id.unsigned_abs() as usize) % 4]
}

pub fn send_reaction(api_base: &str, token: &str, chat_id: i64, message_id: i64, emoji: &str) -> Result<String> {
    let normalized = normalize_reaction_emoji(emoji);
    let resp = http_fast()
        .post(format!("{}/bot{token}/setMessageReaction", api_base.trim_end_matches('/')))
        .json(&json!({"chat_id": chat_id, "message_id": message_id, "reaction": [{"type": "emoji", "emoji": normalized}]}))
        .send().context("Telegram setMessageReaction failed")?;
    let status = resp.status();
    let data: Value = resp.json().unwrap_or(Value::Null);
    if !status.is_success() || data["ok"].as_bool() != Some(true) {
        bail!("Telegram setMessageReaction HTTP {status}: {}", data["description"].as_str().unwrap_or("failed"));
    }
    Ok(normalized.to_owned())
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
        let p = build_user_prompt_with_transcript(&json!({"text": "12345678", "reply_to_message": {"text": "Enter the 8-digit code"}}), Some("/tmp/inbox/resume.pdf"), None);
        assert!(p.contains("[Replying to: \"Enter the 8-digit code\"]") && p.contains("12345678") && p.contains("[Incoming attachment saved at: /tmp/inbox/resume.pdf]"));
        let vp = build_user_prompt_with_transcript(&json!({}), Some("/tmp/voice.ogg"), Some("check my inbox"));
        assert!(vp.contains("[Voice transcript]: check my inbox") && vp.contains("[Incoming attachment saved at: /tmp/voice.ogg]"));
    }

    #[test]
    fn normalizes_and_validates_reaction_emojis() {
        assert_eq!((normalize_reaction_emoji("❤️"), normalize_reaction_emoji("✍️"), normalize_reaction_emoji("👨‍💻"), normalize_reaction_emoji("not-an-emoji")), ("❤", "✍", "👨‍💻", "👍"));
        assert_eq!((pick_arrival_reaction("thanks!", false, 2), pick_arrival_reaction("Please apply https://example.com/job", false, 2), pick_arrival_reaction("12345678", false, 2)), ("🙏", "👀", "👍"));
    }

    #[test]
    fn telegram_dispatches_distinct_sessions_concurrently_without_blocking_commands() {
        use crate::{agent::AgentOptions, model::{Protocol, ProviderConfig}};
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;

        let dir = std::env::temp_dir().join(format!("yh-tg-par-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        let sent_texts: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let sent_c = sent_texts.clone();
        let tg_l = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let tg_port = tg_l.local_addr().unwrap().port();
        thread::spawn(move || for mut s in tg_l.incoming().flatten() {
            let sr = sent_c.clone();
            thread::spawn(move || {
                let mut r = BufReader::new(s.try_clone().unwrap());
                let (mut req_line, mut l, mut cl) = (String::new(), String::new(), 0usize);
                if r.read_line(&mut req_line).unwrap_or(0) == 0 { return; }
                while r.read_line(&mut l).unwrap_or(0) > 0 && !l.trim().is_empty() {
                    if let Some((k, v)) = l.trim().split_once(':') { if k.eq_ignore_ascii_case("content-length") { cl = v.trim().parse().unwrap_or(0); } }
                    l.clear();
                }
                let mut b = vec![0u8; cl];
                let _ = r.read_exact(&mut b);
                if req_line.contains("/sendMessage") {
                    if let Some(t) = serde_json::from_slice::<Value>(&b).ok().and_then(|v| v["text"].as_str().map(str::to_owned)) { sr.lock().unwrap().push(t); }
                }
                let resp = br#"{"ok":true,"result":{"message_id":1}}"#;
                let _ = s.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", resp.len()).as_bytes());
                let _ = s.write_all(resp);
            });
        });

        let (release_slow, slow_started) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
        let (rel2, st2) = (release_slow.clone(), slow_started.clone());
        let llm_l = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let llm_port = llm_l.local_addr().unwrap().port();
        thread::spawn(move || for mut s in llm_l.incoming().flatten() {
            let (rel, st) = (rel2.clone(), st2.clone());
            thread::spawn(move || {
                let mut r = BufReader::new(s.try_clone().unwrap());
                let (mut l, mut cl) = (String::new(), 0usize);
                while r.read_line(&mut l).unwrap_or(0) > 0 && !l.trim().is_empty() {
                    if let Some((k, v)) = l.trim().split_once(':') { if k.eq_ignore_ascii_case("content-length") { cl = v.trim().parse().unwrap_or(0); } }
                    l.clear();
                }
                let mut b = vec![0u8; cl];
                let _ = r.read_exact(&mut b);
                let reply = if String::from_utf8_lossy(&b).contains("slow-task") {
                    st.store(true, Ordering::Relaxed);
                    while !rel.load(Ordering::Relaxed) { thread::sleep(Duration::from_millis(20)); }
                    "slow-done"
                } else { "fast-done" };
                let resp = serde_json::to_vec(&json!({"choices": [{"message": {"role": "assistant", "content": reply}}], "usage": {"prompt_tokens": 10, "completion_tokens": 5}})).unwrap();
                let _ = s.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", resp.len()).as_bytes());
                let _ = s.write_all(&resp);
            });
        });

        let shared = Arc::new(Shared::new(dir.clone(), ProviderConfig { protocol: Protocol::OpenAiCompat, url: format!("http://127.0.0.1:{llm_port}/v1/chat/completions"), api_key: String::new(), model: "mock".into() }, AgentOptions::default(), "tok".into()));
        let bot = Arc::new(TelegramBot { token: "T".into(), api_base: format!("http://127.0.0.1:{tg_port}"), state_dir: dir.clone(), shared, owner_id: Mutex::new(Some("42".into())), active_session: Mutex::new("s1".into()), session_queues: Mutex::new(HashMap::new()) });
        let mk = |id: i64, text: &str| json!({"message_id": id, "from": {"id": 42, "is_bot": false}, "chat": {"id": 42, "type": "private"}, "text": text});

        bot.dispatch_incoming(mk(1, "slow-task"));
        for _ in 0..100 { if slow_started.load(Ordering::Relaxed) { break; } thread::sleep(Duration::from_millis(20)); }
        assert!(slow_started.load(Ordering::Relaxed));

        bot.dispatch_incoming(mk(2, "/new s2"));
        bot.dispatch_incoming(mk(3, "fast-task"));
        bot.dispatch_incoming(mk(4, "/sessions"));

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let texts = sent_texts.lock().unwrap().clone();
            if texts.iter().any(|t| t.contains("fast-done")) && texts.iter().any(|t| t.contains("s1") && t.contains("running")) {
                assert!(!texts.iter().any(|t| t.contains("slow-done")));
                break;
            }
            assert!(std::time::Instant::now() < deadline, "got: {texts:?}");
            thread::sleep(Duration::from_millis(25));
        }
        release_slow.store(true, Ordering::Relaxed);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !sent_texts.lock().unwrap().iter().any(|t| t.contains("slow-done")) { assert!(std::time::Instant::now() < deadline); thread::sleep(Duration::from_millis(25)); }
        let _ = fs::remove_dir_all(&dir);
    }
}
