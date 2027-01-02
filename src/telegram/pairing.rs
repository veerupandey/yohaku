//! Single-mutex authoritative Telegram runtime (v2), 50-bit Crockford Base32 pairing,
//! and shared CLI `/telegram` controller (zero CLI `getUpdates` polling).

use crate::{
    cli::term::TurnInterrupt,
    config, daemon, session::{env_str, now_ms, sanitize_session_id, write_json_durable},
    setup, telegram::{self, VerifyError},
};
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{collections::{HashMap, VecDeque}, fs, path::{Path, PathBuf}, thread, time::{Duration, Instant}};
use subtle::ConstantTimeEq;

pub const CODE_LEN: usize = 10;
pub const PAIR_TTL: Duration = Duration::from_secs(600);
pub const MESSAGE_ROUTE_CAP: usize = 512;
const CROCKFORD: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
pub struct TelegramOwner { pub user_id: i64, pub chat_id: i64 }

#[derive(Debug, Clone)]
pub struct TelegramSendCtx {
    pub api_base: String,
    pub token: String,
    pub chat_id: i64,
    pub gen: u64,
    pub epoch: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TelegramState {
    pub version: u32,
    pub bot_id: Option<i64>,
    pub bot_username: Option<String>,
    pub epoch: u64,
    pub owner: Option<TelegramOwner>,
    #[serde(skip_serializing)]
    pub owner_id: Option<String>,
    pub active_session: String,
    pub model_override: Option<String>,
    pub model_profile: Option<String>,
    pub next_offset: i64,
    pub paired_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "VecDeque::is_empty")]
    pub message_sessions: VecDeque<(i64, String)>,
}

impl Default for TelegramState {
    fn default() -> Self {
        Self { version: 2, bot_id: None, bot_username: None, epoch: 0, owner: None, owner_id: None, active_session: "telegram".into(), model_override: None, model_profile: None, next_offset: 0, paired_at_ms: None, message_sessions: VecDeque::new() }
    }
}

impl TelegramState {
    /// Records unique positive Telegram `message_id -> session_id` routes with bounded FIFO eviction.
    pub fn remember_messages(&mut self, ids: &[i64], session: &str) -> bool {
        let sid = sanitize_session_id(session);
        if sid.is_empty() { return false; }
        let mut changed = false;
        for &id in ids {
            if id <= 0 { continue; }
            self.message_sessions.retain(|(existing, _)| *existing != id);
            self.message_sessions.push_back((id, sid.clone()));
            while self.message_sessions.len() > MESSAGE_ROUTE_CAP { self.message_sessions.pop_front(); }
            changed = true;
        }
        changed
    }

    pub fn session_for_message(&self, msg_id: i64) -> Option<&str> {
        if msg_id <= 0 { return None; }
        self.message_sessions.iter().rev().find(|(id, _)| *id == msg_id).map(|(_, s)| s.as_str())
    }

    pub fn forget_message(&mut self, msg_id: i64) -> bool {
        let before = self.message_sessions.len();
        self.message_sessions.retain(|(id, _)| *id != msg_id);
        self.message_sessions.len() != before
    }
}

/// Shared persistent owner-revocation transition (used on bot switch, disconnect, and offline unpair).
pub fn revoke_owner(state: &mut TelegramState, reset_offset: bool) -> Result<u64> {
    state.owner = None; state.owner_id = None; state.paired_at_ms = None;
    state.message_sessions.clear();
    if reset_offset { state.next_offset = 0; }
    state.epoch = state.epoch.checked_add(1).context("telegram epoch overflow")?;
    Ok(state.epoch)
}

#[derive(Debug, Clone)]
pub struct PendingPair { pub bot_id: Option<i64>, pub epoch: u64, code: [u8; CODE_LEN], pub expires: Instant, pub invalid_attempts: u64 }
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairTicket { pub epoch: u64, pub bot_username: String, pub code: String, pub expires_in_s: u64 }
#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TelegramPhase { Unconfigured, Unpaired, Pairing, Paired, Conflict }

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelegramStatusView {
    pub phase: TelegramPhase, pub bot_id: Option<i64>, pub bot_username: Option<String>,
    pub epoch: u64, pub paired: bool, pub owner_id: Option<i64>,
    pub expires_in_s: Option<u64>, pub invalid_attempts: u64, pub conflict: Option<String>,
}

