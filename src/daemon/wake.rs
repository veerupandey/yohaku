use super::{turns::TurnRegistry, PendingAsk, SayRequest, Shared};
use crate::{agent, events::{self, Event, Origin}, handoff, model::ModelClient, secrets, session::{self, write_json, SessionPaths}, telegram};
use anyhow::Result;
use serde_json::{json, Value};
use std::{io::{ErrorKind, Read}, net::TcpStream, path::PathBuf, sync::{atomic::{AtomicBool, Ordering}, Arc, Mutex, MutexGuard, TryLockError}, thread, time::{Duration, Instant}};

struct ClaimGuard<'a>(&'a Shared, Vec<PathBuf>);
impl Drop for ClaimGuard<'_> { fn drop(&mut self) { if !self.1.is_empty() { let mut c = self.0.claimed_events.lock().unwrap(); for p in &self.1 { c.remove(p); } } } }

/// Cancel- and deadline-aware, poison-recovering session mutex acquisition (shared by `Say` and `Reset`).
pub(super) fn try_lock_session<'a>(lock: &'a Mutex<()>, cancel: Option<&AtomicBool>, deadline: Option<Instant>) -> Option<MutexGuard<'a, ()>> {
    loop {
        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) { return None; }
        match lock.try_lock() {
            Ok(g) => return Some(g),
            Err(TryLockError::Poisoned(p)) => return Some(p.into_inner()),
            Err(TryLockError::WouldBlock) if deadline.is_none_or(|dl| Instant::now() < dl) => thread::sleep(Duration::from_millis(15)),
            Err(TryLockError::WouldBlock) => return None,
        }
    }
}

/// Quarantines permanently unrecoverable spooled events into `events/failed/` so they notify once and never loop or starve later batches.
fn quarantine_events(ack_items: &[(PathBuf, String)]) {
    for (p, _) in ack_items {
        let moved = p.parent().and_then(|d| {
            let failed = d.join("failed");
            std::fs::create_dir_all(&failed).ok()?;
            std::fs::rename(p, failed.join(p.file_name()?)).ok()
        });
        if moved.is_none() {
            eprintln!("quarantine move failed for {}; acknowledging to prevent loop", p.display());
            let _ = events::ack(p);
        }
    }
}

impl Shared {
    pub fn deliver_proactive_result(&self, session: &str, tg: Option<telegram::TelegramSendCtx>, res: Result<Value>, err_label: &str) {
        let target = tg.or_else(|| self.resolve_telegram_send_ctx(session));
        match res {
            Ok(res) => if let Some(ctx) = target {
                let _ = telegram::deliver_proactive_tracked(&ctx.api_base, &ctx.token, ctx.chat_id, res["reply"].as_str().unwrap_or("").trim(), &session::str_array(&res["files"]), &mut |ids| self.record_telegram_messages(&ctx, session, ids));
            }
            Err(err) => {
                eprintln!("{err_label} failed: {err:#}");
                if let Some(ctx) = target {
                    let _ = telegram::send_proactive_text_tracked(&ctx.api_base, &ctx.token, ctx.chat_id, &format!("{err_label} error: {err:#}"), &mut |ids| self.record_telegram_messages(&ctx, session, ids));
                }
            }
        }
    }

    fn dispatch_proactive_say(self: &Arc<Self>, sid: &str, text: String, workspace: Option<String>, ack_items: Vec<(PathBuf, String)>, err_label: &str) -> bool {
        let tg = self.resolve_telegram_send_ctx(sid);
        let (model, prof) = if self.is_telegram_session(sid) { self.telegram_model_state() } else { (None, None) };
        if let Some(p) = crate::setup::missing_profile(&self.providers_dir, prof.as_deref()) {
            self.deliver_proactive_result(sid, tg, Err(anyhow::anyhow!("Profile '{p}' was removed. Use /model default or /model <profile> to switch.")), err_label);
            quarantine_events(&ack_items);
            return true;
        }
        let check_paths = SessionPaths::from_root_with_workspace(&self.state_dir, sid, workspace.as_deref().map(PathBuf::from));
        if !check_paths.workspace.starts_with(&check_paths.session_dir) {
            if let Err(err) = check_paths.check_workspace() {
                self.deliver_proactive_result(sid, tg, Err(err), err_label);
                quarantine_events(&ack_items);
                return true;
            }
        }
        let _typing = tg.as_ref().map(|c| telegram::start_typing(&c.api_base, &c.token, c.chat_id));
        let res = run_say_with_acks(self, SayArgs { req: SayRequest { session: sid.to_owned(), text, model, workspace, ..SayRequest::default() }, ack_items, ..SayArgs::default() });
        drop(_typing);
        let ok = res.as_ref().is_ok_and(|v| v["cancelled"].as_bool() != Some(true));
        self.deliver_proactive_result(sid, tg, res, err_label);
        ok
    }

