use crate::session::{env_str, floor_char_boundary, http_client, http_fast};
use anyhow::{anyhow, bail, Result};
use reqwest::blocking::multipart;
use serde_json::{json, Value};
use std::{fmt, fs, io::Read, path::Path, sync::mpsc, thread, time::Duration};

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct BotIdentity {
    pub id: i64,
    pub username: String,
}

#[derive(Debug, Clone)]
pub enum VerifyError {
    Unauthorized(String),
    Offline(String),
}

impl fmt::Display for VerifyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unauthorized(m) => write!(f, "Telegram rejected token: {m}"),
            Self::Offline(m) => write!(f, "Telegram unreachable: {m}"),
        }
    }
}
impl std::error::Error for VerifyError {}

pub fn telegram_api_base() -> String {
    env_str("TELEGRAM_API_BASE")
        .unwrap_or_else(|| "https://api.telegram.org".into())
        .trim_end_matches('/')
        .to_owned()
}

pub(super) struct TgApiOutcome {
    pub status: u16,
    pub data: Value,
}

pub(super) fn tg_json_api_raw(api_base: &str, token: &str, method: &str, body: &Value) -> Result<TgApiOutcome> {
    let resp = http_client()
        .post(format!("{}/bot{token}/{method}", api_base.trim_end_matches('/')))
        .json(body)
        .send()
        .map_err(|e| anyhow!("Telegram {method} failed: {}", e.without_url()))?;
    let status = resp.status().as_u16();
    let data = resp.json::<Value>().unwrap_or(Value::Null);
    Ok(TgApiOutcome { status, data })
}

pub(super) fn tg_json_api(api_base: &str, token: &str, method: &str, body: &Value) -> Result<Value> {
    let mut out = tg_json_api_raw(api_base, token, method, body)?;
    if !(200..300).contains(&out.status) || out.data["ok"].as_bool() != Some(true) {
        bail!(
            "Telegram {method} HTTP {}: {}",
            out.status,
            out.data["description"].as_str().unwrap_or("failed")
        );
    }
    Ok(out.data["result"].take())
}

fn send_html_or_plain(api_base: &str, token: &str, mut body: Value, plain: &str) -> Result<Value> {
    body["text"] = json!(markdown_to_telegram_html(plain));
    body["parse_mode"] = json!("HTML");
    let mut out = tg_json_api_raw(api_base, token, "sendMessage", &body)?;
    if (200..300).contains(&out.status) && out.data["ok"].as_bool() == Some(true) { return Ok(out.data["result"].take()); }
    if out.status == 400 {
        body["text"] = json!(plain);
        if let Some(obj) = body.as_object_mut() { obj.remove("parse_mode"); }
        return tg_json_api(api_base, token, "sendMessage", &body);
    }
    bail!("Telegram sendMessage HTTP {}: {}", out.status, out.data["description"].as_str().unwrap_or("failed"))
}

fn extract_message_ids(res: &Value) -> Vec<i64> {
    if let Some(arr) = res.as_array() {
        arr.iter().filter_map(|m| m["message_id"].as_i64().filter(|&id| id > 0)).collect()
    } else {
        res["message_id"].as_i64().filter(|&id| id > 0).into_iter().collect()
    }
}

pub(super) fn send_text_api_tracked(api_base: &str, token: &str, chat_id: i64, text: &str, reply_to: Option<i64>, on_sent: &mut dyn FnMut(&[i64])) -> Result<()> {
    let clean = text.replace('\0', "");
    let clean = if clean.trim().is_empty() { "Done." } else { clean.trim() };
    for (i, chunk) in split_chunks(clean, 3900).iter().enumerate() {
        let mut body = json!({"chat_id": chat_id, "link_preview_options": {"is_disabled": true}});
        if i == 0 { if let Some(mid) = reply_to { body["reply_parameters"] = json!({"message_id": mid, "allow_sending_without_reply": true}); } }
        let res = send_html_or_plain(api_base, token, body, chunk)?;
        let ids = extract_message_ids(&res);
        if !ids.is_empty() { on_sent(&ids); }
    }
    Ok(())
}

pub(super) fn send_text_api(api_base: &str, token: &str, chat_id: i64, text: &str, reply_to: Option<i64>) -> Result<()> {
    send_text_api_tracked(api_base, token, chat_id, text, reply_to, &mut |_| {})
}

fn tg_get_raw(api_base: &str, token: &str, method: &str) -> std::result::Result<TgApiOutcome, VerifyError> {
    let resp = http_fast().get(format!("{}/bot{token}/{method}", api_base.trim_end_matches('/'))).send()
        .map_err(|e| VerifyError::Offline(format!("{method} failed: {}", e.without_url())))?;
    let status = resp.status().as_u16();
    let data = resp.json::<Value>().map_err(|e| VerifyError::Offline(format!("{method} decode failed: {}", e.without_url())))?;
    Ok(TgApiOutcome { status, data })
}