#[derive(Debug)]
pub enum RedeemOutcome { Matched { next_state: Box<TelegramState> }, Ignored, Expired }

/// Single authoritative mutex payload for ALL Telegram state, transport, targets, generation fencing, and pairing.
#[derive(Default)]
pub struct TelegramRuntime {
    pub gen: u64,
    pub loaded: bool,
    pub state: TelegramState,
    pub pending: Option<PendingPair>,
    pub conflict: Option<String>,
    pub auth: Option<(String, String)>, // (api_base, token)
    pub targets: HashMap<String, (i64, i64)>,
}

pub fn bot_id_from_token(token: &str) -> Option<i64> {
    let (pre, rest) = token.trim().split_once(':')?;
    (!rest.is_empty()).then(|| pre.parse::<i64>().ok().filter(|&id| id > 0)).flatten()
}
pub fn state_path(state_dir: &Path) -> PathBuf { state_dir.join("telegram.json") }
pub fn save_state(state_dir: &Path, state: &TelegramState) -> Result<()> { fs::create_dir_all(state_dir)?; write_json_durable(&state_path(state_dir), state, true) }

/// Loads `telegram.json` fail-closed, migrates genuine legacy v1/env state once, and invalidates
/// stale bindings on `bot_id` change without ever resurrecting legacy ownership on v2 files.
pub fn load_and_reconcile(state_dir: &Path, bot_id: Option<i64>, bot_username: Option<&str>, env_owner: Option<&str>, env_session: Option<&str>) -> Result<(TelegramState, bool)> {
    let path = state_path(state_dir);
    let (mut state, mut dirty) = if path.exists() {
        let raw = fs::read_to_string(&path).with_context(|| format!("read {} (refusing to start unpaired)", path.display()))?;
        let raw_val: serde_json::Value = serde_json::from_str(&raw).with_context(|| format!("parse {} (refusing to start unpaired; repair or remove corrupt file)", path.display()))?;
        let has_ver = raw_val.get("version").is_some();
        let mut st: TelegramState = serde_json::from_value(raw_val).with_context(|| format!("parse {} (invalid schema)", path.display()))?;
        if !has_ver { st.version = 1; }
        (st, false)
    } else {
        (TelegramState { version: 1, ..TelegramState::default() }, false)
    };

    let is_legacy = state.version < 2;
    let bot_changed = matches!((state.bot_id, bot_id), (Some(p), Some(c)) if p != c);
    if bot_changed {
        revoke_owner(&mut state, true)?;
        dirty = true;
    }
    if let Some(c) = bot_id { if state.bot_id != Some(c) { state.bot_id = Some(c); dirty = true; } }
    if let Some(u) = bot_username.filter(|s| !s.is_empty()) { if state.bot_username.as_deref() != Some(u) { state.bot_username = Some(u.to_owned()); dirty = true; } }

    if is_legacy && !bot_changed && state.owner.is_none() {
        let env_uid = env_owner.map(str::trim).filter(|s| !s.is_empty()).map(|s| s.parse::<i64>().context("invalid TELEGRAM_OWNER_ID")).transpose()?;
        let json_uid = state.owner_id.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(|s| s.parse::<i64>().context("invalid legacy owner_id")).transpose()?;
        let chat = fs::read_to_string(state_dir.join("telegram-chat.txt")).ok().and_then(|s| s.trim().parse::<i64>().ok());
        if state.next_offset == 0 {
            if let Some(off) = fs::read_to_string(state_dir.join("telegram-offset.txt")).ok().and_then(|s| s.trim().parse::<i64>().ok()).filter(|&o| o > 0) {
                state.next_offset = off; dirty = true;
            }
        }
        match (json_uid, env_uid) {
            (Some(j), Some(e)) if j != e => bail!("Telegram ownership conflict: telegram.json has owner {j} but TELEGRAM_OWNER_ID={e}; run `yohaku telegram unpair`"),
            (Some(uid), _) | (None, Some(uid)) => { state.owner = Some(TelegramOwner { user_id: uid, chat_id: chat.unwrap_or(uid) }); state.owner_id = None; dirty = true; }
            (None, None) => {}
        }
    }
    if let Some(s) = env_session.filter(|s| !s.trim().is_empty()) { state.active_session = s.to_owned(); }
    state.version = 2;
    Ok((state, dirty))
}

