use crate::{
    daemon::{self, Request, Shared},
    handoff, schedule,
    session::now_ms,
};
use anyhow::{bail, Context, Result};
use base64::Engine;
use reqwest::blocking::{multipart, Client};
use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    thread,
    time::Duration,
};

const MAX_FILE_BYTES: usize = 20 * 1024 * 1024;

pub struct TelegramBot {
    token: String,
    api_base: String,
    http: Client,
    state_dir: PathBuf,
    shared: Arc<Shared>,
    owner_id: Mutex<Option<String>>,
    active_session: Mutex<String>,
}

impl TelegramBot {
    pub fn new(
        token: String,
        owner_id: Option<String>,
        state_dir: PathBuf,
        shared: Arc<Shared>,
    ) -> Result<Self> {
        let api_base = std::env::var("TELEGRAM_API_BASE")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| "https://api.telegram.org".into())
            .trim_end_matches('/')
            .to_owned();
        let initial_session = std::env::var("YOHAKU_TELEGRAM_SESSION")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| "telegram".into());
        let http = Client::builder().timeout(Duration::from_secs(40)).build()?;
        shared.set_telegram_auth(api_base.clone(), token.clone());
        Ok(Self {
            token,
            api_base,
            http,
            state_dir,
            shared,
            owner_id: Mutex::new(owner_id),
            active_session: Mutex::new(initial_session),
        })
    }

    fn url(&self, method: &str) -> String {
        format!("{}/bot{}/{method}", self.api_base, self.token)
    }

    fn tg_json(&self, method: &str, body: &Value) -> Result<Value> {
        let resp = self
            .http
            .post(self.url(method))
            .json(body)
            .send()
            .with_context(|| format!("Telegram {method} request failed"))?;
        let status = resp.status();
        let data: Value = resp.json().unwrap_or(Value::Null);
        if !status.is_success() || data["ok"].as_bool() != Some(true) {
            bail!(
                "Telegram {method} HTTP {status}: {}",
                data["description"].as_str().unwrap_or("failed")
            );
        }
        Ok(data["result"].clone())
    }

    fn send_text(&self, chat_id: i64, text: &str, reply_to: Option<i64>) -> Result<()> {
        let clean = text.replace('\0', "");
        let clean = clean.trim();
        let clean = if clean.is_empty() { "Done." } else { clean };
        let chunks = split_chunks(clean, 3900);
        for (i, chunk) in chunks.iter().enumerate() {
            let mut body = json!({
                "chat_id": chat_id,
                "text": markdown_to_telegram_html(chunk),
                "parse_mode": "HTML",
                "link_preview_options": { "is_disabled": true },
            });
            if i == 0 {
                if let Some(mid) = reply_to {
                    body["reply_parameters"] = json!({"message_id": mid, "allow_sending_without_reply": true});
                }
            }
            if self.tg_json("sendMessage", &body).is_err() {
                body["text"] = json!(chunk);
                if let Some(obj) = body.as_object_mut() {
                    obj.remove("parse_mode");
                }
                let _ = self.tg_json("sendMessage", &body);
            }
        }
        Ok(())
    }

    fn send_outbox_files(&self, chat_id: i64, paths: &[String], reply_to: Option<i64>) -> Result<()> {
        let photos: Vec<&str> = paths.iter().map(String::as_str).filter(|p| is_photo(p)).collect();
        let others: Vec<&str> = paths.iter().map(String::as_str).filter(|p| !is_photo(p)).collect();

        for (batch_idx, batch) in photos.chunks(10).enumerate() {
            if batch.len() >= 2 {
                let mut form = multipart::Form::new().text("chat_id", chat_id.to_string());
                if batch_idx == 0 {
                    if let Some(mid) = reply_to {
                        form = form.text(
                            "reply_parameters",
                            json!({"message_id": mid, "allow_sending_without_reply": true}).to_string(),
                        );
                    }
                }
                let mut media = Vec::new();
                for (i, path) in batch.iter().enumerate() {
                    let bytes = fs::read(path)?;
                    let name = clean_filename(path);
                    let field = format!("photo{i}");
                    form = form.part(field.clone(), multipart::Part::bytes(bytes).file_name(name));
                    media.push(json!({"type": "photo", "media": format!("attach://{field}")}));
                }
                form = form.text("media", Value::Array(media).to_string());
                let resp = self.http.post(self.url("sendMediaGroup")).multipart(form).send()?;
                if !resp.status().is_success() {
                    bail!("Telegram sendMediaGroup HTTP {}", resp.status());
                }
            } else if let Some(single) = batch.first() {
                self.send_single_file(chat_id, single, reply_to)?;
            }
        }

        for path in others {
            self.send_single_file(chat_id, path, reply_to)?;
        }
        Ok(())
    }

    fn send_single_file(&self, chat_id: i64, path: &str, reply_to: Option<i64>) -> Result<()> {
        let bytes = fs::read(path)?;
        let name = clean_filename(path);
        let (method, field) = if is_photo(&name) {
            ("sendPhoto", "photo")
        } else if name.to_ascii_lowercase().ends_with(".mp4") {
            ("sendVideo", "video")
        } else {
            ("sendDocument", "document")
        };
        let mut form = multipart::Form::new()
            .text("chat_id", chat_id.to_string())
            .part(field, multipart::Part::bytes(bytes).file_name(name));
        if let Some(mid) = reply_to {
            form = form.text(
                "reply_parameters",
                json!({"message_id": mid, "allow_sending_without_reply": true}).to_string(),
            );
        }
        let resp = self.http.post(self.url(method)).multipart(form).send()?;
        if !resp.status().is_success() {
            bail!("Telegram {method} HTTP {}", resp.status());
        }
        Ok(())
    }

    fn download_attachment(&self, file_id: &str, size: Option<u64>) -> Result<Option<Vec<u8>>> {
        if size.is_some_and(|s| s as usize > MAX_FILE_BYTES) {
            return Ok(None);
        }
        let info = self.tg_json("getFile", &json!({"file_id": file_id}))?;
        let Some(file_path) = info["file_path"].as_str() else {
            return Ok(None);
        };
        let url = format!("{}/file/bot{}/{file_path}", self.api_base, self.token);
        let resp = self.http.get(url).send()?;
        if !resp.status().is_success() {
            bail!("Telegram file download HTTP {}", resp.status());
        }
        Ok(Some(resp.bytes()?.to_vec()))
    }

    pub fn handle_message(&self, msg: &Value) {
        if msg["chat"]["type"].as_str() != Some("private") || msg["from"]["is_bot"].as_bool() == Some(true) {
            return;
        }
        let Some(from_id) = msg["from"]["id"].as_i64().map(|n| n.to_string()) else {
            return;
        };
        let Some(chat_id) = msg["chat"]["id"].as_i64() else {
            return;
        };
        let msg_id = msg["message_id"].as_i64();

        {
            let mut owner = self.owner_id.lock().unwrap();
            match owner.as_deref() {
                None => {
                    eprintln!("Paired with Telegram owner {from_id}");
                    *owner = Some(from_id.clone());
                }
                Some(expected) if expected != from_id => return,
                _ => {}
            }
        }

        let attachment = extract_attachment(msg);
        let raw_text = msg["text"].as_str().unwrap_or("").trim();

        if attachment.is_none() && raw_text.starts_with('/') {
            if self.handle_command(chat_id, raw_text) {
                return;
            }
        }

        let session = self.active_session.lock().unwrap().clone();
        let _ = fs::write(self.state_dir.join("telegram-chat.txt"), format!("{chat_id}\n"));
        if let Some(mid) = msg_id {
            self.shared.set_telegram_target(&session, chat_id, mid);
            let arrival_emoji = pick_arrival_reaction(
                msg["text"].as_str().or_else(|| msg["caption"].as_str()).unwrap_or(""),
                attachment.is_some(),
                mid,
            );
            let react_base = self.api_base.clone();
            let react_token = self.token.clone();
            thread::spawn(move || {
                let _ = send_reaction(&react_base, &react_token, chat_id, mid, arrival_emoji);
            });
        }
        let stop_typing = Arc::new(AtomicBool::new(false));
        let typing_flag = stop_typing.clone();
        let typing_url = self.url("sendChatAction");
        let typing_client = self.http.clone();
        thread::spawn(move || {
            while !typing_flag.load(Ordering::Relaxed) {
                let _ = typing_client
                    .post(&typing_url)
                    .json(&json!({"chat_id": chat_id, "action": "typing"}))
                    .send();
                for _ in 0..40 {
                    if typing_flag.load(Ordering::Relaxed) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(100));
                }
            }
        });

        let result = (|| -> Result<()> {
            let mut saved_path: Option<String> = None;
            let mut voice_transcript: Option<String> = None;
            let mut images: Vec<String> = Vec::new();
            if let Some(att) = attachment {
                let info = daemon::dispatch(
                    Request::SessionInfo { session: session.clone() },
                    &self.shared,
                )?;
                let inbox = PathBuf::from(info["inbox"].as_str().unwrap_or("/tmp"));
                fs::create_dir_all(&inbox)?;
                if let Some(bytes) = self.download_attachment(&att.id, att.size)? {
                    let fallback = format!(
                        "{}-{}{}",
                        att.kind,
                        msg_id.unwrap_or(0),
                        match att.kind {
                            "photo" => ".jpg",
                            "voice" => ".ogg",
                            _ => "",
                        }
                    );
                    let safe: String = if att.filename.is_empty() { fallback } else { att.filename }
                        .chars()
                        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '_' })
                        .take(120)
                        .collect();
                    let dest = inbox.join(format!("{}-{safe}", now_ms()));
                    fs::write(&dest, &bytes)?;
                    if let Some(url) = image_data_url(&bytes, &safe, &att.mime) {
                        images.push(url);
                    }
                    if matches!(att.kind, "voice" | "audio") {
                        voice_transcript = transcribe_audio(&bytes, &safe);
                    }
                    saved_path = Some(dest.display().to_string());
                }
            }

            let prompt = build_user_prompt_with_transcript(
                msg,
                saved_path.as_deref(),
                voice_transcript.as_deref(),
            );
            if prompt.is_empty() {
                return Ok(());
            }

            let res = daemon::dispatch(
                Request::Say {
                    session,
                    text: prompt,
                    images,
                },
                &self.shared,
            )?;
            if let Some(reply) = res["reply"].as_str().filter(|s| !s.trim().is_empty()) {
                let _ = self.send_text(chat_id, reply, msg_id);
            }
            let files: Vec<String> = res["files"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
            if !files.is_empty() {
                self.send_outbox_files(chat_id, &files, msg_id)?;
            }
            Ok(())
        })();

        stop_typing.store(true, Ordering::Relaxed);
        if let Err(err) = result {
            let _ = self.send_text(chat_id, &format!("Error: {err:#}"), msg_id);
        }
    }

    fn handle_command(&self, chat_id: i64, raw: &str) -> bool {
        let mut parts = raw.splitn(2, char::is_whitespace);
        let cmd = parts.next().unwrap_or("").trim_start_matches('/');
        let cmd = cmd.split('@').next().unwrap_or(cmd);
        let arg = parts.next().unwrap_or("").trim();

        match cmd {
            "start" | "help" => {
                let session = self.active_session.lock().unwrap().clone();
                let _ = self.send_text(
                    chat_id,
                    &format!(
                        "Connected to Yohaku (session: `{session}`).\n\n\
                         Commands:\n\
                         - /new [name] — start a session\n\
                         - /use <name> — switch session\n\
                         - /sessions — list sessions\n\
                         - /skills — list learned playbooks\n\
                         - /schedules — list scheduled reminders\n\
                         - /secrets — list blind secret names\n\
                         - /handoff <secret NAME | browser> — 1-time secure link\n\
                         - /reset — clear history\n\
                         - /stop — cancel active turn\n\
                         - /meter — token & cost stats\n\
                         - /cdp — Chrome CDP status"
                    ),
                    None,
                );
                true
            }
            "new" => {
                let name = if arg.is_empty() {
                    format!("tg-{}", now_ms())
                } else {
                    arg.to_owned()
                };
                *self.active_session.lock().unwrap() = name.clone();
                let _ = daemon::dispatch(Request::SessionInfo { session: name.clone() }, &self.shared);
                let _ = self.send_text(chat_id, &format!("Started session: `{name}`"), None);
                true
            }
            "use" if !arg.is_empty() => {
                *self.active_session.lock().unwrap() = arg.to_owned();
                let _ = daemon::dispatch(Request::SessionInfo { session: arg.to_owned() }, &self.shared);
                let _ = self.send_text(chat_id, &format!("Switched to session: `{arg}`"), None);
                true
            }
            "sessions" => {
                let current = self.active_session.lock().unwrap().clone();
                let text = match daemon::dispatch(Request::Sessions, &self.shared) {
                    Ok(v) => {
                        let list: Vec<String> = v["sessions"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(Value::as_str)
                            .map(|s| format!("- `{s}`{}", if s == current { " (active)" } else { "" }))
                            .collect();
                        if list.is_empty() { "No sessions yet.".into() } else { list.join("\n") }
                    }
                    Err(e) => format!("Error: {e:#}"),
                };
                let _ = self.send_text(chat_id, &text, None);
                true
            }
            "skills" => {
                let text = match daemon::dispatch(Request::Skills, &self.shared) {
                    Ok(v) => {
                        let list: Vec<String> = v["skills"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(Value::as_str)
                            .map(|s| format!("- `{s}`"))
                            .collect();
                        if list.is_empty() {
                            "No skills learned yet. Yohaku creates playbooks in `$YOHAKU_SKILLS` as it solves recurring workflows.".into()
                        } else {
                            format!("**Learned skills**\n{}", list.join("\n"))
                        }
                    }
                    Err(e) => format!("Error: {e:#}"),
                };
                let _ = self.send_text(chat_id, &text, None);
                true
            }
            "schedules" => {
                let jobs = schedule::load(&self.state_dir);
                let _ = self.send_text(chat_id, &schedule::format_summary(&jobs), None);
                true
            }
            "secrets" => {
                let text = match daemon::dispatch(Request::Secrets, &self.shared) {
                    Ok(v) => {
                        let list: Vec<String> = v["secrets"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(Value::as_str)
                            .map(|s| format!("- `{s}`"))
                            .collect();
                        if list.is_empty() {
                            "No blind secrets stored. Use `/handoff secret <name>` to add one safely without pasting passwords into chat.".into()
                        } else {
                            format!("**Blind secrets** (auto-redacted)\n{}", list.join("\n"))
                        }
                    }
                    Err(e) => format!("Error: {e:#}"),
                };
                let _ = self.send_text(chat_id, &text, None);
                true
            }
            "handoff" => {
                let mut hparts = arg.split_whitespace();
                let mode = hparts.next().unwrap_or("");
                let target = hparts.next();
                if mode != "browser" && !(mode == "secret" && target.is_some()) {
                    let _ = self.send_text(chat_id, "Usage:\n- `/handoff secret <name>`\n- `/handoff browser`", None);
                    return true;
                }
                match handoff::start(&self.state_dir, mode, target, None, 300, false) {
                    Ok(session) => {
                        let url = session.url.clone();
                        let label = match (mode, target) {
                            ("secret", Some(n)) => format!("One-time secret drop for `YOHAKU_SECRET_{}`", n.to_ascii_uppercase()),
                            _ => "One-time live browser login".into(),
                        };
                        let _ = self.send_text(
                            chat_id,
                            &format!("{label} (expires in 5 min, burns after 1 use):\n{url}"),
                            None,
                        );
                        thread::spawn(move || {
                            let _ = session.wait();
                        });
                    }
                    Err(err) => {
                        let _ = self.send_text(chat_id, &format!("Handoff failed: {err:#}"), None);
                    }
                }
                true
            }
            "reset" => {
                let session = self.active_session.lock().unwrap().clone();
                let _ = daemon::dispatch(Request::Reset { session: session.clone() }, &self.shared);
                let _ = self.send_text(chat_id, &format!("Reset session `{session}`."), None);
                true
            }
            "stop" => {
                let session = self.active_session.lock().unwrap().clone();
                let stopped = daemon::dispatch(Request::Stop { session }, &self.shared)
                    .ok()
                    .and_then(|v| v["stopped"].as_bool())
                    .unwrap_or(false);
                let _ = self.send_text(chat_id, if stopped { "Stopping current turn." } else { "Nothing is running." }, None);
                true
            }
            "meter" => {
                let session = self.active_session.lock().unwrap().clone();
                let text = match daemon::dispatch(Request::Meter { session: session.clone() }, &self.shared) {
                    Ok(v) => format!("**{session}**\n`{}`", v["summary"].as_str().unwrap_or("")),
                    Err(e) => format!("Error: {e:#}"),
                };
                let _ = self.send_text(chat_id, &text, None);
                true
            }
            "cdp" => {
                let text = match daemon::dispatch(Request::Cdp, &self.shared) {
                    Ok(v) if v["connected"].as_bool() == Some(true) => {
                        format!("Chrome CDP connected:\n`{}`", v["ws_url"].as_str().unwrap_or(""))
                    }
                    Ok(_) => "No signed-in Chrome CDP detected. Run `yohaku connect browser` or enable `chrome://inspect/#remote-debugging`.".into(),
                    Err(e) => format!("Error: {e:#}"),
                };
                let _ = self.send_text(chat_id, &text, None);
                true
            }
            _ => false,
        }
    }
}

pub fn run_forever(
    token: String,
    owner_id: Option<String>,
    state_dir: PathBuf,
    shared: Arc<Shared>,
) {
    let bot = match TelegramBot::new(token, owner_id, state_dir.clone(), shared) {
        Ok(b) => Arc::new(b),
        Err(err) => {
            eprintln!("Telegram init failed: {err:#}");
            return;
        }
    };
    eprintln!("Telegram bot polling active");

    let offset_file = state_dir.join("telegram-offset.txt");
    let mut offset: i64 = fs::read_to_string(&offset_file)
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0);

    // Serialize ordinary messages on one worker thread while letting /stop bypass immediately.
    let (tx, rx) = mpsc::channel::<Value>();
    let worker_bot = bot.clone();
    thread::spawn(move || {
        while let Ok(msg) = rx.recv() {
            worker_bot.handle_message(&msg);
        }
    });

    loop {
        match bot.tg_json(
            "getUpdates",
            &json!({"offset": offset, "timeout": 25, "allowed_updates": ["message"]}),
        ) {
            Ok(updates) => {
                for update in updates.as_array().into_iter().flatten() {
                    if let Some(uid) = update["update_id"].as_i64() {
                        offset = offset.max(uid + 1);
                        let _ = fs::write(&offset_file, format!("{offset}\n"));
                    }
                    if let Some(msg) = update.get("message").filter(|m| m.is_object()) {
                        if msg["text"].as_str().map(str::trim) == Some("/stop") {
                            let b = bot.clone();
                            let m = msg.clone();
                            thread::spawn(move || b.handle_message(&m));
                        } else {
                            let _ = tx.send(msg.clone());
                        }
                    }
                }
            }
            Err(err) => {
                eprintln!("Telegram polling error: {err:#}");
                thread::sleep(Duration::from_secs(3));
            }
        }
    }
}

struct Attachment {
    kind: &'static str,
    id: String,
    size: Option<u64>,
    filename: String,
    mime: String,
}

fn extract_attachment(msg: &Value) -> Option<Attachment> {
    let photo = msg["photo"].as_array().and_then(|a| a.last());
    let candidates: [(&'static str, Option<&Value>); 6] = [
        ("photo", photo),
        ("document", msg.get("document")),
        ("voice", msg.get("voice")),
        ("audio", msg.get("audio")),
        ("video", msg.get("video")),
        ("animation", msg.get("animation")),
    ];
    for (kind, item) in candidates {
        if let Some(obj) = item.filter(|v| v.is_object()) {
            if let Some(id) = obj["file_id"].as_str().filter(|s| !s.is_empty()) {
                return Some(Attachment {
                    kind,
                    id: id.to_owned(),
                    size: obj["file_size"].as_u64(),
                    filename: obj["file_name"].as_str().unwrap_or("").to_owned(),
                    mime: obj["mime_type"].as_str().unwrap_or("").to_owned(),
                });
            }
        }
    }
    None
}

pub fn build_user_prompt(msg: &Value, saved_path: Option<&str>) -> String {
    build_user_prompt_with_transcript(msg, saved_path, None)
}

pub fn build_user_prompt_with_transcript(
    msg: &Value,
    saved_path: Option<&str>,
    transcript: Option<&str>,
) -> String {
    let mut parts = Vec::new();
    let quote = msg["reply_to_message"]["text"]
        .as_str()
        .or_else(|| msg["reply_to_message"]["caption"].as_str())
        .map(str::trim)
        .unwrap_or("");
    if !quote.is_empty() {
        let end = floor_char_boundary(quote, 600);
        parts.push(format!("[Replying to: {}]", json!(&quote[..end])));
    }
    let text = msg["text"]
        .as_str()
        .or_else(|| msg["caption"].as_str())
        .map(str::trim)
        .unwrap_or("");
    if !text.is_empty() {
        parts.push(text.to_owned());
    }
    if let Some(t) = transcript.map(str::trim).filter(|s| !s.is_empty()) {
        parts.push(format!("[Voice transcript]: {t}"));
    }
    if let Some(path) = saved_path {
        parts.push(format!("[Incoming attachment saved at: {path}]"));
    }
    parts.join("\n\n")
}

fn transcribe_audio(bytes: &[u8], filename: &str) -> Option<String> {
    let api_key = std::env::var("OPENAI_API_KEY")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| {
            let is_openai = std::env::var("YOHAKU_MODEL_URL")
                .map(|u| u.contains("api.openai.com"))
                .unwrap_or(false)
                || std::env::var("YOHAKU_MODEL_PROTOCOL")
                    .map(|p| p == "openai_responses")
                    .unwrap_or(false);
            if is_openai {
                std::env::var("YOHAKU_MODEL_KEY")
                    .ok()
                    .filter(|v| !v.trim().is_empty())
            } else {
                None
            }
        });

    if let Some(key) = api_key {
        let client = Client::builder().timeout(Duration::from_secs(45)).build().ok()?;
        for model in ["gpt-4o-mini-transcribe", "whisper-1"] {
            let form = multipart::Form::new()
                .text("model", model)
                .part(
                    "file",
                    multipart::Part::bytes(bytes.to_vec()).file_name(filename.to_owned()),
                );
            let Ok(resp) = client
                .post("https://api.openai.com/v1/audio/transcriptions")
                .bearer_auth(&key)
                .multipart(form)
                .send()
            else {
                continue;
            };
            if !resp.status().is_success() {
                continue;
            }
            if let Ok(data) = resp.json::<Value>() {
                if let Some(t) = data["text"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    return Some(t.to_owned());
                }
            }
        }
    }
    None
}

pub fn send_proactive_text(api_base: &str, token: &str, chat_id: i64, text: &str) -> Result<()> {
    let http = Client::builder().timeout(Duration::from_secs(20)).build()?;
    let url = format!("{}/bot{token}/sendMessage", api_base.trim_end_matches('/'));
    let clean = text.replace('\0', "");
    let clean = clean.trim();
    if clean.is_empty() {
        return Ok(());
    }
    for chunk in split_chunks(clean, 3900) {
        let html_body = json!({
            "chat_id": chat_id,
            "text": markdown_to_telegram_html(&chunk),
            "parse_mode": "HTML",
            "link_preview_options": { "is_disabled": true },
        });
        let ok = http
            .post(&url)
            .json(&html_body)
            .send()
            .is_ok_and(|r| r.status().is_success());
        if !ok {
            let plain_body = json!({
                "chat_id": chat_id,
                "text": chunk,
                "link_preview_options": { "is_disabled": true },
            });
            let resp = http.post(&url).json(&plain_body).send()?;
            if !resp.status().is_success() {
                bail!("Telegram proactive sendMessage HTTP {}", resp.status());
            }
        }
    }
    Ok(())
}

pub fn deliver_proactive(
    api_base: &str,
    token: &str,
    chat_id: i64,
    reply: &str,
    files: &[String],
) -> Result<()> {
    if !reply.trim().is_empty() {
        send_proactive_text(api_base, token, chat_id, reply)?;
    }
    if files.is_empty() {
        return Ok(());
    }
    let http = Client::builder().timeout(Duration::from_secs(30)).build()?;
    for path in files {
        let bytes = fs::read(path)?;
        let name = clean_filename(path);
        let (method, field) = if is_photo(&name) {
            ("sendPhoto", "photo")
        } else if name.to_ascii_lowercase().ends_with(".mp4") {
            ("sendVideo", "video")
        } else {
            ("sendDocument", "document")
        };
        let url = format!("{}/bot{token}/{method}", api_base.trim_end_matches('/'));
        let form = multipart::Form::new()
            .text("chat_id", chat_id.to_string())
            .part(field, multipart::Part::bytes(bytes).file_name(name));
        let resp = http.post(url).multipart(form).send()?;
        if !resp.status().is_success() {
            bail!("Telegram proactive {method} HTTP {}", resp.status());
        }
    }
    Ok(())
}

fn image_data_url(bytes: &[u8], name: &str, mime: &str) -> Option<String> {
    let media = if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        "image/jpeg"
    } else if bytes.starts_with(&[0x89, 0x50, 0x4e, 0x47]) {
        "image/png"
    } else if mime.eq_ignore_ascii_case("image/webp") || name.to_ascii_lowercase().ends_with(".webp") {
        "image/webp"
    } else if mime.eq_ignore_ascii_case("image/gif") || name.to_ascii_lowercase().ends_with(".gif") {
        "image/gif"
    } else {
        return None;
    };
    let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
    Some(format!("data:{media};base64,{b64}"))
}

