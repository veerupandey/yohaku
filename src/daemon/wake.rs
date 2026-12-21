use super::{dispatch, PendingAsk, Request, Shared};
use crate::{
    agent,
    events::{self, Event, Origin},
    handoff,
    model::ModelClient,
    secrets,
    session::{self, write_atomic, SessionPaths},
    telegram,
};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::{
    io::{ErrorKind, Read}, net::TcpStream, path::PathBuf,
    sync::{atomic::{AtomicBool, Ordering}, mpsc, Arc},
    thread, time::{Duration, Instant},
};

impl Shared {
    pub fn deliver_proactive_result(&self, session: &str, tg: Option<(String, String, i64)>, res: Result<Value>, err_label: &str) {
        let target = tg.or_else(|| self.resolve_telegram_chat(session));
        match res {
            Ok(res) => if let Some((base, tok, cid)) = target {
                let _ = telegram::deliver_proactive(&base, &tok, cid, res["reply"].as_str().unwrap_or("").trim(), &session::str_array(&res["files"]));
            },
            Err(err) => {
                eprintln!("{err_label} failed: {err:#}");
                if let Some((base, tok, cid)) = target {
                    let _ = telegram::send_proactive_text(&base, &tok, cid, &format!("{err_label} error: {err:#}"));
                }
            }
        }
    }

    fn dispatch_proactive_say(self: &Arc<Self>, sid: &str, text: String, workspace: Option<String>, err_label: &str) -> bool {
        let tg = self.resolve_telegram_chat(sid);
        let model = self.telegram_model_override.lock().unwrap().clone();
        let stop_typing = tg.as_ref().map(|(base, tok, cid)| telegram::start_typing(base, tok, *cid));
        let req = Request::Say { session: sid.to_owned(), text, images: Vec::new(), parent_session: None, model, max_rounds: None, fresh: false, workspace, detach: false };
        let res = dispatch(req, self);
        if let Some(flag) = stop_typing { flag.store(true, Ordering::Relaxed); }
        let ok = res.is_ok();
        self.deliver_proactive_result(sid, tg, res, err_label);
        ok
    }

    pub fn run_scheduled_turn(self: &Arc<Self>, session: &str, text: String, workspace: Option<String>, err_label: String) {
        let sid = session::sanitize_session_id(session);
        self.dispatch_proactive_say(&sid, text, workspace, &err_label);
    }

    fn enqueue_event(&self, sid: &str, event: &Event) -> Result<()> {
        events::enqueue(&self.state_dir, sid, event)?;
        self.log_event(sid, &format!("event {} ({})", event.id, event.source));
        Ok(())
    }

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

    pub fn drain_spooled_events(self: &Arc<Self>, session: &str, err_label: String) {
        let sid = session::sanitize_session_id(session);
        {
            let _eg = self.events_lock.lock().unwrap();
            let pending = events::drain_pending(&self.state_dir, &sid);
            if pending.is_empty() { return; }
            if self.is_steerable(&sid) {
                let text = pending.iter().map(|(_, ev)| ev.format_prompt()).collect::<Vec<_>>().join("\n\n");
                if self.try_steer(&sid, text, Vec::new()) {
                    for (p, _) in pending { events::ack(&p); }
                    return;
                }
            }
            if !self.draining_events.lock().unwrap().insert(sid.clone()) { return; }
        }
        struct DrainGuard<'a>(&'a Shared, String);
        impl Drop for DrainGuard<'_> { fn drop(&mut self) { self.0.draining_events.lock().unwrap().remove(&self.1); } }
        let _dg = DrainGuard(self, sid.clone());