pub fn generate_pair_code() -> [u8; CODE_LEN] {
    let b = *uuid::Uuid::new_v4().as_bytes();
    let mut bits = [b[0], b[1], b[2], b[3], b[4], b[5], b[7]].into_iter().fold(0u64, |a, x| (a << 8) | u64::from(x));
    let mut code = [0u8; CODE_LEN];
    for slot in &mut code { *slot = CROCKFORD[(bits & 0x1F) as usize]; bits >>= 5; }
    code
}

pub fn normalize_code(raw: &str) -> Option<[u8; CODE_LEN]> {
    let (mut out, mut len) = ([0u8; CODE_LEN], 0usize);
    for ch in raw.trim().chars() {
        if matches!(ch, '-' | ' ') { continue; }
        if len >= CODE_LEN || !ch.is_ascii() { return None; }
        let c = match ch.to_ascii_uppercase() as u8 { b'O' => b'0', b'I' | b'L' => b'1', x if CROCKFORD.contains(&x) => x, _ => return None };
        out[len] = c; len += 1;
    }
    (len == CODE_LEN).then_some(out)
}

impl TelegramRuntime {
    pub fn status(&mut self, configured: bool, now: Instant) -> TelegramStatusView {
        if self.pending.as_ref().is_some_and(|p| now >= p.expires) { self.pending = None; }
        let phase = if !configured { TelegramPhase::Unconfigured }
            else if self.conflict.is_some() { TelegramPhase::Conflict }
            else if self.pending.is_some() { TelegramPhase::Pairing }
            else if self.state.owner.is_some() { TelegramPhase::Paired }
            else { TelegramPhase::Unpaired };
        TelegramStatusView {
            phase, bot_id: self.state.bot_id, bot_username: self.state.bot_username.clone(), epoch: self.state.epoch,
            paired: self.state.owner.is_some(), owner_id: self.state.owner.map(|o| o.user_id),
            expires_in_s: self.pending.as_ref().map(|p| p.expires.saturating_duration_since(now).as_secs()),
            invalid_attempts: self.pending.as_ref().map_or(0, |p| p.invalid_attempts), conflict: self.conflict.clone(),
        }
    }

    pub fn begin_pair(&mut self, now: Instant) -> Result<PairTicket> {
        ensure!(self.state.bot_id.is_some(), "Telegram bot identity not ready yet; wait a second or re-run `/telegram`");
        ensure!(self.conflict.is_none(), "Telegram conflict active: {}", self.conflict.as_deref().unwrap_or(""));
        let next_epoch = self.state.epoch.checked_add(1).context("telegram epoch overflow")?;
        let code = generate_pair_code();
        self.state.epoch = next_epoch;
        self.pending = Some(PendingPair { bot_id: self.state.bot_id, epoch: next_epoch, code, expires: now + PAIR_TTL, invalid_attempts: 0 });
        Ok(PairTicket { epoch: next_epoch, bot_username: self.state.bot_username.clone().unwrap_or_else(|| "bot".into()), code: std::str::from_utf8(&code).unwrap_or("").into(), expires_in_s: PAIR_TTL.as_secs() })
    }