fn is_photo(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.ends_with(".jpg") || lower.ends_with(".jpeg") || lower.ends_with(".png") || lower.ends_with(".webp")
}

fn clean_filename(path: &str) -> String {
    let name = Path::new(path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("file");
    // Strip leading timestamp prefix added by drain_outbox (e.g. "1796629081976-name.png")
    if let Some((prefix, rest)) = name.split_once('-') {
        if prefix.len() >= 10 && prefix.chars().all(|c| c.is_ascii_digit()) && !rest.is_empty() {
            return rest.to_owned();
        }
    }
    name.to_owned()
}

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// Convert common Markdown into clean Telegram HTML (with plain-text fallback on send).
pub fn markdown_to_telegram_html(input: &str) -> String {
    let text = input.replace('\0', "").replace("\r\n", "\n");
    let mut out = String::with_capacity(text.len() + 32);
    let mut lines = text.lines().peekable();
    let mut in_code = false;
    let mut code_lang = String::new();
    let mut code_buf = String::new();
    let mut first_line = true;

    while let Some(line) = lines.next() {
        if let Some(rest) = line.trim_start().strip_prefix("```") {
            if !in_code {
                in_code = true;
                code_lang = rest.trim().to_owned();
                code_buf.clear();
            } else {
                if !first_line {
                    out.push('\n');
                }
                first_line = false;
                if code_lang.is_empty() {
                    out.push_str(&format!("<pre>{}</pre>", escape_html(code_buf.trim_end_matches('\n'))));
                } else {
                    out.push_str(&format!(
                        "<pre><code class=\"language-{}\">{}</code></pre>",
                        escape_html(&code_lang),
                        escape_html(code_buf.trim_end_matches('\n'))
                    ));
                }
                in_code = false;
            }
            continue;
        }
        if in_code {
            code_buf.push_str(line);
            code_buf.push('\n');
            continue;
        }
        if !first_line {
            out.push('\n');
        }
        first_line = false;

        let trimmed = line.trim_start();
        if let Some(heading) = strip_heading(trimmed) {
            out.push_str("<b>");
            out.push_str(&format_inline(heading));
            out.push_str("</b>");
        } else if let Some(rest) = trimmed.strip_prefix("- ").or_else(|| trimmed.strip_prefix("* ")) {
            let indent_len = line.len() - trimmed.len();
            out.push_str(&line[..indent_len]);
            out.push_str("• ");
            out.push_str(&format_inline(rest));
        } else {
            out.push_str(&format_inline(line));
        }
    }
    if in_code {
        if !first_line {
            out.push('\n');
        }
        out.push_str(&format!("<pre>{}</pre>", escape_html(code_buf.trim_end_matches('\n'))));
    }
    out
}

fn strip_heading(s: &str) -> Option<&str> {
    let hashes = s.bytes().take_while(|&b| b == b'#').count();
    if (1..=6).contains(&hashes) {
        s[hashes..].strip_prefix(' ')
    } else {
        None
    }
}

fn format_inline(line: &str) -> String {
    let mut out = String::with_capacity(line.len() + 16);
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        // Inline code: `...`
        if bytes[i] == b'`' {
            if let Some(end) = line[i + 1..].find('`') {
                out.push_str("<code>");
                out.push_str(&escape_html(&line[i + 1..i + 1 + end]));
                out.push_str("</code>");
                i += end + 2;
                continue;
            }
        }
        // Markdown link: [label](https://...)
        if bytes[i] == b'[' {
            if let Some(close_br) = line[i + 1..].find(']') {
                let after = i + 1 + close_br + 1;
                if line[after..].starts_with('(') {
                    if let Some(close_par) = line[after + 1..].find(')') {
                        let url = &line[after + 1..after + 1 + close_par];
                        if url.starts_with("http://") || url.starts_with("https://") {
                            let label = &line[i + 1..i + 1 + close_br];
                            out.push_str(&format!(
                                "<a href=\"{}\">{}</a>",
                                escape_html(url),
                                escape_html(label)
                            ));
                            i = after + 1 + close_par + 1;
                            continue;
                        }
                    }
                }
            }
        }
        // Bold: **...**
        if line[i..].starts_with("**") {
            if let Some(end) = line[i + 2..].find("**") {
                if end > 0 {
                    out.push_str("<b>");
                    out.push_str(&escape_html(&line[i + 2..i + 2 + end]));
                    out.push_str("</b>");
                    i += end + 4;
                    continue;
                }
            }
        }
        // Italic: *...*
        if bytes[i] == b'*' && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric()) {
            if let Some(end) = line[i + 1..].find('*') {
                if end > 0 && !line[i + 1..].starts_with(' ') {
                    out.push_str("<i>");
                    out.push_str(&escape_html(&line[i + 1..i + 1 + end]));
                    out.push_str("</i>");
                    i += end + 2;
                    continue;
                }
            }
        }
        let ch = line[i..].chars().next().unwrap();
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
        i += ch.len_utf8();
    }
    out
}

