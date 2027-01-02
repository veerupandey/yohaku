mod api;
pub mod pairing;
#[cfg(test)]
mod tests;

pub use api::{
    answer_callback_query, deliver_proactive, edit_message_text, get_webhook_info, is_silent_reply,
    markdown_to_telegram_html, png_has_transparency, send_inline_keyboard, send_reaction,
    set_my_commands, start_typing, telegram_api_base, verify_telegram_token_at, BotIdentity,
    VerifyError,
};
pub use pairing::{
    PairTicket, TelegramOwner, TelegramPhase, TelegramRuntime, TelegramSendCtx, TelegramState,
    TelegramStatusView,
};

use crate::{
    chrome_cdp, commands::{self, Cmd, ParsedInput, Surface}, config, control::acquire_flock,
    daemon::{self, Request, SayRequest, Shared}, handoff, memory, model, schedule, secrets,
    session::{self, env_str, floor_char_boundary, http_client, now_ms, sanitize_session_id, str_array, SessionPaths},
    setup,
};
use anyhow::{bail, Result};
use api::{send_files_api, send_text_api, tg_json_api, tg_json_api_raw};
use pairing::{bot_id_from_token, bot_poll_lock_path, load_and_reconcile, save_state, RedeemOutcome};
use serde_json::{json, Value};
use std::{collections::{HashMap, HashSet}, fs, io::Read, path::PathBuf, sync::{mpsc, Arc, Mutex}, thread, time::{Duration, Instant}};

const MAX_FILE_BYTES: usize = 20 * 1024 * 1024;

enum QueuedTurn { Raw(Value), Prepared { msg: Value, prompt: String, images: Vec<String> } }

pub struct TelegramBot {
    token: String, api_base: String, bot_username: Option<String>, gen: u64,
    shared: Arc<Shared>, session_queues: Mutex<HashMap<String, mpsc::Sender<QueuedTurn>>>,
}

fn extract_private_sender(msg: &Value) -> Option<(bool, bool, i64, i64)> {
    Some((msg["chat"]["type"].as_str() == Some("private"), msg["from"]["is_bot"].as_bool() == Some(true), msg["from"]["id"].as_i64()?, msg["chat"]["id"].as_i64()?))
}

impl TelegramBot {
    #[cfg(test)]
    pub fn new(token: String, owner_id: Option<String>, shared: Arc<Shared>) -> Result<Self> {
        Self::new_with_identity(token.clone(), "http://127.0.0.1:1".into(), bot_id_from_token(&token), None, owner_id, shared)
    }

    pub fn new_with_identity(token: String, api_base: String, bot_id: Option<i64>, bot_username: Option<String>, owner_id: Option<String>, shared: Arc<Shared>) -> Result<Self> {
        let (gen, uname) = {
            let mut tg = shared.tg.lock().unwrap();
            let (mut st, dirty) = load_and_reconcile(&shared.state_dir, bot_id, bot_username.as_deref(), owner_id.as_deref(), env_str("YOHAKU_TELEGRAM_SESSION").as_deref())?;
            st.model_profile = st.model_profile.or_else(|| model::active_profile_in(&shared.providers_dir, st.model_override.as_deref()));
            let same_bot = tg.state.bot_id == st.bot_id && tg.state.bot_id.is_some();
            if !same_bot { tg.pending = None; tg.targets.clear(); tg.gen = tg.gen.wrapping_add(1); }
            if same_bot && tg.state.epoch > st.epoch { st.epoch = tg.state.epoch; }
            if dirty && (st.owner.is_some() || pairing::state_path(&shared.state_dir).exists()) { save_state(&shared.state_dir, &st)?; }
            let uname = st.bot_username.clone().or(bot_username);
            tg.state = st;
            tg.loaded = true;
            tg.auth = Some((api_base.clone(), token.clone()));
            tg.conflict = None;
            (tg.gen, uname)
        };
        Ok(Self { token, api_base, bot_username: uname, gen, shared, session_queues: Mutex::new(HashMap::new()) })
    }