    pub fn try_redeem(&mut self, is_private: bool, is_bot: bool, from_id: i64, chat_id: i64, raw: &str, now: Instant) -> RedeemOutcome {
        if !is_private || is_bot { return RedeemOutcome::Ignored; }
        let Some(ref mut p) = self.pending else { return RedeemOutcome::Ignored; };
        if now >= p.expires { self.pending = None; return RedeemOutcome::Expired; }
        if p.bot_id != self.state.bot_id || p.epoch != self.state.epoch { self.pending = None; return RedeemOutcome::Ignored; }
        let Some(cand) = normalize_code(raw) else { p.invalid_attempts = p.invalid_attempts.saturating_add(1); return RedeemOutcome::Ignored; };
        if !bool::from(p.code.ct_eq(&cand)) { p.invalid_attempts = p.invalid_attempts.saturating_add(1); return RedeemOutcome::Ignored; }
        let Some(ep) = self.state.epoch.checked_add(1) else { return RedeemOutcome::Ignored; };
        let mut next = self.state.clone();
        next.owner = Some(TelegramOwner { user_id: from_id, chat_id }); next.owner_id = None; next.epoch = ep; next.paired_at_ms = Some(now_ms());
        next.message_sessions.clear();
        RedeemOutcome::Matched { next_state: Box::new(next) }
    }

    pub fn authorize_owner(&self, is_private: bool, is_bot: bool, from_id: i64, chat_id: i64) -> Option<i64> {
        (is_private && !is_bot && self.state.owner.is_some_and(|o| o.user_id == from_id)).then_some(chat_id)
    }

    pub fn resolve_send_ctx(&self, session: &str) -> Option<TelegramSendCtx> {
        let (base, tok) = self.auth.as_ref()?;
        let cid = self.targets.get(&sanitize_session_id(session)).map(|&(c, _)| c).or_else(|| self.state.owner.map(|o| o.chat_id))?;
        Some(TelegramSendCtx { api_base: base.clone(), token: tok.clone(), chat_id: cid, gen: self.gen, epoch: self.state.epoch })
    }

    pub fn resolve_chat(&self, session: &str) -> Option<(String, String, i64)> {
        self.resolve_send_ctx(session).map(|c| (c.api_base, c.token, c.chat_id))
    }
}

pub fn bot_poll_lock_path(bot_id: i64) -> PathBuf {
    let base = env_str("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(|| {
        let u: String = env_str("USER").or_else(|| env_str("USERNAME")).unwrap_or_else(|| "default".into()).chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect();
        std::env::temp_dir().join(format!("yohaku-rt-{u}"))
    });
    let _ = fs::create_dir_all(&base);
    #[cfg(unix)] { use std::os::unix::fs::PermissionsExt; let _ = fs::set_permissions(&base, fs::Permissions::from_mode(0o700)); }
    base.join(format!("yohaku-telegram-{bot_id}.lock"))
}

// ---- Shared CLI `/telegram` & `yohaku telegram [status|unpair]` controller ----

fn has_tg_cap(p: &serde_json::Value) -> bool { p["capabilities"].as_array().is_some_and(|a| a.iter().any(|c| c.as_str() == Some("telegram_control_v1"))) }

fn fetch_status(state_dir: &Path) -> Result<(bool, TelegramStatusView)> {
    if let Ok(v) = daemon::call_with_timeout(state_dir, &json!({"action": "telegram_status"}), Some(Duration::from_secs(2))) {
        if let Ok(view) = serde_json::from_value(v) { return Ok((true, view)); }
    }
    let tok = telegram::read_configured_token();
    let (st, _) = load_and_reconcile(state_dir, tok.as_deref().and_then(bot_id_from_token), None, env_str("TELEGRAM_OWNER_ID").as_deref(), None)?;
    let mut rt = TelegramRuntime { state: st, ..Default::default() };
    Ok((false, rt.status(tok.is_some(), Instant::now())))
}