    pub fn enqueue_scheduled_event(self: &Arc<Self>, session: &str, job_id: &str, generation: u64, occurrence_unix_s: u64, text: String, workspace: Option<String>) -> Result<String> {
        let sid = session::sanitize_session_id(session);
        self.enqueue_event(&sid, &Event::new_scheduled(job_id, generation, occurrence_unix_s, text, workspace))?;
        Ok(sid)
    }

    fn enqueue_event(&self, sid: &str, event: &Event) -> Result<()> { events::enqueue(&self.state_dir, sid, event)?; self.log_event(sid, &format!("event {} ({})", event.id, event.source)); Ok(()) }

    pub(super) fn emit_external_event(self: &Arc<Self>, session: &str, source: String, text: String, files: Vec<String>) -> Result<Value> {
        let (sid, ev) = (session::sanitize_session_id(session), Event::new(Origin::External, source, text, files));
        let id = ev.id.clone();
        self.enqueue_event(&sid, &ev)?;
        let (sh, label) = (self.clone(), format!("Event ({id})"));
        thread::spawn(move || sh.drain_spooled_events(&sid, label));
        Ok(json!({"accepted": true, "session": session, "event_id": id}))
    }

    pub fn wake_session(self: &Arc<Self>, session: &str, event: Event, err_label: String) {
        let sid = session::sanitize_session_id(session);
        if let Err(err) = self.enqueue_event(&sid, &event) { eprintln!("failed to spool event for {sid}: {err:#}"); return; }
        self.drain_spooled_events(&sid, err_label);
    }

    fn claim_next_batch(&self, sid: &str, steerable_only: bool) -> Vec<(PathBuf, Event)> {
        let raw_pending = events::drain_pending(&self.state_dir, sid);
        if raw_pending.is_empty() { return Vec::new(); }
        let unclaimed: Vec<_> = {
            let mut claimed = self.claimed_events.lock().unwrap();
            claimed.retain(|p| p.exists());
            raw_pending.into_iter().filter(|(p, _)| !claimed.contains(p)).collect()
        };
        if unclaimed.is_empty() { return Vec::new(); }
        let adopted: std::collections::HashSet<String> = events::adopted_ids(&self.state_dir, sid).into_iter().collect();
        let mut claimed = self.claimed_events.lock().unwrap();
        let all: Vec<_> = unclaimed.into_iter().filter(|(p, ev)| {
            if claimed.contains(p) { return false; }
            if adopted.contains(&ev.id) { if let Err(e) = events::ack(p) { eprintln!("retry ack failed {}: {e}", p.display()); } return false; }
            true
        }).collect();
        let Some((_, first)) = all.first() else { return Vec::new(); };
        let key = (first.workspace.clone(), first.source.starts_with("schedule:"));
        let batch: Vec<_> = if steerable_only {
            all.into_iter().filter(|(_, ev)| ev.workspace.is_none() && !ev.source.starts_with("schedule:")).collect()
        } else {
            all.into_iter().take_while(|(_, ev)| ev.workspace == key.0 && ev.source.starts_with("schedule:") == key.1).collect()
        };
        for (p, _) in &batch { claimed.insert(p.clone()); }
        batch
    }

    pub fn drain_spooled_events(self: &Arc<Self>, session: &str, err_label: String) {
        let prep = |batch: Vec<(PathBuf, Event)>| {
            let ws = batch[0].1.workspace.clone();
            let prompt = batch.iter().map(|(_, ev)| ev.format_prompt()).collect::<Vec<_>>().join("\n\n");
            let items: Vec<(PathBuf, String)> = batch.into_iter().map(|(p, ev)| (p, ev.id)).collect();
            let paths: Vec<PathBuf> = items.iter().map(|(p, _)| p.clone()).collect();
            (ws, prompt, items, paths)
        };
        let sid = session::sanitize_session_id(session);
        {
            let _eg = self.events_lock.lock().unwrap();
            if self.is_steerable(&sid) {
                let batch = self.claim_next_batch(&sid, true);
                if !batch.is_empty() {
                    let (_, text, items, paths) = prep(batch);
                    let mut cg = ClaimGuard(self, paths);
                    if self.try_steer_with_acks(&sid, text, Vec::new(), items, None) { cg.1.clear(); return; }
                }
            }
            if !self.draining_events.lock().unwrap().insert(sid.clone()) { return; }
        }
        struct DrainGuard<'a>(&'a Shared, String);
        impl Drop for DrainGuard<'_> { fn drop(&mut self) { self.0.draining_events.lock().unwrap().remove(&self.1); } }
        let _dg = DrainGuard(self, sid.clone());