        loop {
            let pending = { let _eg = self.events_lock.lock().unwrap(); events::drain_pending(&self.state_dir, &sid) };
            if pending.is_empty() { break; }
            let prompt = pending.iter().map(|(_, ev)| ev.format_prompt()).collect::<Vec<_>>().join("\n\n");
            let paths_to_ack: Vec<PathBuf> = pending.into_iter().map(|(p, _)| p).collect();
            if self.dispatch_proactive_say(&sid, prompt, None, &err_label) {
                for p in paths_to_ack { events::ack(&p); }
            } else { break; }
        }
    }

    pub fn resolve_pending_ask(&self, ask_id: &str, idx: usize, chat_id: Option<i64>, message_id: Option<i64>) -> std::result::Result<(String, String, String, i64, i64), String> {
        let mut map = self.pending_asks.lock().unwrap();
        map.retain(|_, v| v.expires_at > Instant::now());
        let Some(ask) = map.get(ask_id) else { return Err("Expired or already answered.".into()); };
        if chat_id.is_some_and(|c| c != ask.chat_id) || message_id.is_some_and(|m| ask.message_id > 0 && m != ask.message_id) {
            return Err("Callback does not match originating message.".into());
        }
        let Some(choice) = ask.options.get(idx).cloned() else { return Err("Invalid choice.".into()); };
        let ask = map.remove(ask_id).unwrap();
        Ok((ask.session, ask.question, choice, ask.chat_id, ask.message_id))
    }

    pub(super) fn register_handoff(&self, mode: &str, name: Option<&str>, cdp: Option<&str>, ttl: Option<u64>, hook: Option<handoff::DoneHook>) -> Result<Value> {
        match self.handoff_hub.register(mode, name, cdp, ttl.unwrap_or(300), hook)? {
            Some((url, expires_in_s)) => Ok(json!({ "ready": true, "url": url, "mode": mode, "expires_in_s": expires_in_s })),
            None => Ok(json!({ "ready": false })),
        }
    }

    pub fn handoff_done_hook(self: &Arc<Self>, session: Option<&str>, mode: &str, name: Option<&str>) -> Option<handoff::DoneHook> {
        let sid = session.map(str::trim).filter(|s| !s.is_empty()).map(session::sanitize_session_id)?;
        let (ack, text) = match (mode, name) {
            ("secret", Some(n)) => {
                let var = secrets::normalize_name(n).map_or_else(|_| secrets::env_var_name(n), |k| secrets::env_var_name(&k));
                ("Secret saved — resuming…", format!("[Handoff completed] User saved blind secret {var}. Continue the task."))
            }
            _ => ("Handed back — resuming…", "[Handoff completed] User clicked 'Done — Hand Back' in the browser handoff. Inspect the current browser state and continue the task.".into()),
        };
        let (sh, src) = (self.clone(), format!("handoff-{mode}"));
        Some(Arc::new(move |_| {
            if let Some((base, tok, cid)) = sh.resolve_telegram_chat(&sid) { let _ = telegram::send_proactive_text(&base, &tok, cid, ack); }
            sh.wake_session(&sid, Event::new(Origin::Internal, src.clone(), text.clone(), Vec::new()), format!("Handoff resume ({sid})"));
        }))
    }

    pub(crate) fn start_ask(self: &Arc<Self>, session: &str, question: String, options: Vec<String>, ttl: Option<u64>) -> Result<Value> {
        anyhow::ensure!(!question.trim().is_empty() && !options.is_empty(), "ask requires a question and at least one option");
        let (sid, ttl_s, ask_id) = (session::sanitize_session_id(session), ttl.unwrap_or(300).clamp(30, 1800), format!("q-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]));
        if let Some((base, tok, cid)) = self.resolve_telegram_chat(&sid) {
            let msg_id = telegram::send_inline_keyboard(&base, &tok, cid, &question, &ask_id, &options)?;
            let mut map = self.pending_asks.lock().unwrap();
            map.retain(|_, v| v.expires_at > Instant::now());
            map.insert(ask_id.clone(), PendingAsk { session: sid, question, options, expires_at: Instant::now() + Duration::from_secs(ttl_s), chat_id: cid, message_id: msg_id });
            return Ok(json!({"id": ask_id, "status": "pending", "channel": "telegram", "expires_in_s": ttl_s}));
        }
        let (sh, sid2, q2, id2) = (self.clone(), sid.clone(), question.clone(), ask_id.clone());
        let hook: handoff::DoneHook = Arc::new(move |choice| {
            let ev = Event::new(Origin::Internal, format!("handoff-ask:{id2}"), format!("[Decision answered (id={id2})] Question: {q2}\nChoice: {choice}"), Vec::new());
            sh.wake_session(&sid2, ev, format!("Decision ({id2})"));
        });
        match self.handoff_hub.register_ask(&question, options, ttl_s, Some(hook))? {
            Some((url, exp)) => Ok(json!({"id": ask_id, "status": "pending", "channel": "url", "url": url, "expires_in_s": exp})),
            None => Ok(json!({"id": ask_id, "status": "unavailable", "ready": false})),
        }
    }
}

pub(super) fn spawn_disconnect_watcher(stream: &TcpStream, shared: &Arc<Shared>, session: &str) -> (Option<Arc<AtomicBool>>, Option<Arc<AtomicBool>>) {
    let (cancel, done) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
    if let Ok(mut probe) = stream.try_clone() {
        let (d, c, sh, sid) = (done.clone(), cancel.clone(), shared.clone(), session::sanitize_session_id(session));
        thread::spawn(move || {
            let _ = probe.set_read_timeout(Some(Duration::from_millis(120)));
            let mut buf = [0u8; 1];
            while !d.load(Ordering::Relaxed) {
                match probe.read(&mut buf) {
                    Ok(0) => { c.store(true, Ordering::Relaxed); sh.cancel_tree(&sid, false, false); break; }
                    Err(e) if !matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted) => {
                        c.store(true, Ordering::Relaxed); sh.cancel_tree(&sid, false, false); break;
                    }
                    _ => {}
                }
            }
        });
    }
    (Some(done), Some(cancel))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run_say(
    shared: &Shared, session: String, text: String, images: Vec<String>, parent_session: Option<String>,
    model_ov: Option<String>, max_rounds: Option<usize>, fresh: bool, workspace: Option<String>, external_cancel: Option<Arc<AtomicBool>>,
) -> Result<Value> {
    let paths = SessionPaths::from_root_with_workspace(&shared.state_dir, &session, workspace.map(PathBuf::from));
    let lock = shared.session_lock(&paths.session_id);
    let _g = lock.lock().unwrap();
    let cancel = external_cancel.unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
    let clean_parent = parent_session.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(session::sanitize_session_id);
    if clean_parent.as_deref().is_some_and(|p| shared.active_cancels.lock().unwrap().get(p).is_some_and(|f| f.load(Ordering::Relaxed))) { cancel.store(true, Ordering::Relaxed); }
    if cancel.load(Ordering::Relaxed) {
        let meter = paths.load_meter();
        return Ok(serde_json::to_value(agent::TurnOutput { session: paths.session_id, reply: "Stopped.".into(), files: Vec::new(), meter, cancelled: true, stopped_reason: Some("cancelled".into()) })?);
    }
    let _turn_guard = shared.register_turn(&paths.session_id, clean_parent.as_deref(), cancel.clone())?;
    let val = run_say_registered(shared, &paths, text, images, clean_parent, model_ov, max_rounds, fresh, cancel)?;
    let _ = write_atomic(&paths.last_turn_path(), &serde_json::to_vec_pretty(&val).unwrap_or_default(), true);
    Ok(val)
}

#[allow(clippy::too_many_arguments)]
fn run_say_registered(
    shared: &Shared, paths: &SessionPaths, text: String, images: Vec<String>, clean_parent: Option<String>,
    model_ov: Option<String>, max_rounds: Option<usize>, fresh: bool, cancel: Arc<AtomicBool>,
) -> Result<Value> {
    if fresh { paths.ensure_dirs()?; paths.reset()?; }
    let mut provider = shared.provider.clone();
    if let Some(m) = model_ov.as_deref().map(str::trim).filter(|s| !s.is_empty()) { provider = provider.resolve_override(m)?; }
    let mut opts = shared.options.clone();
    if let Some(cap) = max_rounds { opts.max_rounds = cap.clamp(1, 1000); }
    let effective_text = if clean_parent.is_some() {
        format!("[Subagent worker: complete your task directly in bash; do NOT spawn nested `yohaku chat` subagents, and do NOT modify `$YOHAKU_GLOBAL_MEMORY`, `$YOHAKU_MEMORY_DIR`, or `$YOHAKU_SKILLS`—return findings to your parent.]\n{text}")
    } else { text };
    let allow_steer = clean_parent.is_none() && !effective_text.starts_with("[Scheduled task:");
    let (client, sid) = (ModelClient::new(provider)?, paths.session_id.clone());
    if allow_steer { opts.steer_queue = Some(shared.attach_steer_queue(&sid)); }
    let mut result = agent::run_turn(&client, paths, &opts, &effective_text, &images, &cancel, |ev| shared.log_event(&sid, ev));
    if !allow_steer { return Ok(serde_json::to_value(result?)?); }
    let mut merged: Option<agent::TurnOutput> = None;
    loop {
        let (leftovers, stop) = (shared.detach_steer_queue(&sid), cancel.load(Ordering::Relaxed));
        match result {
            Ok(o) => {
                let cancelled = o.cancelled;
                match &mut merged {
                    Some(prev) => { prev.files.extend(o.files); prev.reply = o.reply; prev.meter = o.meter; prev.cancelled = cancelled; prev.stopped_reason = o.stopped_reason; }
                    None => merged = Some(o),
                }
                if leftovers.is_empty() || cancelled || stop { return Ok(serde_json::to_value(merged.unwrap())?); }
            }
            Err(err) if leftovers.is_empty() || stop => return Err(err),
            Err(_) => {}
        }
        let text = leftovers.iter().map(|m| m.text.as_str()).filter(|s| !s.is_empty()).collect::<Vec<_>>().join("\n\n");
        let imgs: Vec<String> = leftovers.into_iter().flat_map(|m| m.images).collect();
        opts.steer_queue = Some(shared.attach_steer_queue(&sid));
        result = agent::run_turn(&client, paths, &opts, &text, &imgs, &cancel, |ev| shared.log_event(&sid, ev));
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn spawn_detached_say(
    shared: &Arc<Shared>, session: String, text: String, images: Vec<String>, parent_session: Option<String>,
    model: Option<String>, max_rounds: Option<usize>, fresh: bool, workspace: Option<String>,
) -> Result<Value> {
    let paths = SessionPaths::from_root_with_workspace(&shared.state_dir, &session, workspace.map(PathBuf::from));
    let sid = paths.session_id.clone();
    let clean_parent = parent_session.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(session::sanitize_session_id);
    anyhow::ensure!(clean_parent.as_deref() != Some(sid.as_str()), "cannot --detach into the current session '{sid}'; specify a distinct -s <worker>");
    anyhow::ensure!(!shared.active_cancels.lock().unwrap().contains_key(&sid), "session '{sid}' is already running");
    if clean_parent.as_deref().is_some_and(|p| shared.active_cancels.lock().unwrap().get(p).is_some_and(|f| f.load(Ordering::Relaxed))) {
        bail!("parent session is stopping");
    }
    let (result_file, (tx, rx), sh) = (paths.last_turn_path(), mpsc::sync_channel::<Result<()>>(1), shared.clone());
    thread::spawn(move || {
        let cancel = Arc::new(AtomicBool::new(false));
        let guard = match sh.register_turn(&paths.session_id, clean_parent.as_deref(), cancel.clone()) {
            Ok(g) => { sh.detached_sessions.lock().unwrap().insert(paths.session_id.clone()); let _ = tx.send(Ok(())); g }
            Err(e) => { let _ = tx.send(Err(e)); return; }
        };
        let lock = sh.session_lock(&paths.session_id);
        let _g = lock.lock().unwrap();
        let res = run_say_registered(&sh, &paths, text, images, clean_parent, model, max_rounds, fresh, cancel);
        drop(guard);
        let payload = res.unwrap_or_else(|e| json!({"session": paths.session_id, "error": format!("{e:#}"), "completed_at_ms": session::now_ms()}));
        let _ = write_atomic(&paths.last_turn_path(), &serde_json::to_vec_pretty(&payload).unwrap_or_default(), true);
    });
    rx.recv().context("detached worker startup failed")??;
    Ok(json!({"session": sid, "status": "running", "detached": true, "result_file": result_file}))
}