fn split_chunks(text: &str, limit: usize) -> Vec<String> {
    if text.len() <= limit {
        return vec![text.to_owned()];
    }
    let mut chunks = Vec::new();
    let mut rest = text;
    while rest.len() > limit {
        let bound = floor_char_boundary(rest, limit);
        let cut = rest[..bound]
            .rfind("\n\n")
            .filter(|&p| p >= bound / 2)
            .or_else(|| rest[..bound].rfind('\n').filter(|&p| p >= bound / 2))
            .unwrap_or(bound);
        chunks.push(rest[..cut].trim_end().to_owned());
        rest = rest[cut..].trim_start();
    }
    if !rest.is_empty() {
        chunks.push(rest.to_owned());
    }
    chunks
}

fn floor_char_boundary(s: &str, mut index: usize) -> usize {
    index = index.min(s.len());
    while index > 0 && !s.is_char_boundary(index) {
        index -= 1;
    }
    index
}

const ALLOWED_REACTIONS: &[&str] = &[
    "👍", "👎", "❤", "🔥", "🥰", "👏", "😁", "🤔", "🤯", "😱", "🎉", "🤩",
    "🙏", "👌", "🕊", "😍", "💯", "🤣", "⚡", "🏆", "🤨", "😐", "😇", "🤝",
    "✍", "🤗", "🫡", "😎", "👾", "👨‍💻", "👀", "🙈", "🤓",
];