        loop {
            let pending = { let _eg = self.events_lock.lock().unwrap(); self.claim_next_batch(&sid, false) };
            if pending.is_empty() { break; }
            let (ws, prompt, items, paths) = prep(pending);
            let _cg = ClaimGuard(self, paths.clone());
            if !self.dispatch_proactive_say(&sid, prompt, ws, items, &err_label) || paths.iter().any(|p| p.exists()) { break; }
        }
    }

    pub fn resolve_pending_ask(&self, ask_id: &str, idx: usize, chat_id: Option<i64>, message_id: Option<i64>) -> std::result::Result<(String, String, String, i64, i64), String> {
        let mut map = self.pending_asks.lock().unwrap();
        map.retain(|_, v| v.expires_at > Instant::now());
        let Some(ask) = map.get(ask_id) else { return Err("Expired or already answered.".into()); };
        if chat_id.is_some_and(|c| c != ask.chat_id) || message_id.is_some_and(|m| ask.message_id > 0 && m != ask.message_id) { return Err("Callback does not match originating message.".into()); }
        let Some(choice) = ask.options.get(idx).cloned() else { return Err("Invalid choice.".into()); };
        let ask = map.remove(ask_id).unwrap();
        Ok((ask.session, ask.question, choice, ask.chat_id, ask.message_id))
    }

    pub(super) fn register_handoff(&self, mode: &str, name: Option<&str>, cdp: Option<&str>, ttl: Option<u64>, hook: Option<handoff::DoneHook>) -> Result<Value> {
        match self.handoff_hub.register(mode, name, cdp, ttl.unwrap_or(300), hook)? {
            Some((url, exp)) => Ok(json!({ "ready": true, "url": url, "mode": mode, "expires_in_s": exp })),
            None => Ok(json!({ "ready": false })),
        }
    }

    pub fn handoff_done_hook(self: &Arc<Self>, session: Option<&str>, mode: &str, name: Option<&str>) -> Option<handoff::DoneHook> {
        let sid = session.map(str::trim).filter(|s| !s.is_empty()).map(session::sanitize_session_id)?;
        let (ack, text) = match (mode, name) {
            ("secret", Some(n)) => ("Secret saved — resuming…", format!("[Handoff completed] User saved blind secret {}. Continue the task.", secrets::normalize_name(n).map_or_else(|_| secrets::env_var_name(n), |k| secrets::env_var_name(&k)))),
            _ => ("Handed back — resuming…", "[Handoff completed] User clicked 'Done — Hand Back' in the browser handoff. Inspect the current browser state and continue the task.".into()),
        };
        let (sh, src) = (self.clone(), format!("handoff-{mode}"));
        Some(Arc::new(move |_| {
            if let Some(ctx) = sh.resolve_telegram_send_ctx(&sid) {
                let _ = telegram::send_proactive_text_tracked(&ctx.api_base, &ctx.token, ctx.chat_id, ack, &mut |ids| sh.record_telegram_messages(&ctx, &sid, ids));
            }
            sh.wake_session(&sid, Event::new(Origin::Internal, src.clone(), text.clone(), Vec::new()), format!("Handoff resume ({sid})"));
        }))
    }

    pub fn wake_ask_answer(self: &Arc<Self>, session: &str, ask_id: &str, question: &str, choice: &str) {
        self.wake_session(session, Event::new(Origin::Internal, format!("handoff-ask:{ask_id}"), format!("[Decision answered (id={ask_id})] Question: {question}\nChoice: {choice}"), Vec::new()), format!("Decision ({ask_id})"));
    }

    pub(crate) fn start_ask(self: &Arc<Self>, session: &str, question: String, options: Vec<String>, ttl: Option<u64>) -> Result<Value> {
        anyhow::ensure!(!question.trim().is_empty() && !options.is_empty(), "ask requires a question and at least one option");
        let (sid, ttl_s, ask_id) = (session::sanitize_session_id(session), ttl.unwrap_or(300).clamp(30, 1800), format!("q-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]));
        if let Some(ctx) = self.resolve_telegram_send_ctx(&sid) {
            let msg_id = telegram::send_inline_keyboard(&ctx.api_base, &ctx.token, ctx.chat_id, &question, &ask_id, &options)?;
            if msg_id > 0 { self.record_telegram_messages(&ctx, &sid, &[msg_id]); }
            let mut map = self.pending_asks.lock().unwrap();
            map.retain(|_, v| v.expires_at > Instant::now());
            map.insert(ask_id.clone(), PendingAsk { session: sid, question, options, expires_at: Instant::now() + Duration::from_secs(ttl_s), chat_id: ctx.chat_id, message_id: msg_id });
            return Ok(json!({"id": ask_id, "status": "pending", "channel": "telegram", "expires_in_s": ttl_s}));
        }
        let (sh, sid2, q2, id2) = (self.clone(), sid.clone(), question.clone(), ask_id.clone());
        let hook: handoff::DoneHook = Arc::new(move |choice| sh.wake_ask_answer(&sid2, &id2, &q2, choice));
        match self.handoff_hub.register_ask(&question, options, ttl_s, Some(hook))? {
            Some((url, exp)) => Ok(json!({"id": ask_id, "status": "pending", "channel": "url", "url": url, "expires_in_s": exp})),
            None => Ok(json!({"id": ask_id, "status": "unavailable", "ready": false})),
        }
    }
}

/// Watches client TCP EOF (disconnect or half-close `Shutdown::Write`), checking `done` AFTER `read()` (D7)
/// and cancelling strictly via `(request_id, gen)` under `TurnRegistry` (D8).
pub(super) fn spawn_disconnect_watcher(stream: &TcpStream, shared: &Arc<Shared>, rid: String, gen: u64, cancel: Arc<AtomicBool>) -> Option<Arc<AtomicBool>> {
    let done = Arc::new(AtomicBool::new(false));
    if let Ok(mut probe) = stream.try_clone() {
        let (d, c, sh) = (done.clone(), cancel, shared.clone());
        thread::spawn(move || {
            let _ = probe.set_read_timeout(Some(Duration::from_millis(80)));
            let mut buf = [0u8; 1];
            while !d.load(Ordering::Acquire) {
                let r = probe.read(&mut buf);
                if d.load(Ordering::Acquire) { break; }
                let closed = matches!(r, Ok(0)) || matches!(r, Err(e) if !matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted));
                if closed { c.store(true, Ordering::Release); sh.turns.lock().unwrap().cancel_lease_gen(&rid, gen, false); break; }
            }
        });
    }
    Some(done)
}

