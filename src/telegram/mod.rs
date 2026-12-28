mod api;
#[cfg(test)]
mod tests;

pub use api::{answer_callback_query, deliver_proactive, edit_message_text, markdown_to_telegram_html, png_has_transparency, send_inline_keyboard, send_proactive_text, send_reaction, start_typing};

use crate::{chrome_cdp, daemon::{self, Request, Shared}, events::{Event, Origin}, handoff, memory, model, schedule, secrets, session::{self, env_str, floor_char_boundary, http_client, now_ms, sanitize_session_id, str_array, write_atomic, write_json, SessionPaths}};
use anyhow::{bail, Context, Result};
use api::{send_files_api, send_text_api, tg_json_api};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::{HashMap, HashSet}, fs, path::PathBuf, sync::{atomic::Ordering, mpsc, Arc, Mutex}, thread, time::Duration};

const MAX_FILE_BYTES: usize = 20 * 1024 * 1024;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PersistedTelegram { #[serde(default)] owner_id: Option<String>, #[serde(default)] active_session: Option<String>, #[serde(default)] model_override: Option<String>, #[serde(default)] model_profile: Option<String> }

pub struct TelegramBot {
    token: String, api_base: String, state_dir: PathBuf, providers_dir: PathBuf, shared: Arc<Shared>,
    owner_id: Mutex<Option<String>>, active_session: Mutex<String>,
    model_override: Mutex<Option<String>>, model_profile: Mutex<Option<String>>,
    session_queues: Mutex<HashMap<String, mpsc::Sender<Value>>>,
}

impl TelegramBot {
    pub fn new(token: String, owner_id: Option<String>, state_dir: PathBuf, shared: Arc<Shared>) -> Result<Self> {
        let api_base = env_str("TELEGRAM_API_BASE").unwrap_or_else(|| "https://api.telegram.org".into()).trim_end_matches('/').to_owned();
        let state_path = state_dir.join("telegram.json");
        let saved: PersistedTelegram = if state_path.exists() {
            serde_json::from_str(&fs::read_to_string(&state_path).with_context(|| format!("read {} (refusing to start unpaired)", state_path.display()))?)
                .with_context(|| format!("parse {} (refusing to start unpaired; repair or remove corrupt file)", state_path.display()))?
        } else { PersistedTelegram::default() };
        shared.set_telegram_auth(api_base.clone(), token.clone());
        let providers_dir = shared.providers_dir.clone();
        let model_profile = saved.model_profile.or_else(|| model::active_profile_in(&providers_dir, saved.model_override.as_deref()));
        shared.set_telegram_model_state(saved.model_override.clone(), model_profile.clone());
        Ok(Self {
            token, api_base, state_dir, providers_dir, shared, owner_id: Mutex::new(owner_id.or(saved.owner_id)),
            active_session: Mutex::new(env_str("YOHAKU_TELEGRAM_SESSION").or(saved.active_session).unwrap_or_else(|| "telegram".into())),
            model_override: Mutex::new(saved.model_override), model_profile: Mutex::new(model_profile), session_queues: Mutex::new(HashMap::new()),
        })
    }

    fn persist_state(&self) -> Result<()> {
        let data = PersistedTelegram { owner_id: self.owner_id.lock().unwrap().clone(), active_session: Some(self.active_session.lock().unwrap().clone()), model_override: self.model_override.lock().unwrap().clone(), model_profile: self.model_profile.lock().unwrap().clone() };
        fs::create_dir_all(&self.state_dir)?;
        write_json(&self.state_dir.join("telegram.json"), &data, true)
    }

    fn send_text(&self, chat_id: i64, text: &str, reply_to: Option<i64>) -> Result<()> { send_text_api(&self.api_base, &self.token, chat_id, text, reply_to) }

    fn authorize(&self, msg: &Value) -> Option<i64> {
        if msg["chat"]["type"].as_str() != Some("private") || msg["from"]["is_bot"].as_bool() == Some(true) { return None; }
        let (from_id, chat_id) = (msg["from"]["id"].as_i64()?.to_string(), msg["chat"]["id"].as_i64()?);
        let paired_now = {
            let mut owner = self.owner_id.lock().unwrap();
            match owner.as_deref() { None => { *owner = Some(from_id.clone()); true } Some(expected) if expected != from_id => return None, _ => false }
        };
        if paired_now {
            if let Err(err) = self.persist_state() { eprintln!("Refusing Telegram pairing (failed to persist telegram.json): {err:#}"); *self.owner_id.lock().unwrap() = None; return None; }
            eprintln!("Paired with Telegram owner {from_id}");
        }
        Some(chat_id)
    }

    pub fn dispatch_callback(self: &Arc<Self>, cb: Value) {
        let Some(from_id) = cb["from"]["id"].as_i64().map(|n| n.to_string()) else { return };
        if self.owner_id.lock().unwrap().as_deref() != Some(from_id.as_str()) { return; }
        let (cb_id, cb_chat, cb_msg) = (cb["id"].as_str().unwrap_or("").to_owned(), cb["message"]["chat"]["id"].as_i64(), cb["message"]["message_id"].as_i64());
        let Some((ask_id, idx)) = cb["data"].as_str().and_then(|d| d.strip_prefix("ask:")).and_then(|r| r.rsplit_once(':')).and_then(|(a, i)| Some((a.to_owned(), i.parse::<usize>().ok()?))) else { return };
        let bot = self.clone();
        thread::spawn(move || match bot.shared.resolve_pending_ask(&ask_id, idx, cb_chat, cb_msg) {
            Ok((session, question, choice, chat_id, msg_id)) => {
                let _ = answer_callback_query(&bot.api_base, &bot.token, &cb_id, &format!("Selected: {choice}"));
                let _ = edit_message_text(&bot.api_base, &bot.token, chat_id, msg_id, &format!("{question}\n\n✓ {choice}"));
                bot.shared.wake_session(&session, Event::new(Origin::Internal, format!("handoff-ask:{ask_id}"), format!("[Decision answered (id={ask_id})] Question: {question}\nChoice: {choice}"), Vec::new()), format!("Decision ({ask_id})"));
            }
            Err(reason) => { let _ = answer_callback_query(&bot.api_base, &bot.token, &cb_id, &reason); }
        });
    }

    pub fn dispatch_incoming(self: &Arc<Self>, msg: Value) {
        let Some(chat_id) = self.authorize(&msg) else { return };
        let raw = msg["text"].as_str().unwrap_or("").trim();
        if extract_attachment(&msg).is_none() && raw.starts_with('/') {
            let (cmd, arg) = parse_slash(raw);
            if matches!(cmd, "new" | "use") && (cmd == "new" || !arg.is_empty()) {
                let name = if arg.is_empty() { format!("tg-{}", now_ms()) } else { arg.to_owned() };
                *self.active_session.lock().unwrap() = name.clone();
                let _ = self.persist_state();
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
            Ok((p, imgs)) if !p.is_empty() => if self.shared.try_steer_with_ack(session, p, imgs).is_none_or(|rx| rx.recv().is_err()) { self.enqueue_session_msg(session, chat_id, msg); },
            Ok(_) => {}
            Err(_) => self.enqueue_session_msg(session, chat_id, msg),
        }
    }

    fn prepare_prompt(&self, session: &str, msg_id: Option<i64>, msg: &Value, attachment: Option<Attachment>) -> Result<(String, Vec<String>)> {
        let (mut saved, mut images) = (None, Vec::new());
        if let Some(att) = attachment.filter(|a| a.size.is_none_or(|s| s as usize <= MAX_FILE_BYTES)) {
            if let Some(file_path) = tg_json_api(&self.api_base, &self.token, "getFile", &json!({"file_id": att.id}))?["file_path"].as_str() {
                let resp = http_client().get(format!("{}/file/bot{}/{file_path}", self.api_base, self.token)).send()
                    .map_err(|e| anyhow::anyhow!("Telegram file download failed: {}", e.without_url()))?;
                if !resp.status().is_success() { bail!("Telegram file download HTTP {}", resp.status()); }
                let bytes = resp.bytes().map_err(|e| anyhow::anyhow!("Telegram file read failed: {}", e.without_url()))?;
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
        let _ = write_atomic(&self.state_dir.join("telegram-chat.txt"), format!("{chat_id}\n").as_bytes(), true);
        if let Some(mid) = msg_id { self.shared.set_telegram_target(session, chat_id, mid); }

        let stop_typing = start_typing(&self.api_base, &self.token, chat_id);

        let result = (|| -> Result<()> {
            let (prompt, images) = self.prepare_prompt(session, msg_id, msg, attachment)?;
            if prompt.is_empty() { return Ok(()); }
            let (model, prof) = (self.model_override.lock().unwrap().clone(), self.model_profile.lock().unwrap().clone());
            if let Some(p) = prof.as_deref().filter(|p| !model::has_saved_profile(&self.providers_dir, p)) {
                let _ = self.send_text(chat_id, &format!("Profile '{p}' was removed. Use /model default or /model <profile> to switch."), msg_id);
                return Ok(());
            }
            let res = daemon::dispatch(Request::Say { session: session.to_owned(), text: prompt, images, parent_session: None, model, max_rounds: None, fresh: false, workspace: None, detach: false, control: None, route: None, route_mode: None }, &self.shared)?;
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
            "start" | "help" => format!("Connected to Yohaku (session: `{active}`).\n\nCommands:\n- /model [profile|model [effort]|@effort|default] · /new [name] · /use <name> · /sessions\n- /memory · /consolidate · /skills\n- /schedules · /secrets · /handoff <secret NAME | browser>\n- /reset · /stop [session|all] · /meter · /cdp"),
            "model" => {
                let fmt_cfg = |c: &model::ProviderConfig| format!("`{}` (`{:?}`, effort: `{}`)", c.model, c.protocol, c.effort.as_deref().unwrap_or("default"));
                if arg.is_empty() || arg.eq_ignore_ascii_case("list") || arg.eq_ignore_ascii_case("ls") {
                    let (cur_ov, cur_prof) = (self.model_override.lock().unwrap().clone(), self.model_profile.lock().unwrap().clone());
                    let profiles = model::summarize_provider_profiles(&self.providers_dir);
                    let list = if profiles.is_empty() { String::new() } else { format!("\nProviders:\n{}", profiles.iter().map(|(n, d)| format!("- `{n}` ({d})")).collect::<Vec<_>>().join("\n")) };
                    if let Some(p) = cur_prof.as_deref().filter(|p| !model::has_saved_profile(&self.providers_dir, p)) {
                        format!("Model: profile `{p}` was removed.{list}\nUse `/model default` or `/model <profile>` to switch.")
                    } else {
                        let resolved = cur_ov.as_deref().and_then(|s| self.shared.provider.resolve_override_in(s, &self.providers_dir, env_str).ok());
                        format!("Model: {}{list}\nUse `/model <profile|model> [effort]`, `/model @<effort>`, or `/model default`.", fmt_cfg(resolved.as_ref().unwrap_or(&self.shared.provider)))
                    }
                } else {
                    let (changed, reply) = {
                        let (mut ov, mut prof) = (self.model_override.lock().unwrap(), self.model_profile.lock().unwrap());
                        if arg.trim().starts_with('@') && prof.as_deref().is_some_and(|p| !model::has_saved_profile(&self.providers_dir, p)) {
                            (None, format!("Profile '{}' was removed. Use /model default or /model <profile> to switch.", prof.as_deref().unwrap_or("")))
                        } else {
                            match model::switch_model_override(&self.shared.provider, &mut ov, arg, &self.providers_dir, env_str) {
                                Ok(None) => { *prof = None; (Some((None, None)), format!("Reset model to `{}`.", self.shared.provider.model)) }
                                Ok(Some(c)) => { *prof = model::active_profile_in(&self.providers_dir, ov.as_deref()); (Some((ov.clone(), prof.clone())), format!("Switched to {}.", fmt_cfg(&c))) }
                                Err(e) => (None, format!("Model error: {e:#}")),
                            }
                        }
                    };
                    if let Some((new_ov, new_prof)) = changed { self.shared.set_telegram_model_state(new_ov, new_prof); let _ = self.persist_state(); }
                    reply
                }
            }
            "sessions" => session::list_sessions(&self.shared.state_dir).map_or_else(|e| format!("Error: {e:#}"), |sessions| {
                let (cur, running) = (sanitize_session_id(&active), self.shared.active_sessions().into_iter().collect::<HashSet<_>>());
                let list: Vec<String> = sessions.into_iter().map(|s| {
                    let tags: Vec<&str> = [(s == cur, "active"), (running.contains(&s), "running")].into_iter().filter(|(b, _)| *b).map(|(_, l)| l).collect();
                    if tags.is_empty() { format!("- `{s}`") } else { format!("- `{s}` ({})", tags.join(", ")) }
                }).collect();
                if list.is_empty() { "No sessions yet.".into() } else { list.join("\n") }
            }),
            "skills" => {
                let l = session::list_skills(&self.shared.state_dir);
                if l.is_empty() { "No skills learned yet.".into() } else { format!("**Learned skills**\n{}", bullet(l)) }
            }
            "memory" => memory::format_memory_overview(&self.shared.state_dir, &active),
            "consolidate" => {
                let target = if arg.eq_ignore_ascii_case("all") { None } else if !arg.is_empty() { Some(arg.to_owned()) } else { Some(active) };
                daemon::dispatch(Request::Consolidate { session: target }, &self.shared).map_or_else(|e| format!("Consolidate error: {e:#}"), |v| v["summary"].as_str().unwrap_or("Done.").to_owned())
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

pub fn run_forever(token: String, owner_id: Option<String>, state_dir: &std::path::Path, shared: Arc<Shared>) {
    let bot = match TelegramBot::new(token, owner_id, state_dir.to_path_buf(), shared).map(Arc::new) {
        Ok(b) => b,
        Err(err) => { eprintln!("Telegram disabled: {err:#}"); return; }
    };
    eprintln!("Telegram bot polling active");
    let offset_file = state_dir.join("telegram-offset.txt");
    let mut offset: i64 = fs::read_to_string(&offset_file).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0);
    loop {
        match tg_json_api(&bot.api_base, &bot.token, "getUpdates", &json!({"offset": offset, "timeout": 25, "allowed_updates": ["message", "callback_query"]})) {
            Ok(updates) => for u in updates.as_array().into_iter().flatten() {
                if let Some(uid) = u["update_id"].as_i64() { offset = offset.max(uid + 1); let _ = fs::write(&offset_file, format!("{offset}\n")); }
                if let Some(msg) = u.get("message").filter(|m| m.is_object()) { bot.dispatch_incoming(msg.clone()); }
                else if let Some(cb) = u.get("callback_query").filter(|c| c.is_object()) { bot.dispatch_callback(cb.clone()); }
            },
            Err(err) => { eprintln!("Telegram polling error: {err:#}"); thread::sleep(Duration::from_secs(3)); }
        }
    }
}

fn parse_slash(raw: &str) -> (&str, &str) {
    let mut p = raw.splitn(2, char::is_whitespace);
    let cmd = p.next().unwrap_or("").trim_start_matches('/');
    (cmd.split('@').next().unwrap_or(cmd), p.next().unwrap_or("").trim())
}

struct Attachment { kind: &'static str, id: String, size: Option<u64>, filename: String, mime: String }

fn extract_attachment(msg: &Value) -> Option<Attachment> {
    for (kind, item) in [("photo", msg["photo"].as_array().and_then(|a| a.last())), ("document", msg.get("document")), ("voice", msg.get("voice")), ("audio", msg.get("audio")), ("video", msg.get("video")), ("animation", msg.get("animation"))] {
        if let Some(obj) = item {
            if let Some(id) = obj["file_id"].as_str().filter(|s| !s.is_empty()) {
                return Some(Attachment { kind, id: id.into(), size: obj["file_size"].as_u64(), filename: obj["file_name"].as_str().unwrap_or("").into(), mime: obj["mime_type"].as_str().unwrap_or("").into() });
            }
        }
    }
    None
}

pub fn build_user_prompt(msg: &Value, saved_path: Option<&str>) -> String {
    let mut parts = Vec::new();
    let quote = msg["reply_to_message"]["text"].as_str().or_else(|| msg["reply_to_message"]["caption"].as_str()).map_or("", str::trim);
    if !quote.is_empty() { parts.push(format!("[Replying to: {}]", json!(&quote[..floor_char_boundary(quote, 600)]))); }
    let text = msg["text"].as_str().or_else(|| msg["caption"].as_str()).map_or("", str::trim);
    if !text.is_empty() { parts.push(text.to_owned()); }
    if let Some(p) = saved_path { parts.push(format!("[Incoming attachment saved at: {p}]")); }
    parts.join("\n\n")
}