    fn is_stale(&self) -> bool { self.shared.tg.lock().unwrap().gen != self.gen }
    fn is_live_epoch(&self, epoch: u64) -> bool { let tg = self.shared.tg.lock().unwrap(); tg.gen == self.gen && tg.state.owner.is_some() && tg.state.epoch == epoch }
    fn active_session(&self) -> String { self.shared.tg.lock().unwrap().state.active_session.clone() }
    fn set_active_session(&self, name: String) -> Result<()> {
        self.shared.tg_mutate(|_, next| { next.active_session = name; Ok((true, ())) })
    }
    fn shutdown_workers(&self) { self.session_queues.lock().unwrap().clear(); }
    fn send_ctx(&self, chat_id: i64, epoch: u64) -> TelegramSendCtx {
        TelegramSendCtx { api_base: self.api_base.clone(), token: self.token.clone(), chat_id, gen: self.gen, epoch }
    }
    fn send_text(&self, chat_id: i64, text: &str, reply_to: Option<i64>) -> Result<()> { send_text_api(&self.api_base, &self.token, chat_id, text, reply_to, &mut |_| {}) }
    fn send_text_tracked(&self, chat_id: i64, epoch: u64, session: &str, text: &str, reply_to: Option<i64>) -> Result<()> {
        let ctx = self.send_ctx(chat_id, epoch);
        send_text_api(&self.api_base, &self.token, chat_id, text, reply_to, &mut |ids| self.shared.record_telegram_messages(&ctx, session, ids))
    }
    fn send_files_tracked(&self, chat_id: i64, epoch: u64, session: &str, files: &[String], reply_to: Option<i64>) -> Result<()> {
        let ctx = self.send_ctx(chat_id, epoch);
        send_files_api(&self.api_base, &self.token, chat_id, files, reply_to, &mut |ids| self.shared.record_telegram_messages(&ctx, session, ids))
    }

    fn session_exists(&self, sid: &str) -> bool { self.shared.state_dir.join("sessions").join(sanitize_session_id(sid)).is_dir() }

    fn mapped_reply_session(&self, msg: &Value, chat_id: i64, epoch: u64) -> Option<String> {
        let reply_mid = msg["reply_to_message"]["message_id"].as_i64().filter(|&id| id > 0)?;
        let tg = self.shared.tg.lock().unwrap();
        if tg.gen != self.gen || tg.state.epoch != epoch || tg.state.owner.is_none_or(|o| o.chat_id != chat_id) { return None; }
        tg.state.session_for_message(reply_mid).map(str::to_owned)
    }

    #[cfg(test)]
    fn authorize(&self, msg: &Value) -> Option<i64> { self.authorize_with_epoch(msg).map(|(c, _)| c) }
    fn authorize_with_epoch(&self, msg: &Value) -> Option<(i64, u64)> {
        let (priv_chat, is_bot, uid, cid) = extract_private_sender(msg)?;
        let tg = self.shared.tg.lock().unwrap();
        tg.authorize_owner(priv_chat, is_bot, uid, cid).map(|c| (c, tg.state.epoch))
    }

    #[cfg(test)]
    fn try_handle_pairing(&self, msg: &Value) -> bool {
        let raw = msg["text"].as_str().unwrap_or("").trim();
        match commands::classify(raw, Surface::Telegram { bot_username: self.bot_username.as_deref() }) {
            ParsedInput::Command { id: Cmd::Start, args } if !args.is_empty() => self.try_handle_pairing_payload(msg, args),
            _ => false,
        }
    }

    fn try_handle_pairing_payload(&self, msg: &Value, payload: &str) -> bool {
        let Some((priv_chat, is_bot, from_id, chat_id)) = extract_private_sender(msg) else { return false; };
        // Transactional redemption under the single `shared.tg` mutex: save to disk BEFORE committing live runtime state!
        let outcome: Result<Option<std::result::Result<u64, bool>>> = (|| {
            let mut tg = self.shared.tg.lock().unwrap();
            if tg.pending.is_none() || tg.gen != self.gen { return Ok(None); }
            match tg.try_redeem(priv_chat, is_bot, from_id, chat_id, payload, Instant::now()) {
                RedeemOutcome::Matched { next_state } => {
                    let next_state = *next_state;
                    let ep = next_state.epoch;
                    save_state(&self.shared.state_dir, &next_state)?;
                    tg.state = next_state;
                    tg.loaded = true;
                    tg.pending = None;
                    tg.targets.clear();
                    Ok(Some(Ok(ep)))
                }
                RedeemOutcome::Ignored | RedeemOutcome::Expired => Ok(Some(Err(tg.authorize_owner(priv_chat, is_bot, from_id, chat_id).is_none()))),
            }
        })();
        match outcome {
            Ok(Some(Ok(ep))) => {
                self.shared.clear_pending_asks();
                if let Some(ref cfg) = self.shared.config_path { if cfg.is_file() { let _ = config::config_set(cfg, "TELEGRAM_OWNER_ID", None); } }
                eprintln!("Paired with Telegram owner {from_id} (epoch {ep})");
                let _ = self.send_text(chat_id, "Connected to Yohaku! You are paired as the sole owner.\nType /help for commands or send any message to start.", None);
                true
            }
            Ok(Some(Err(consumed))) => consumed,
            Ok(None) => false,
            Err(e) => { eprintln!("Refusing Telegram pairing (persist failed): {e:#}"); true }
        }
    }