pub fn verify_telegram_token_at(api_base: &str, token: &str) -> std::result::Result<BotIdentity, VerifyError> {
    let out = tg_get_raw(api_base, token, "getMe")?;
    if matches!(out.status, 400 | 401 | 403 | 404) {
        return Err(VerifyError::Unauthorized(format!("HTTP {}: {}", out.status, out.data["description"].as_str().unwrap_or("invalid token"))));
    }
    if !(200..300).contains(&out.status) || out.data["ok"].as_bool() != Some(true) {
        return Err(VerifyError::Offline(format!("HTTP {}: {}", out.status, out.data["description"].as_str().unwrap_or("getMe failed"))));
    }
    let id = out.data["result"]["id"].as_i64().or_else(|| super::pairing::bot_id_from_token(token)).unwrap_or(0);
    Ok(BotIdentity { id, username: out.data["result"]["username"].as_str().unwrap_or("bot").to_owned() })
}

pub fn get_webhook_info(api_base: &str, token: &str) -> Result<Option<String>> {
    let Ok(out) = tg_get_raw(api_base, token, "getWebhookInfo") else { return Ok(None); };
    Ok(((200..300).contains(&out.status)).then(|| out.data["result"]["url"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)).flatten())
}

pub fn set_my_commands(api_base: &str, token: &str, commands: &Value) -> Result<()> {
    let body = json!({
        "commands": commands,
        "scope": { "type": "all_private_chats" }
    });
    let _ = tg_json_api(api_base, token, "setMyCommands", &body)?;
    Ok(())
}

fn post_multipart(base: &str, token: &str, method: &str, mut form: multipart::Form, reply_to: Option<i64>) -> Result<Vec<i64>> {
    if let Some(mid) = reply_to { form = form.text("reply_parameters", json!({"message_id": mid, "allow_sending_without_reply": true}).to_string()); }
    let resp = http_client().post(format!("{base}/bot{token}/{method}")).multipart(form).send().map_err(|e| anyhow!("Telegram {method} failed: {}", e.without_url()))?;
    let status = resp.status();
    let body = resp.text().unwrap_or_default();
    if !status.is_success() { bail!("Telegram {method} HTTP {status}: {body}"); }
    let Ok(data) = serde_json::from_str::<Value>(&body) else { return Ok(Vec::new()); };
    if data["ok"].as_bool() == Some(false) {
        bail!("Telegram {method} HTTP {status}: {}", data["description"].as_str().unwrap_or("failed"));
    }
    Ok(extract_message_ids(&data["result"]))
}

pub(super) fn send_files_api_tracked(api_base: &str, token: &str, chat_id: i64, paths: &[String], mut reply_to: Option<i64>, on_sent: &mut dyn FnMut(&[i64])) -> Result<()> {
    let base = api_base.trim_end_matches('/');
    let mut photo_batch: Vec<(String, Vec<u8>)> = Vec::new();
    let flush_photos = |batch: &mut Vec<(String, Vec<u8>)>, rt: &mut Option<i64>, cb: &mut dyn FnMut(&[i64])| -> Result<()> {
        if batch.is_empty() { return Ok(()); }
        let target = rt.take();
        let ids = if batch.len() == 1 {
            let (name, bytes) = batch.remove(0);
            send_single_file_api(base, token, chat_id, &name, bytes, true, target)?
        } else {
            let (mut form, mut media) = (multipart::Form::new().text("chat_id", chat_id.to_string()), Vec::with_capacity(batch.len()));
            for (i, (name, bytes)) in batch.drain(..).enumerate() {
                let f = format!("photo{i}");
                form = form.part(f.clone(), multipart::Part::bytes(bytes).file_name(name));
                media.push(json!({"type": "photo", "media": format!("attach://{f}")}));
            }
            post_multipart(base, token, "sendMediaGroup", form.text("media", Value::Array(media).to_string()), target)?
        };
        if !ids.is_empty() { cb(&ids); }
        Ok(())
    };
    for path in paths {
        let bytes = fs::read(path)?;
        if is_sendable_photo_bytes(path, &bytes) {
            photo_batch.push((clean_filename(path), bytes));
            if photo_batch.len() == 10 { flush_photos(&mut photo_batch, &mut reply_to, on_sent)?; }
        } else {
            flush_photos(&mut photo_batch, &mut reply_to, on_sent)?;
            let ids = send_single_file_api(base, token, chat_id, &clean_filename(path), bytes, false, reply_to.take())?;
            if !ids.is_empty() { on_sent(&ids); }
        }
    }
    flush_photos(&mut photo_batch, &mut reply_to, on_sent)
}

#[cfg(test)]
pub(super) fn send_files_api(api_base: &str, token: &str, chat_id: i64, paths: &[String], reply_to: Option<i64>) -> Result<()> {
    send_files_api_tracked(api_base, token, chat_id, paths, reply_to, &mut |_| {})
}