#[derive(Default)]
pub(super) struct SayArgs {
    pub req: SayRequest,
    pub queued_gen: Option<u64>,
    pub external_cancel: Option<Arc<AtomicBool>>,
    pub ack_items: Vec<(PathBuf, String)>,
}

impl SayArgs {
    pub(super) fn from_req(req: SayRequest, queued_gen: Option<u64>, external_cancel: Option<Arc<AtomicBool>>) -> Self {
        Self { req, queued_gen, external_cancel, ack_items: Vec::new() }
    }
}

fn prepare_say_ctx(shared: &Shared, args: &mut SayArgs) -> (SessionPaths, String, Option<String>) {
    let paths = SessionPaths::from_root_with_workspace(&shared.state_dir, &args.req.session, args.req.workspace.take().map(PathBuf::from));
    let rid = args.req.request_id.take().unwrap_or_else(TurnRegistry::gen_rid);
    let clean_parent = args.req.parent_session.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(session::sanitize_session_id);
    (paths, rid, clean_parent)
}

pub(super) fn run_say_with_acks(shared: &Shared, mut args: SayArgs) -> Result<Value> {
    let (paths, rid, clean_parent) = prepare_say_ctx(shared, &mut args);
    let cancel = args.external_cancel.take().unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
    if clean_parent.as_deref().is_some_and(|p| shared.turns.lock().unwrap().is_session_cancelling(p)) { cancel.store(true, Ordering::Release); }
    let stopped = || Ok(serde_json::to_value(agent::TurnOutput { session: paths.session_id.clone(), reply: "Stopped.".into(), files: Vec::new(), meter: paths.load_meter(), cancelled: true, stopped_reason: Some("cancelled".into()) })?);
    let lock = shared.session_lock(&paths.session_id);
    let Some(_g) = try_lock_session(&lock, Some(&cancel), None) else { return stopped(); };
    if clean_parent.as_deref().is_some_and(|p| shared.turns.lock().unwrap().is_session_cancelling(p)) { cancel.store(true, Ordering::Release); }
    if cancel.load(Ordering::Acquire) { return stopped(); }
    let _turn_guard = Shared::register_turn(shared, rid.clone(), args.queued_gen, &paths.session_id, clean_parent.as_deref(), cancel.clone(), false)?;
    let val = run_say_registered(shared, &rid, &paths, args, clean_parent, cancel)?;
    let _ = write_json(&paths.last_turn_path(), &val, true);
    Ok(val)
}