pub fn normalize_reaction_emoji(raw: &str) -> &'static str {
    let trimmed = raw.trim();
    // Handle common variation-selector forms (Telegram requires ❤ and ✍ without U+FE0F).
    let stripped = trimmed.trim_end_matches('\u{fe0f}');
    for &allowed in ALLOWED_REACTIONS {
        if trimmed == allowed || stripped == allowed {
            return allowed;
        }
    }
    if trimmed.starts_with("👍") {
        return "👍";
    }
    if trimmed.starts_with("🙏") {
        return "🙏";
    }
    if trimmed.starts_with("👏") {
        return "👏";
    }
    if trimmed.starts_with("👌") {
        return "👌";
    }
    if trimmed.starts_with("✍") {
        return "✍";
    }
    "👍"
}

pub fn pick_arrival_reaction(text: &str, has_attachment: bool, msg_id: i64) -> &'static str {
    let lower = text.trim().to_ascii_lowercase();
    let idx = (msg_id.unsigned_abs() as usize) % 2;
    if has_attachment {
        return if idx == 0 { "👀" } else { "👌" };
    }
    if lower.contains("thank") || lower.contains("awesome") || lower.contains("love it") {
        return if idx == 0 { "🙏" } else { "🔥" };
    }
    if lower.contains("http://")
        || lower.contains("https://")
        || lower.contains("linkedin")
        || lower.contains("apply")
        || lower.contains("screenshot")
        || lower.contains("check")
    {
        return if idx == 0 { "👀" } else { "🫡" };
    }
    if lower.contains("fix")
        || lower.contains("bug")
        || lower.contains("error")
        || lower.contains("build")
        || lower.contains("code")
        || lower.contains("git")
    {
        return if idx == 0 { "👨‍💻" } else { "⚡" };
    }
    if lower.contains("write") || lower.contains("draft") || lower.contains("email") {
        return "✍";
    }
    if lower.ends_with('?') || lower.starts_with("how ") || lower.starts_with("why ") || lower.starts_with("what ") {
        return if idx == 0 { "🤔" } else { "👀" };
    }
    if lower.len() <= 20
        && (lower.chars().all(|c| c.is_ascii_digit() || c.is_whitespace())
            || matches!(lower.as_str(), "yes" | "ok" | "okay" | "sure" | "go ahead" | "do it" | "yep"))
    {
        return if idx == 0 { "👍" } else { "⚡" };
    }
    const GENERAL: &[&str] = &["👀", "👍", "👌", "⚡"];
    GENERAL[(msg_id.unsigned_abs() as usize) % GENERAL.len()]
}