fn send_single_file_api(base: &str, token: &str, chat_id: i64, name: &str, bytes: Vec<u8>, as_photo: bool, reply_to: Option<i64>) -> Result<Vec<i64>> {
    let (method, field) = if as_photo { ("sendPhoto", "photo") } else if name.to_ascii_lowercase().ends_with(".mp4") { ("sendVideo", "video") } else { ("sendDocument", "document") };
    let form = multipart::Form::new().text("chat_id", chat_id.to_string()).part(field, multipart::Part::bytes(bytes).file_name(name.to_owned()));
    post_multipart(base, token, method, form, reply_to)
}

pub fn send_proactive_text_tracked(api_base: &str, token: &str, chat_id: i64, text: &str, on_sent: &mut dyn FnMut(&[i64])) -> Result<()> {
    if text.trim().is_empty() { Ok(()) } else { send_text_api_tracked(api_base, token, chat_id, text, None, on_sent) }
}

pub fn send_proactive_text(api_base: &str, token: &str, chat_id: i64, text: &str) -> Result<()> {
    send_proactive_text_tracked(api_base, token, chat_id, text, &mut |_| {})
}

/// RAII typing-indicator handle using interruptible `recv_timeout(4s)` (zero 10 Hz polling sleeps).
pub struct TypingGuard(Option<mpsc::Sender<()>>);
impl Drop for TypingGuard { fn drop(&mut self) { drop(self.0.take()); } }

pub fn start_typing(api_base: &str, token: &str, chat_id: i64) -> TypingGuard {
    let (tx, rx) = mpsc::channel();
    let url = format!("{}/bot{token}/sendChatAction", api_base.trim_end_matches('/'));
    thread::spawn(move || loop {
        let _ = http_fast().post(&url).json(&json!({"chat_id": chat_id, "action": "typing"})).send();
        if !matches!(rx.recv_timeout(Duration::from_secs(4)), Err(mpsc::RecvTimeoutError::Timeout)) { break; }
    });
    TypingGuard(Some(tx))
}

pub fn is_silent_reply(reply: &str) -> bool { matches!(reply.trim().to_ascii_lowercase().as_str(), "" | "no_reply" | "[no_reply]" | "[silent]" | "[empty]") }

pub fn deliver_proactive_tracked(api_base: &str, token: &str, chat_id: i64, reply: &str, files: &[String], on_sent: &mut dyn FnMut(&[i64])) -> Result<()> {
    if !is_silent_reply(reply) { send_proactive_text_tracked(api_base, token, chat_id, reply, on_sent)?; }
    if !files.is_empty() { send_files_api_tracked(api_base, token, chat_id, files, None, on_sent)?; }
    Ok(())
}

pub fn deliver_proactive(api_base: &str, token: &str, chat_id: i64, reply: &str, files: &[String]) -> Result<()> {
    deliver_proactive_tracked(api_base, token, chat_id, reply, files, &mut |_| {})
}

pub fn send_reaction(api_base: &str, token: &str, chat_id: i64, message_id: i64, emoji: &str) -> Result<String> {
    let e = match emoji.trim() { "" => "👍", s => s };
    tg_json_api(api_base, token, "setMessageReaction", &json!({"chat_id": chat_id, "message_id": message_id, "reaction": [{"type": "emoji", "emoji": e}]}))?;
    Ok(e.to_owned())
}

pub fn send_inline_keyboard(api_base: &str, token: &str, chat_id: i64, question: &str, ask_id: &str, options: &[String]) -> Result<i64> {
    let rows: Vec<Value> = options.iter().enumerate().map(|(i, label)| json!([{"text": label, "callback_data": format!("ask:{ask_id}:{i}")}])).collect();
    let res = send_html_or_plain(api_base, token, json!({"chat_id": chat_id, "reply_markup": {"inline_keyboard": rows}}), question)?;
    Ok(res["message_id"].as_i64().unwrap_or(0))
}

pub fn answer_callback_query(api_base: &str, token: &str, callback_id: &str, text: &str) -> Result<()> {
    tg_json_api(api_base, token, "answerCallbackQuery", &json!({"callback_query_id": callback_id, "text": text})).map(|_| ())
}

pub fn edit_message_text(api_base: &str, token: &str, chat_id: i64, message_id: i64, text: &str) -> Result<()> {
    if message_id > 0 { let _ = tg_json_api(api_base, token, "editMessageText", &json!({"chat_id": chat_id, "message_id": message_id, "text": text})); }
    Ok(())
}

fn is_sendable_photo_bytes(path: &str, bytes: &[u8]) -> bool {
    let l = path.to_ascii_lowercase();
    (l.ends_with(".jpg") || l.ends_with(".jpeg") || l.ends_with(".webp")) || (l.ends_with(".png") && !png_has_transparency(bytes))
}
#[cfg(test)]
pub(super) fn is_sendable_photo(path: &str) -> bool { fs::read(path).is_ok_and(|b| is_sendable_photo_bytes(path, &b)) }

/// Streaming O(width) PNG alpha check: opaque RGBA screenshots stay photo albums while transparent PNGs send via `sendDocument`.
pub fn png_has_transparency(bytes: &[u8]) -> bool {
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