    pub fn dispatch_callback(self: &Arc<Self>, cb: Value) {
        let Some(from_id) = cb["from"]["id"].as_i64() else { return };
        let epoch = {
            let tg = self.shared.tg.lock().unwrap();
            if tg.gen != self.gen || tg.state.owner.is_none_or(|o| o.user_id != from_id) { return; }
            tg.state.epoch
        };
        let (cb_id, cb_chat, cb_msg) = (cb["id"].as_str().unwrap_or("").to_owned(), cb["message"]["chat"]["id"].as_i64(), cb["message"]["message_id"].as_i64());
        let Some((ask_id, idx)) = cb["data"].as_str().and_then(|d| d.strip_prefix("ask:")).and_then(|r| r.rsplit_once(':')).and_then(|(a, i)| Some((a.to_owned(), i.parse::<usize>().ok()?))) else { return };
        let bot = self.clone();
        thread::spawn(move || {
            if !bot.is_live_epoch(epoch) { return; }
            match bot.shared.resolve_pending_ask(&ask_id, idx, cb_chat, cb_msg) {
                Ok((sess, q, choice, cid, mid)) => {
                    let _ = answer_callback_query(&bot.api_base, &bot.token, &cb_id, &format!("Selected: {choice}"));
                    let _ = edit_message_text(&bot.api_base, &bot.token, cid, mid, &format!("{q}\n\n✓ {choice}"));
                    bot.shared.wake_ask_answer(&sess, &ask_id, &q, &choice);
                }
                Err(reason) => { let _ = answer_callback_query(&bot.api_base, &bot.token, &cb_id, &reason); }
            }
        });
    }

    fn switch_session_async(self: &Arc<Self>, chat_id: i64, epoch: u64, name: String, verb: &'static str, create_dirs: bool) {
        let res = self.set_active_session(name.clone());
        let bot = self.clone();
        thread::spawn(move || match res {
            Ok(()) => {
                if create_dirs { let _ = SessionPaths::from_root(&bot.shared.state_dir, &name).ensure_dirs(); }
                let _ = bot.send_text_tracked(chat_id, epoch, &name, &format!("{verb} session: `{name}`"), None);
            }
            Err(e) => { let _ = bot.send_text(chat_id, &format!("Session error: {e:#}"), None); }
        });
    }

    pub fn dispatch_incoming(self: &Arc<Self>, msg: Value) {
        if self.is_stale() { return; }
        let raw = msg["text"].as_str().unwrap_or("").trim();
        let has_att = extract_attachment(&msg).is_some();
        let parsed = (!has_att && raw.starts_with('/')).then(|| commands::classify(raw, Surface::Telegram { bot_username: self.bot_username.as_deref() }));
        if let Some(ParsedInput::Command { id: Cmd::Start, args }) = parsed {
            if !args.is_empty() && self.try_handle_pairing_payload(&msg, args) { return; }
        }
        let Some((chat_id, epoch)) = self.authorize_with_epoch(&msg) else { return };
        if let Some(p) = parsed {
            match p {
                ParsedInput::ForeignBot | ParsedInput::Empty => return,
                ParsedInput::Command { id: Cmd::New, args } => {
                    let name = if args.is_empty() { format!("tg-{}", now_ms()) } else { sanitize_session_id(args) };
                    self.switch_session_async(chat_id, epoch, name, "Started", true);
                    return;
                }
                ParsedInput::Command { id: Cmd::Use, args } => {
                    let clean = sanitize_session_id(args);
                    if !self.shared.state_dir.join("sessions").join(&clean).is_dir() {
                        let (bot, raw_a) = (self.clone(), args.to_owned());
                        thread::spawn(move || { let _ = bot.send_text(chat_id, &format!("No session `{raw_a}`. Use `/new {raw_a}` to create it."), None); });
                        return;
                    }
                    self.switch_session_async(chat_id, epoch, clean, "Switched to", false);
                    return;
                }
                ParsedInput::Command { id, args } => {
                    let mapped_reply = match id {
                        Cmd::Reset | Cmd::Meter | Cmd::Memory => self.mapped_reply_session(&msg, chat_id, epoch),
                        Cmd::Stop | Cmd::Consolidate if args.trim().is_empty() => self.mapped_reply_session(&msg, chat_id, epoch),
                        _ => None,
                    };
                    if let (Cmd::Reset, Some(ref s)) = (id, &mapped_reply) {
                        if !self.session_exists(s) {
                            let (bot, missing) = (self.clone(), s.clone());
                            thread::spawn(move || { let _ = bot.send_text(chat_id, &format!("No session `{missing}`."), None); });
                            return;
                        }
                    }
                    let target = mapped_reply.filter(|s| self.session_exists(s)).unwrap_or_else(|| self.active_session());
                    let (a, b) = (args.to_owned(), self.clone());
                    thread::spawn(move || if b.is_live_epoch(epoch) { b.handle_command_id(chat_id, epoch, target, id, &a); });
                    return;
                }
                ParsedInput::Usage(s) => { let (u, b) = (s.usage, self.clone()); thread::spawn(move || { let _ = b.send_text(chat_id, &format!("Usage: `{u}`"), None); }); return; }
                ParsedInput::Suggest { original, spec } => { let (o, n, b) = (original.to_owned(), spec.name, self.clone()); thread::spawn(move || { let _ = b.send_text(chat_id, &format!("Unknown command `{o}`. Did you mean `/{n}`? (Prefix with `//` to send as text.)"), None); }); return; }
                ParsedInput::Literal(lit) => { let mut m = msg.clone(); m["text"] = json!(lit); self.dispatch_text_turn(chat_id, epoch, m); return; }
                ParsedInput::Prompt(_) => {}
            }
        }
        self.dispatch_text_turn(chat_id, epoch, msg);
    }