pub fn send_reaction(
    api_base: &str,
    token: &str,
    chat_id: i64,
    message_id: i64,
    emoji: &str,
) -> Result<String> {
    let normalized = normalize_reaction_emoji(emoji);
    let client = Client::builder().timeout(Duration::from_secs(6)).build()?;
    let url = format!("{}/bot{token}/setMessageReaction", api_base.trim_end_matches('/'));
    let resp = client
        .post(url)
        .json(&json!({
            "chat_id": chat_id,
            "message_id": message_id,
            "reaction": [{"type": "emoji", "emoji": normalized}],
        }))
        .send()
        .context("Telegram setMessageReaction request failed")?;
    let status = resp.status();
    let data: Value = resp.json().unwrap_or(Value::Null);
    if !status.is_success() || data["ok"].as_bool() != Some(true) {
        bail!(
            "Telegram setMessageReaction HTTP {status}: {}",
            data["description"].as_str().unwrap_or("failed")
        );
    }
    Ok(normalized.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markdown_to_html_formats_and_escapes() {
        let html = markdown_to_telegram_html(
            "Role: **Senior Engineer** at *Acme Corp* (<script>).\nSee [careers](https://example.com) and `yohaku cdp`.\n```bash\necho 1 < 2\n```",
        );
        assert!(html.contains("<b>Senior Engineer</b>"));
        assert!(html.contains("<i>Acme Corp</i>"));
        assert!(html.contains("&lt;script&gt;"));
        assert!(html.contains("<a href=\"https://example.com\">careers</a>"));
        assert!(html.contains("<code>yohaku cdp</code>"));
        assert!(html.contains("<pre><code class=\"language-bash\">echo 1 &lt; 2</code></pre>"));
    }

    #[test]
    fn build_user_prompt_includes_quote_and_attachment() {
        let msg = json!({
            "text": "12345678",
            "reply_to_message": {"text": "Enter the 8-digit code"}
        });
        let p = build_user_prompt(&msg, Some("/tmp/inbox/resume.pdf"));
        assert!(p.contains("[Replying to: \"Enter the 8-digit code\"]"));
        assert!(p.contains("12345678"));
        assert!(p.contains("[Incoming attachment saved at: /tmp/inbox/resume.pdf]"));

        let vp = build_user_prompt_with_transcript(&json!({}), Some("/tmp/voice.ogg"), Some("check my inbox"));
        assert!(vp.contains("[Voice transcript]: check my inbox"));
        assert!(vp.contains("[Incoming attachment saved at: /tmp/voice.ogg]"));
    }

    #[test]
    fn normalizes_and_validates_reaction_emojis() {
        assert_eq!(normalize_reaction_emoji("❤️"), "❤");
        assert_eq!(normalize_reaction_emoji("✍️"), "✍");
        assert_eq!(normalize_reaction_emoji("👨‍💻"), "👨‍💻");
        assert_eq!(normalize_reaction_emoji("👀"), "👀");
        assert_eq!(normalize_reaction_emoji("not-an-emoji"), "👍");
        assert_eq!(pick_arrival_reaction("thanks!", false, 2), "🙏");
        assert_eq!(pick_arrival_reaction("Please apply https://example.com/job", false, 2), "👀");
        assert_eq!(pick_arrival_reaction("12345678", false, 2), "👍");
    }
}