fn run_say_registered(shared: &Shared, rid: &str, paths: &SessionPaths, args: SayArgs, clean_parent: Option<String>, cancel: Arc<AtomicBool>) -> Result<Value> {
    let _session_lock = crate::control::acquire_session_lock(paths, 2_000)?;
    if paths.workspace.starts_with(&paths.session_dir) { paths.ensure_dirs()?; }
    paths.check_workspace()?;
    let req = args.req;
    let mut opts = shared.options.clone();
    if let Some(cap) = req.max_rounds { opts.max_rounds = cap.clamp(1, agent::MAX_ALLOWED_ROUNDS); }
    if req.route.is_some() || req.route_mode.is_some() { opts.route_policy = crate::control::RoutePolicy::from_args(req.route.as_deref(), req.route_mode.as_deref()); }
    let effective_text = if clean_parent.is_some() { format!("[Subagent worker: return concise findings to your parent; leave shared global memory/skills to the parent unless explicitly asked.]\n{}", req.text) } else { req.text };
    let allow_steer = clean_parent.is_none() && !effective_text.starts_with("[Scheduled task:");
    let mut provider = shared.provider.clone();
    if let Some(m) = req.model.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        provider = provider.resolve_override_in(m, &shared.providers_dir, session::env_str)?;
    } else if allow_steer && opts.route_policy.is_active() {
        let (routed, dec) = opts.apply_selected_route(&provider, paths, &shared.providers_dir)?;
        provider = routed;
        if let Some(d) = dec { shared.log_event(&paths.session_id, &format!("route {:?}->{:?} ({:?}: {})", d.from, d.to, d.mode, d.reason)); }
    }
    let (client, sid) = (ModelClient::new(provider)?, paths.session_id.clone());
    // Reset only AFTER model/route validation succeeds (matching local mode).
    if req.fresh { paths.ensure_dirs()?; paths.reset()?; }
    opts.ack_items = args.ack_items;
    if allow_steer { opts.steer_queue = Some(shared.attach_steer_queue(&sid)); }
    let result = agent::run_turn(&client, paths, &opts, &effective_text, &req.images, &cancel, |ev| {
        shared.log_event(&sid, ev);
        shared.turns.lock().unwrap().record_event(rid, ev);
    });
    if allow_steer {
        let (_unconsumed, held_claims) = shared.detach_steer_queue_keeping_claims(&sid);
        let _cg = ClaimGuard(shared, held_claims);
    }
    Ok(serde_json::to_value(result?)?)
}

pub(super) fn spawn_detached_say(shared: &Arc<Shared>, mut args: SayArgs) -> Result<Value> {
    let (paths, rid, clean_parent) = prepare_say_ctx(shared, &mut args);
    let sid = paths.session_id.clone();
    anyhow::ensure!(clean_parent.as_deref() != Some(sid.as_str()), "cannot --detach into the current session '{sid}'; specify a distinct -s <worker>");
    let cancel = Arc::new(AtomicBool::new(false));
    let guard = Shared::register_turn(shared.clone(), rid.clone(), None, &sid, clean_parent.as_deref(), cancel.clone(), true)?;
    let (result_file, sh) = (paths.last_turn_path(), shared.clone());
    thread::spawn(move || {
        let lock = sh.session_lock(&paths.session_id);
        let _g = lock.lock().unwrap_or_else(|e| e.into_inner());
        let payload = run_say_registered(&sh, &rid, &paths, args, clean_parent, cancel)
            .unwrap_or_else(|e| json!({"session": paths.session_id, "error": format!("{e:#}"), "completed_at_ms": session::now_ms()}));
        let _ = write_json(&paths.last_turn_path(), &payload, true);
        drop(guard);
    });
    Ok(json!({"session": sid, "status": "running", "detached": true, "result_file": result_file}))
}