    fn dispatch_text_turn(self: &Arc<Self>, chat_id: i64, epoch: u64, msg: Value) {
        let reply_mid = msg["reply_to_message"]["message_id"].as_i64().filter(|&id| id > 0);
        let in_mid = msg["message_id"].as_i64().filter(|&id| id > 0);
        let routed = self.shared.tg_mutate(|tg, next| {
            if tg.gen != self.gen || tg.state.epoch != epoch || next.owner.is_none_or(|o| o.chat_id != chat_id) {
                return Ok((false, None));
            }
            let prev = next.active_session.clone();
            let mut dirty = false;
            let mut switched = false;
            let sess = if let Some(rmid) = reply_mid {
                if let Some(mapped) = next.session_for_message(rmid).map(str::to_owned) {
                    if self.session_exists(&mapped) {
                        if sanitize_session_id(&prev) != sanitize_session_id(&mapped) {
                            next.active_session = mapped.clone();
                            dirty = true;
                            switched = true;
                        }
                        mapped
                    } else {
                        dirty |= next.forget_message(rmid);
                        prev.clone()
                    }
                } else { prev.clone() }
            } else { prev.clone() };
            if let Some(mid) = in_mid { dirty |= next.remember_messages(&[mid], &sess); }
            Ok((dirty, Some((sess, prev, switched))))
        });
        let (sess, prev, switched) = match routed {
            Ok(Some(v)) => v,
            Ok(None) => return,
            Err(e) => {
                let (bot, err_s) = (self.clone(), format!("{e:#}"));
                thread::spawn(move || { let _ = bot.send_text(chat_id, &format!("Session routing error: {err_s}"), in_mid); });
                return;
            }
        };
        if switched {
            self.shared.log_event(&sess, &format!("telegram reply switched session {prev} -> {sess}"));
            let (bot, s_notice) = (self.clone(), sess.clone());
            thread::spawn(move || { let _ = bot.send_text_tracked(chat_id, epoch, &s_notice, &format!("Switched to session: `{s_notice}`"), None); });
        }
        if self.shared.is_steerable(&sess) {
            let bot = self.clone();
            thread::spawn(move || if bot.is_live_epoch(epoch) { bot.handle_steer_or_enqueue(&sess, chat_id, epoch, msg); });
            return;
        }
        self.enqueue_turn(&sess, QueuedTurn::Raw(msg));
    }

    #[cfg(test)]
    fn enqueue_session_msg(self: &Arc<Self>, session: &str, _chat_id: i64, msg: Value) { self.enqueue_turn(session, QueuedTurn::Raw(msg)); }

    fn enqueue_turn(self: &Arc<Self>, session: &str, item: QueuedTurn) {
        let tx = self.session_queues.lock().unwrap().entry(sanitize_session_id(session)).or_insert_with(|| {
            let (tx, rx) = mpsc::channel::<QueuedTurn>();
            // Weak<TelegramBot> prevents TelegramBot -> Sender -> worker -> Arc<TelegramBot> reference leaks.
            let (weak, sess) = (Arc::downgrade(self), session.to_owned());
            thread::spawn(move || while let Ok(item) = rx.recv() {
                let Some(bot) = weak.upgrade() else { break; };
                if bot.is_stale() { break; }
                match item {
                    QueuedTurn::Raw(m) => if let Some((cid, ep)) = bot.authorize_with_epoch(&m) { bot.handle_prompt_with(&sess, cid, ep, &m, None); },
                    QueuedTurn::Prepared { msg, prompt, images } => if let Some((cid, ep)) = bot.authorize_with_epoch(&msg) { bot.handle_prompt_with(&sess, cid, ep, &msg, Some((prompt, images))); },
                }
            });
            tx
        }).clone();
        let _ = tx.send(item);
    }

    fn handle_steer_or_enqueue(self: &Arc<Self>, session: &str, chat_id: i64, epoch: u64, msg: Value) {
        let mid = msg["message_id"].as_i64();
        if let Some(m) = mid { self.shared.set_telegram_target(session, chat_id, m); }
        match self.prepare_prompt(session, mid, &msg, extract_attachment(&msg)) {
            Ok((p, imgs)) if !p.is_empty() => {
                if !self.is_live_epoch(epoch) { return; }
                if self.shared.try_steer_with_ack(session, p.clone(), imgs.clone()).is_none_or(|rx| rx.recv().is_err()) {
                    self.enqueue_turn(session, QueuedTurn::Prepared { msg, prompt: p, images: imgs });
                }
            }
            Ok(_) => {}
            Err(_) => self.enqueue_turn(session, QueuedTurn::Raw(msg)),
        }
    }