pub fn run_cli_telegram(state_dir: &Path, sub: Option<&str>) -> Result<()> {
    match sub.map(str::trim).unwrap_or("").to_ascii_lowercase().as_str() {
        "status" => {
            let (up, v) = fetch_status(state_dir)?;
            let (bot, live) = (v.bot_username.as_deref().map_or("not configured".into(), |u| format!("@{u}")), if up { "daemon active" } else { "daemon stopped" });
            match v.phase {
                TelegramPhase::Unconfigured => eprintln!("  Telegram: not configured (run `yohaku telegram` or `/telegram`)."),
                TelegramPhase::Paired => eprintln!("  Telegram: connected to {bot} (owner {}, {live}).", v.owner_id.unwrap_or_default()),
                TelegramPhase::Pairing => eprintln!("  Telegram: {bot} waiting for pairing ({}s left).", v.expires_in_s.unwrap_or(0)),
                TelegramPhase::Unpaired => eprintln!("  Telegram: {bot} configured but unpaired ({live}). Run `/telegram` to pair."),
                TelegramPhase::Conflict => eprintln!("  Telegram: conflict — {}", v.conflict.as_deref().unwrap_or("polling conflict")),
            }
            return Ok(());
        }
        "unpair" | "disconnect" => {
            if daemon::ping(state_dir, 400).is_some_and(|p| has_tg_cap(&p)) {
                let _ = daemon::call_with_timeout(state_dir, &json!({"action": "telegram_disconnect"}), Some(Duration::from_secs(3)))?;
                eprintln!("  Telegram owner unpaired."); return Ok(());
            }
            let _lock = crate::control::acquire_flock(&state_dir.join(".daemon.lock"), 1_000, "daemon running")?;
            let (mut st, _) = load_and_reconcile(state_dir, None, None, None, None)?;
            revoke_owner(&mut st, false)?;
            save_state(state_dir, &st)?;
            let cfg = config::default_config_path();
            if cfg.is_file() { let _ = config::config_set(&cfg, "TELEGRAM_OWNER_ID", None); }
            eprintln!("  Telegram owner unpaired locally."); return Ok(());
        }
        "" | "connect" | "pair" => {}
        other => bail!("unknown telegram subcommand '{other}' (use: status, unpair)"),
    }

    // 1. Ensure a compatible daemon owns polling (CLI NEVER calls getUpdates).
    match daemon::ping(state_dir, 400) {
        Some(p) if !has_tg_cap(&p) => {
            eprintln!("  Running daemon is an older version without live Telegram pairing.");
            if !setup::confirm("  Restart background service now? [Y/n]: ", true)? { return Ok(()); }
            let _ = setup::ensure_service_started(state_dir)?;
        }
        Some(p) if p["telegram_enabled"].as_bool() == Some(false) => bail!("daemon started with --no-telegram; restart without --no-telegram"),
        Some(_) => {}
        None => match setup::service_state(state_dir) {
            setup::ServiceState::InstalledStopped => {
                if !setup::confirm("  Background service is stopped. Start it now? [Y/n]: ", true)? { return Ok(()); }
                let _ = setup::ensure_service_started(state_dir)?;
            }
            setup::ServiceState::DifferentStateDir => {
                eprintln!("  Telegram needs a daemon running for this state directory.");
                eprintln!("  The installed background service targets a different directory.");
                eprintln!("  Run `yohaku serve` in this environment, then run `/telegram` again.");
                return Ok(());
            }
            setup::ServiceState::Absent => {
                if setup::confirm("  Install & start background service so Telegram stays connected? [Y/n]: ", true)? {
                    setup::maybe_offer_env_key_copy()?;
                    setup::service_cmd(state_dir, "install")?;
                    let _ = setup::wait_for_daemon(state_dir, Duration::from_secs(5))?;
                } else {
                    eprintln!("  Run `yohaku serve` in another terminal, then run `yohaku telegram` again."); return Ok(());
                }
            }
            setup::ServiceState::Running => { let _ = setup::ensure_service_started(state_dir)?; }
        },
    }

    // 2. Prompt BotFather token if needed, verify, save via lens, hot-configure daemon.
    let (_, status) = fetch_status(state_dir)?;
    let mut need_tok = status.phase == TelegramPhase::Unconfigured;
    if status.phase == TelegramPhase::Paired {
        eprintln!("  Already connected to @{} (owner {}).", status.bot_username.as_deref().unwrap_or("bot"), status.owner_id.unwrap_or_default());
        if !setup::confirm("  Re-pair or switch Telegram bot? [y/N]: ", false)? { return Ok(()); }
        need_tok = setup::confirm("  Enter a new BotFather token? [y/N]: ", false)?;
    } else if !need_tok && setup::confirm(&format!("  Using @{}. Change BotFather token? [y/N]: ", status.bot_username.as_deref().unwrap_or("bot")), false)? {
        need_tok = true;
    }

    let configure_daemon = || -> Result<TelegramStatusView> {
        Ok(serde_json::from_value(daemon::call_with_timeout(state_dir, &json!({"action": "telegram_configure"}), Some(Duration::from_secs(10)))?)?)
    };
    if need_tok {
        eprintln!("\n  1. Open @BotFather in Telegram and send /newbot\n  2. Copy the HTTP API token\n  3. Paste it below (hidden)\n");
        let base = telegram::telegram_api_base();
        loop {
            let tok = setup::read_hidden("  BotFather token (Enter to cancel): ")?;
            let t = tok.trim();
            if t.is_empty() { eprintln!("  Cancelled."); return Ok(()); }
            match telegram::verify_telegram_token_at(&base, t) {
                Ok(id) => {
                    eprintln!("  Verified @{}.", id.username);
                    config::config_set(&config::default_config_path(), "TELEGRAM_BOT_TOKEN", Some(t))?;
                    config::reload_config_env();
                    let _ = configure_daemon()?;
                    break;
                }
                Err(VerifyError::Unauthorized(m)) => eprintln!("  Token rejected ({m}). Try again or Enter to cancel."),
                Err(VerifyError::Offline(m)) => eprintln!("  Network error ({m}). Try again or Enter to cancel."),
            }
        }
    } else if status.phase == TelegramPhase::Conflict {
        if let Some(c) = &status.conflict { eprintln!("  Previous conflict: {c}"); }
        let _ = configure_daemon()?;
    }

    // 3. Issue 50-bit pairing code and observe daemon status until redeemed (C11) or Ctrl-C.
    let ticket: PairTicket = serde_json::from_value(daemon::call_with_timeout(state_dir, &json!({"action": "telegram_pair_begin"}), Some(Duration::from_secs(3)))?)?;
    eprintln!("\n  @{}\n  Open:    https://t.me/{}?start={}\n  Or send: /start {}\n\n  Waiting for you (expires in {}m; Ctrl-C to stop waiting)…", ticket.bot_username, ticket.bot_username, ticket.code, ticket.code, ticket.expires_in_s.div_ceil(60));

    let intr = TurnInterrupt::attach();
    let deadline = Instant::now() + Duration::from_secs(ticket.expires_in_s + 5);
    while Instant::now() < deadline {
        if intr.is_cancelled() { eprintln!("\n  Stopped waiting (link stays valid until expiry)."); return Ok(()); }
        thread::sleep(Duration::from_millis(150));
        let Ok(v) = daemon::call_with_timeout(state_dir, &json!({"action": "telegram_status"}), Some(Duration::from_secs(2))) else { continue; };
        let Ok(cur) = serde_json::from_value::<TelegramStatusView>(v) else { continue; };
        if cur.phase == TelegramPhase::Paired && cur.epoch > ticket.epoch { eprintln!("  Connected to @{}.", ticket.bot_username); return Ok(()); }
        if cur.epoch > ticket.epoch { eprintln!("  Pairing superseded."); return Ok(()); }
        if cur.phase == TelegramPhase::Conflict { eprintln!("  Conflict: {}", cur.conflict.as_deref().unwrap_or("polling conflict")); return Ok(()); }
        if cur.phase != TelegramPhase::Pairing { eprintln!("  Pairing expired. Run `/telegram` to retry."); return Ok(()); }
    }
    eprintln!("  Timed out waiting for pairing."); Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::TempDir;

    #[test]
    fn crockford_pairing_single_use_dos_resistant_and_v2_no_resurrection() {
        let now = Instant::now();
        let code = generate_pair_code();
        let s = std::str::from_utf8(&code).unwrap();
        assert_eq!(normalize_code(&format!("{}-{}", &s[..5], &s[5..]).to_lowercase()), Some(code));
        assert_eq!(normalize_code("O0I1L-00000"), Some(*b"0011100000"));

        // Ready-identity gate: empty runtime rejects pairing ticket.
        assert!(TelegramRuntime::default().begin_pair(now).is_err());

        let mut rt = TelegramRuntime { state: TelegramState { bot_id: Some(123), bot_username: Some("b".into()), ..Default::default() }, ..Default::default() };
        assert_eq!(rt.authorize_owner(true, false, 999, 999), None);
        let t = rt.begin_pair(now).unwrap();
        for _ in 0..50 { assert!(matches!(rt.try_redeem(true, false, 999, 999, "0000000000", now + Duration::from_secs(2)), RedeemOutcome::Ignored)); }
        assert!(matches!(rt.try_redeem(false, false, 42, -1, &t.code, now + Duration::from_secs(3)), RedeemOutcome::Ignored));
        let next = match rt.try_redeem(true, false, 42, 42, &t.code, now + Duration::from_secs(4)) { RedeemOutcome::Matched { next_state } => *next_state, o => panic!("{o:?}") };
        rt.state = next; rt.pending = None; rt.targets.clear();
        assert!(matches!(rt.try_redeem(true, false, 77, 77, &t.code, now + Duration::from_secs(5)), RedeemOutcome::Ignored));
        assert_eq!(rt.authorize_owner(true, false, 42, 42), Some(42));

        let dir = TempDir::new("yh-tg-rec2");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("telegram.json"), r#"{"owner_id":"42","active_session":"work"}"#).unwrap();
        assert!(load_and_reconcile(&dir, Some(100), Some("a"), Some("99"), None).is_err());
        let (st, _) = load_and_reconcile(&dir, Some(100), Some("a"), Some("42"), None).unwrap();
        assert_eq!(st.owner, Some(TelegramOwner { user_id: 42, chat_id: 42 }));
        save_state(&dir, &st).unwrap();
        let (st2, _) = load_and_reconcile(&dir, Some(200), Some("b"), Some("42"), None).unwrap();
        assert_eq!(st2.owner, None);
        save_state(&dir, &st2).unwrap();
        let (st3, _) = load_and_reconcile(&dir, Some(200), Some("b"), Some("42"), None).unwrap();
        assert_eq!(st3.owner, None, "v2 unpaired state must never resurrect legacy env owner");

        // Bounded persistent message_sessions routes: cap 512, dedup moves newest, cleared on revoke & re-pair.
        let mut route_st = TelegramState { bot_id: Some(300), owner: Some(TelegramOwner { user_id: 42, chat_id: 42 }), ..Default::default() };
        for id in 1..=(MESSAGE_ROUTE_CAP as i64 + 1) {
            assert!(route_st.remember_messages(&[id], &format!("s-{id}")));
        }
        assert_eq!(route_st.message_sessions.len(), MESSAGE_ROUTE_CAP);
        assert_eq!(route_st.session_for_message(1), None, "oldest entry evicted at cap + 1");
        assert_eq!(route_st.session_for_message(2), Some("s-2"));
        assert_eq!(route_st.session_for_message(MESSAGE_ROUTE_CAP as i64 + 1), Some("s-513"));
        // Re-recording an existing ID updates its session without growing beyond cap.
        assert!(route_st.remember_messages(&[2], "s-updated"));
        assert_eq!(route_st.message_sessions.len(), MESSAGE_ROUTE_CAP);
        assert_eq!(route_st.session_for_message(2), Some("s-updated"));
        assert!(!route_st.remember_messages(&[0, -5], "s-bad"));
        save_state(&dir, &route_st).unwrap();
        let (reloaded, _) = load_and_reconcile(&dir, Some(300), None, None, None).unwrap();
        assert_eq!(reloaded.session_for_message(2), Some("s-updated"));
        // Re-pairing via try_redeem clears inherited routes.
        let mut rt2 = TelegramRuntime { state: reloaded, ..Default::default() };
        let t2 = rt2.begin_pair(now).unwrap();
        let redeemed = match rt2.try_redeem(true, false, 77, 77, &t2.code, now + Duration::from_secs(1)) {
            RedeemOutcome::Matched { next_state } => *next_state,
            o => panic!("{o:?}"),
        };
        assert!(redeemed.message_sessions.is_empty(), "try_redeem must clear prior owner message routes");
        let mut rev = route_st;
        revoke_owner(&mut rev, false).unwrap();
        assert!(rev.message_sessions.is_empty(), "revoke_owner must clear message routes");
    }
}