    fn prepare_prompt(&self, session: &str, msg_id: Option<i64>, msg: &Value, attachment: Option<Attachment>) -> Result<(String, Vec<String>)> {
        let (mut saved, mut images, mut oversized) = (None, Vec::new(), false);
        if let Some(att) = attachment {
            if att.size.is_some_and(|s| s as usize > MAX_FILE_BYTES) {
                oversized = true;
            } else if let Some(fp) = tg_json_api(&self.api_base, &self.token, "getFile", &json!({"file_id": att.id}))?["file_path"].as_str() {
                let resp = http_client().get(format!("{}/file/bot{}/{fp}", self.api_base, self.token)).send().map_err(|e| anyhow::anyhow!("Telegram file download failed: {}", e.without_url()))?;
                if !resp.status().is_success() { bail!("Telegram file download HTTP {}", resp.status()); }
                let mut bytes = Vec::new();
                resp.take((MAX_FILE_BYTES + 1) as u64).read_to_end(&mut bytes).map_err(|e| anyhow::anyhow!("Telegram file read failed: {e}"))?;
                if bytes.len() > MAX_FILE_BYTES { bail!("Telegram attachment exceeds 20 MiB limit"); }
                let paths = SessionPaths::from_root(&self.shared.state_dir, session);
                paths.ensure_dirs()?;
                let ext = match att.kind { "photo" => ".jpg", "voice" => ".ogg", _ => "" };
                let raw = if att.filename.is_empty() { format!("{}-{}{ext}", att.kind, msg_id.unwrap_or(0)) } else { att.filename };
                let safe: String = raw.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '_' }).take(120).collect();
                let dest = paths.inbox.join(format!("{}-{}-{safe}", now_ms(), &uuid::Uuid::new_v4().simple().to_string()[..6]));
                fs::write(&dest, &bytes)?;
                if let Some(u) = model::encode_image_bytes(&bytes, &safe, &att.mime) { images.push(u); }
                saved = Some(dest.display().to_string());
            }
        }
        let mut prompt = build_user_prompt(msg, saved.as_deref());
        if oversized {
            if !prompt.is_empty() { prompt.push_str("\n\n"); }
            prompt.push_str("[Attachment not downloaded: exceeds Telegram's 20 MiB bot limit]");
        }
        Ok((prompt, images))
    }

    #[cfg(test)]
    fn handle_prompt(&self, session: &str, chat_id: i64, msg: &Value) {
        let ep = self.shared.tg.lock().unwrap().state.epoch;
        self.handle_prompt_with(session, chat_id, ep, msg, None);
    }

    fn handle_prompt_with(&self, session: &str, chat_id: i64, epoch: u64, msg: &Value, prebuilt: Option<(String, Vec<String>)>) {
        let (msg_id, att) = (msg["message_id"].as_i64(), if prebuilt.is_none() { extract_attachment(msg) } else { None });
        if let Some(mid) = msg_id { self.shared.set_telegram_target(session, chat_id, mid); }
        let _typing = start_typing(&self.api_base, &self.token, chat_id);
        let res = (|| -> Result<()> {
            let (prompt, images) = match prebuilt { Some(p) => p, None => self.prepare_prompt(session, msg_id, msg, att)? };
            if prompt.is_empty() { return Ok(()); }
            let (model, prof) = self.shared.telegram_model_state();
            if let Some(p) = setup::missing_profile(&self.shared.providers_dir, prof.as_deref()) {
                let _ = self.send_text_tracked(chat_id, epoch, session, &format!("Profile '{p}' was removed. Use /model default or /model <profile> to switch."), msg_id);
                return Ok(());
            }
            let out = daemon::dispatch(Request::Say(SayRequest { session: session.to_owned(), text: prompt, images, model, ..SayRequest::default() }), &self.shared)?;
            if let Some(r) = out["reply"].as_str().filter(|s| !s.trim().is_empty()) { let _ = self.send_text_tracked(chat_id, epoch, session, r, msg_id); }
            let files = str_array(&out["files"]);
            if !files.is_empty() { self.send_files_tracked(chat_id, epoch, session, &files, msg_id)?; }
            Ok(())
        })();
        drop(_typing);
        if let Err(e) = res { let _ = self.send_text_tracked(chat_id, epoch, session, &format!("Error: {e:#}"), msg_id); }
    }

    #[cfg(test)]
    fn handle_command(&self, chat_id: i64, raw: &str) {
        if let ParsedInput::Command { id, args } = commands::classify(raw, Surface::Telegram { bot_username: self.bot_username.as_deref() }) {
            let ep = self.shared.tg.lock().unwrap().state.epoch;
            self.handle_command_id(chat_id, ep, self.active_session(), id, args);
        }
    }

    fn handle_command_id(&self, chat_id: i64, epoch: u64, active: String, cmd: Cmd, arg: &str) {
        let bullet = |list: Vec<String>| list.iter().map(|s| format!("- `{s}`")).collect::<Vec<_>>().join("\n");
        let track_session: Option<String> = match cmd {
            Cmd::Reset | Cmd::Meter | Cmd::Memory => Some(active.clone()),
            Cmd::Stop if !arg.eq_ignore_ascii_case("all") => Some(if arg.is_empty() { active.clone() } else { arg.to_owned() }),
            Cmd::Consolidate if !arg.eq_ignore_ascii_case("all") => Some(if arg.is_empty() { active.clone() } else { arg.to_owned() }),
            _ => None,
        };
        let reply = match cmd {
            Cmd::Start | Cmd::Help => format!("Connected to Yohaku (session: `{active}`).\n\nCommands:\n{}", commands::help(Surface::Telegram { bot_username: self.bot_username.as_deref() })),
            Cmd::Model => {
                let fmt_cfg = |c: &model::ProviderConfig| format!("`{}` (`{:?}`, effort: `{}`)", c.model, c.protocol, c.effort.as_deref().unwrap_or("default"));
                if arg.is_empty() || arg.eq_ignore_ascii_case("list") || arg.eq_ignore_ascii_case("ls") {
                    let (ov, prof) = self.shared.telegram_model_state();
                    let profiles = model::summarize_provider_profiles(&self.shared.providers_dir);
                    let list = if profiles.is_empty() { String::new() } else { format!("\nProviders:\n{}", profiles.iter().map(|(n, d)| format!("- `{n}` ({d})")).collect::<Vec<_>>().join("\n")) };
                    if let Some(p) = setup::missing_profile(&self.shared.providers_dir, prof.as_deref()) {
                        format!("Model: profile `{p}` was removed.{list}\nUse `/model default` or `/model <profile>` to switch.")
                    } else {
                        let resolved = ov.as_deref().and_then(|s| self.shared.provider.resolve_override_in(s, &self.shared.providers_dir, env_str).ok());
                        format!("Model: {}{list}\nUse `/model <profile|model> [effort]`, `/model @<effort>`, or `/model default`.", fmt_cfg(resolved.as_ref().unwrap_or(&self.shared.provider)))
                    }
                } else {
                    // Transactional model switch + disk persist under one lock (fixes C2).
                    self.shared.tg_mutate(|_, next| {
                        if let Some(p) = arg.trim().starts_with('@').then(|| setup::missing_profile(&self.shared.providers_dir, next.model_profile.as_deref())).flatten() {
                            return Ok((false, format!("Profile '{p}' was removed. Use /model default or /model <profile> to switch.")));
                        }
                        match model::switch_model_override(&self.shared.provider, &mut next.model_override, arg, &self.shared.providers_dir, env_str) {
                            Ok(opt) => {
                                next.model_profile = opt.as_ref().and_then(|_| model::active_profile_in(&self.shared.providers_dir, next.model_override.as_deref()));
                                let m = opt.map_or_else(|| format!("Reset model to `{}`.", self.shared.provider.model), |c| format!("Switched to {}.", fmt_cfg(&c)));
                                Ok((true, m))
                            }
                            Err(e) => Ok((false, format!("Model error: {e:#}"))),
                        }
                    }).unwrap_or_else(|e| format!("Model save error: {e:#}"))
                }
            }
            Cmd::Sessions => session::list_sessions_filtered(&self.shared.state_dir, (!arg.trim().is_empty()).then_some(arg)).map_or_else(|e| format!("Error: {e:#}"), |ss| {
                let (cur, run) = (sanitize_session_id(&active), self.shared.active_sessions().into_iter().collect::<HashSet<_>>());
                let list: Vec<String> = ss.into_iter().take(30).map(|s| {
                    let tags: Vec<&str> = [(s == cur, "active"), (run.contains(&s), "running")].into_iter().filter(|(b, _)| *b).map(|(_, l)| l).collect();
                    if tags.is_empty() { format!("- `{s}`") } else { format!("- `{s}` ({})", tags.join(", ")) }
                }).collect();
                if list.is_empty() { "No matching sessions.".into() } else { list.join("\n") }
            }),
            Cmd::Skills => { let l = session::list_skills(&self.shared.state_dir); if l.is_empty() { "No skills learned yet.".into() } else { format!("**Learned skills**\n{}", bullet(l)) } }
            Cmd::Memory => memory::format_memory_overview(&self.shared.state_dir, &active),
            Cmd::Consolidate => {
                let t = if arg.eq_ignore_ascii_case("all") { None } else if !arg.is_empty() { Some(arg.to_owned()) } else { Some(active) };
                daemon::dispatch(Request::Consolidate { session: t }, &self.shared).map_or_else(|e| format!("Consolidate error: {e:#}"), |v| v["summary"].as_str().unwrap_or("Done.").to_owned())
            }
            Cmd::Schedules => schedule::format_summary(&schedule::load(&self.shared.state_dir)),
            Cmd::Secrets => { let l: Vec<String> = secrets::list_names(&self.shared.state_dir).into_iter().map(|n| secrets::env_var_name(&n)).collect(); if l.is_empty() { "No blind secrets stored. Use `/handoff secret <name>`.".into() } else { format!("**Blind secrets** (auto-redacted)\n{}", bullet(l)) } }
            Cmd::Handoff => {
                let mut p = arg.split_whitespace();
                let (mode, target) = (p.next().unwrap_or(""), p.next());
                if mode != "browser" && !(mode == "secret" && target.is_some()) { "Usage: `/handoff secret <name>` or `/handoff browser`".into() } else {
                    let lbl = match (mode, target) { ("secret", Some(n)) => format!("One-time secret drop for `YOHAKU_SECRET_{}`", n.to_ascii_uppercase()), _ => "One-time live browser login".into() };
                    let hook = self.shared.handoff_done_hook(Some(&active), mode, target);
                    let res: Result<String> = (|| match self.shared.handoff_hub.register(mode, target, None, 300, hook.clone())? {
                        Some((u, _)) => Ok(u),
                        None => handoff::start(&self.shared.state_dir, mode, target, None, 300, false).map(|s| { let u = s.url.clone(); thread::spawn(move || { let o = s.wait(); if o != "expired" { if let Some(cb) = hook { cb(&o); } } }); u }),
                    })();
                    res.map_or_else(|e| format!("Handoff failed: {e:#}"), |u| format!("{lbl} (expires in 5 min, burns after 1 use):\n{u}"))
                }
            }
            Cmd::Reset => match daemon::dispatch(Request::Reset { session: active.clone() }, &self.shared) {
                Ok(_) => format!("Reset session `{active}`."),
                Err(e) => format!("Reset error: {e:#}"),
            },
            Cmd::Stop => {
                let (s, all) = if arg.eq_ignore_ascii_case("all") { (String::new(), true) } else if !arg.is_empty() { (arg.to_owned(), false) } else { (active, false) };
                let c = daemon::dispatch(Request::Stop { session: s, all }, &self.shared).ok().map(|v| str_array(&v["cancelled"])).unwrap_or_default();
                if c.is_empty() { "Nothing is running.".into() } else { format!("Stopping: {}", c.iter().map(|s| format!("`{s}`")).collect::<Vec<_>>().join(", ")) }
            }
            Cmd::Meter => format!("**{active}**\n`{}`", SessionPaths::from_root(&self.shared.state_dir, &active).load_meter().summary_line()),
            Cmd::Cdp => chrome_cdp::discover(Some(&self.shared.state_dir), self.shared.options.chrome_cdp.as_deref(), self.shared.options.chrome_data_dir.as_deref()).map_or_else(|| "No signed-in Chrome CDP detected. Run `yohaku browser`.".into(), |e| format!("Chrome CDP connected:\n`{}`", e.ws_url)),
            _ => return,
        };
        match track_session {
            Some(ref sess) => { let _ = self.send_text_tracked(chat_id, epoch, sess, &reply, None); }
            None => { let _ = self.send_text(chat_id, &reply, None); }
        }
    }
}

pub fn read_configured_token() -> Option<String> {
    fs::read_to_string(config::default_config_path()).ok().and_then(|r| config::get_key(&r, "TELEGRAM_BOT_TOKEN").map(str::to_owned)).or_else(|| env_str("TELEGRAM_BOT_TOKEN"))
}

/// Single-poller Telegram supervisor (`Ok(())` = reconfigure, `Disconnected` = shutdown).
pub fn run_supervisor(_state_dir: PathBuf, shared: Arc<Shared>, rx: mpsc::Receiver<()>) {
    let pause = |msg: String| -> bool {
        eprintln!("Telegram paused: {msg}");
        shared.tg.lock().unwrap().conflict = Some(msg);
        rx.recv().is_ok()
    };
    loop {
        let Some(token) = read_configured_token() else {
            shared.clear_telegram_binding();
            if rx.recv().is_err() { return; }
            continue;
        };
        let base = telegram_api_base();
        let ident = match verify_telegram_token_at(&base, &token) {
            Ok(id) => Some(id),
            Err(VerifyError::Unauthorized(m)) => { if !pause(format!("Invalid Telegram token ({m}). Re-run `yohaku telegram`.")) { return; } continue; }
            Err(VerifyError::Offline(_)) => bot_id_from_token(&token).map(|id| BotIdentity { id, username: String::new() }),
        };
        let (bid, buname) = match ident { Some(id) => (Some(id.id), (!id.username.is_empty()).then_some(id.username)), None => (bot_id_from_token(&token), None) };
        if let Ok(Some(hook)) = get_webhook_info(&base, &token) {
            if !pause(format!("Telegram webhook active ({hook}); delete it or use a dedicated bot token.")) { return; }
            continue;
        }
        let _poll_lock = match bid {
            Some(id) => match acquire_flock(&bot_poll_lock_path(id), 0, "bot poll lock busy") {
                Ok(g) => Some(g),
                Err(_) => { if !pause(format!("Another Yohaku instance is already polling bot ID {id}.")) { return; } continue; }
            },
            None => None,
        };
        let bot = match TelegramBot::new_with_identity(token.clone(), base.clone(), bid, buname, env_str("TELEGRAM_OWNER_ID"), shared.clone()).map(Arc::new) {
            Ok(b) => b,
            Err(e) => { if !pause(format!("{e:#}")) { return; } continue; }
        };
        let _ = set_my_commands(&base, &token, &commands::telegram_commands());
        eprintln!("Telegram bot polling active");

        let (mut offset, mut backoff, mut conflicts) = (shared.tg.lock().unwrap().state.next_offset, 3u64, 0u8);
        'poll: loop {
            match rx.try_recv() { Ok(()) => break 'poll, Err(mpsc::TryRecvError::Disconnected) => return, Err(mpsc::TryRecvError::Empty) => {} }
            let timeout = if shared.tg.lock().unwrap().pending.is_some() { 5 } else { 25 };
            let err_msg = match tg_json_api_raw(&bot.api_base, &bot.token, "getUpdates", &json!({"offset": offset, "timeout": timeout, "allowed_updates": ["message", "callback_query"]})) {
                Ok(mut o) if (200..300).contains(&o.status) && o.data["ok"].as_bool() == Some(true) => {
                    if bot.is_stale() { break 'poll; }
                    backoff = 3; conflicts = 0;
                    let mut hi = offset;
                    for u in o.data.get_mut("result").and_then(Value::as_array_mut).into_iter().flatten() {
                        if let Some(m) = u.get_mut("message").filter(|m| m.is_object()) { bot.dispatch_incoming(m.take()); }
                        else if let Some(c) = u.get_mut("callback_query").filter(|c| c.is_object()) { bot.dispatch_callback(c.take()); }
                        if let Some(uid) = u["update_id"].as_i64() { hi = hi.max(uid + 1); }
                    }
                    if hi > offset {
                        offset = hi;
                        if let Err(e) = shared.tg_mutate(|tg, next| {
                            if tg.gen != bot.gen { return Ok((false, ())); }
                            next.next_offset = offset;
                            Ok((true, ()))
                        }) { eprintln!("Telegram offset save failed: {e:#}"); }
                    }
                    continue;
                }
                Ok(o) if o.status == 409 => {
                    conflicts = conflicts.saturating_add(1);
                    if conflicts >= 3 {
                        bot.shutdown_workers();
                        if !pause("Telegram 409 Conflict: another host/client is polling this token.".into()) { return; }
                        break 'poll;
                    }
                    format!("HTTP 409 Conflict (retry {conflicts}/3)")
                }
                Ok(o) => format!("HTTP {}: {}", o.status, o.data["description"].as_str().unwrap_or("failed")),
                Err(e) => format!("{e:#}"),
            };
            eprintln!("Telegram polling error: {err_msg}");
            match rx.recv_timeout(Duration::from_secs(backoff)) { Ok(()) => { bot.shutdown_workers(); break 'poll; } Err(mpsc::RecvTimeoutError::Disconnected) => { bot.shutdown_workers(); return; } Err(mpsc::RecvTimeoutError::Timeout) => {} }
            backoff = (backoff * 2).min(30);
        }
        bot.shutdown_workers();
    }
}

struct Attachment { kind: &'static str, id: String, size: Option<u64>, filename: String, mime: String }

fn extract_attachment(msg: &Value) -> Option<Attachment> {
    for (kind, item) in [("photo", msg["photo"].as_array().and_then(|a| a.last())), ("document", msg.get("document")), ("voice", msg.get("voice")), ("audio", msg.get("audio")), ("video", msg.get("video")), ("video_note", msg.get("video_note")), ("animation", msg.get("animation"))] {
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
    let quote = msg["quote"]["text"].as_str().or_else(|| msg["reply_to_message"]["text"].as_str()).or_else(|| msg["reply_to_message"]["caption"].as_str()).map_or("", str::trim);
    if !quote.is_empty() { parts.push(format!("[Replying to: {}]", json!(&quote[..floor_char_boundary(quote, 4096)]))); }
    let text = msg["text"].as_str().or_else(|| msg["caption"].as_str()).map_or("", str::trim);
    if !text.is_empty() { parts.push(text.to_owned()); }
    if let Some(p) = saved_path { parts.push(format!("[Incoming attachment saved at: {p}]")); }
    parts.join("\n\n")
}
