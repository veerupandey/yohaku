use super::{PendingAsk, Shared};
use crate::{agent, events::{self, Event, Origin}, handoff, model::ModelClient, secrets, session::{self, write_json, SessionPaths}, telegram};
use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::{io::{ErrorKind, Read}, net::TcpStream, path::PathBuf, sync::{atomic::{AtomicBool, Ordering}, Arc}, thread, time::{Duration, Instant}};

struct ClaimGuard<'a>(&'a Shared, Vec<PathBuf>);
impl Drop for ClaimGuard<'_> { fn drop(&mut self) { if !self.1.is_empty() { let mut c = self.0.claimed_events.lock().unwrap(); for p in &self.1 { c.remove(p); } } } }

impl Shared {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn reserve_turn_slot(&self, session: &str, parent: Option<&str>, flag: Arc<AtomicBool>, max_depth: usize, max_children: usize, detached: bool) -> Result<Option<String>> {
        let clean_parent = parent.filter(|p| *p != session).map(str::to_owned);
        let mut cancels = self.active_cancels.lock().unwrap();
        if cancels.contains_key(session) { bail!("session '{session}' is already running"); }
        if detached && clean_parent.as_deref().is_some_and(|p| cancels.get(p).is_some_and(|f| f.load(Ordering::Relaxed))) { bail!("parent session is stopping"); }
        let depth = if let Some(ref p) = clean_parent {
            let next = self.session_depths.lock().unwrap().get(p).copied().unwrap_or(0) + 1;
            if next > max_depth { bail!("Subagent recursion limit reached (max depth {max_depth}); execute directly in bash."); }
            let mut graph = self.child_sessions.lock().unwrap();
            let entry = graph.entry(p.clone()).or_default();
            if !entry.contains(session) && entry.len() >= max_children { bail!("Active subagent limit ({max_children}) reached for parent '{p}'."); }
            entry.insert(session.to_owned());
            next
        } else { 0 };
        self.session_depths.lock().unwrap().insert(session.to_owned(), depth);
        if detached { self.detached_sessions.lock().unwrap().insert(session.to_owned()); }
        cancels.insert(session.to_owned(), flag);
        Ok(clean_parent)
    }

    pub(super) fn unregister_turn(&self, session: &str, parent: Option<&str>, flag: &Arc<AtomicBool>) {
        let mut cancels = self.active_cancels.lock().unwrap();
        if !cancels.get(session).is_some_and(|cur| Arc::ptr_eq(cur, flag)) { return; }
        cancels.remove(session);
        self.session_depths.lock().unwrap().remove(session);
        if let Some(p) = parent {
            let mut g = self.child_sessions.lock().unwrap();
            if let Some(set) = g.get_mut(p) { set.remove(session); if set.is_empty() { g.remove(p); } }
        }
        self.detached_sessions.lock().unwrap().remove(session);
        self.steer_queues.lock().unwrap().remove(session);
        if let Some(paths) = self.steer_claims.lock().unwrap().remove(session) {
            let mut claimed = self.claimed_events.lock().unwrap();
            for p in paths { claimed.remove(&p); }
        }
    }

    pub fn deliver_proactive_result(&self, session: &str, tg: Option<(String, String, i64)>, res: Result<Value>, err_label: &str) {
        let target = tg.or_else(|| self.resolve_telegram_chat(session));
        match res {
            Ok(res) => if let Some((b, t, c)) = target { let _ = telegram::deliver_proactive(&b, &t, c, res["reply"].as_str().unwrap_or("").trim(), &session::str_array(&res["files"])); }
            Err(err) => { eprintln!("{err_label} failed: {err:#}"); if let Some((b, t, c)) = target { let _ = telegram::send_proactive_text(&b, &t, c, &format!("{err_label} error: {err:#}")); } }
        }
    }

    fn dispatch_proactive_say(self: &Arc<Self>, sid: &str, text: String, workspace: Option<String>, ack_items: Vec<(PathBuf, String)>, err_label: &str) -> bool {
        let tg = self.resolve_telegram_chat(sid);
        let (model, prof) = if self.is_telegram_session(sid) { self.telegram_model_override.lock().unwrap().clone() } else { (None, None) };
        if let Some(p) = prof.filter(|p| !crate::model::has_saved_profile(&self.providers_dir, p)) {
            self.deliver_proactive_result(sid, tg, Err(anyhow::anyhow!("Profile '{p}' was removed. Use /model default or /model <profile> to switch.")), err_label);
            return false;
        }
        let stop_typing = tg.as_ref().map(|(base, tok, cid)| telegram::start_typing(base, tok, *cid));
        let res = run_say_with_acks(self, sid.to_owned(), text, Vec::new(), None, model, None, false, workspace, None, None, None, None, ack_items);
        if let Some(flag) = stop_typing { flag.store(true, Ordering::Relaxed); }
        let ok = res.as_ref().is_ok_and(|v| v["cancelled"].as_bool() != Some(true));
        self.deliver_proactive_result(sid, tg, res, err_label);
        ok
    }

    pub fn enqueue_scheduled_event(self: &Arc<Self>, session: &str, job_id: &str, generation: u64, occurrence_unix_s: u64, text: String, workspace: Option<String>) -> Result<String> {
        let sid = session::sanitize_session_id(session);
        self.enqueue_event(&sid, &Event::new_scheduled(job_id, generation, occurrence_unix_s, text, workspace))?;
        Ok(sid)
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

    fn claim_next_batch(&self, sid: &str, steerable_only: bool) -> Vec<(PathBuf, Event)> {
        let mut claimed = self.claimed_events.lock().unwrap();
        claimed.retain(|p| p.exists());
        let adopted: std::collections::HashSet<String> = events::adopted_ids(&self.state_dir, sid).into_iter().collect();
        let all: Vec<_> = events::drain_pending(&self.state_dir, sid).into_iter().filter(|(p, ev)| {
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
        let sid = session::sanitize_session_id(session);
        {
            let _eg = self.events_lock.lock().unwrap();
            if self.is_steerable(&sid) {
                let batch = self.claim_next_batch(&sid, true);
                if !batch.is_empty() {
                    let text = batch.iter().map(|(_, ev)| ev.format_prompt()).collect::<Vec<_>>().join("\n\n");
                    let items: Vec<(PathBuf, String)> = batch.into_iter().map(|(p, ev)| (p, ev.id)).collect();
                    let mut cg = ClaimGuard(self, items.iter().map(|(p, _)| p.clone()).collect());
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
            let workspace = pending[0].1.workspace.clone();
            let prompt = pending.iter().map(|(_, ev)| ev.format_prompt()).collect::<Vec<_>>().join("\n\n");
            let ack_items: Vec<(PathBuf, String)> = pending.into_iter().map(|(p, ev)| (p, ev.id)).collect();
            let claim_paths: Vec<PathBuf> = ack_items.iter().map(|(p, _)| p.clone()).collect();
            let _cg = ClaimGuard(self, claim_paths.clone());
            if !self.dispatch_proactive_say(&sid, prompt, workspace, ack_items, &err_label) || claim_paths.iter().any(|p| p.exists()) { break; }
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
                    Err(e) if !matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted) => { c.store(true, Ordering::Relaxed); sh.cancel_tree(&sid, false, false); break; }
                    _ => {}
                }
            }
        });
    }
    (Some(done), Some(cancel))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run_say(shared: &Shared, session: String, text: String, images: Vec<String>, parent_session: Option<String>, model_ov: Option<String>, max_rounds: Option<usize>, fresh: bool, workspace: Option<String>, control: Option<String>, route: Option<String>, route_mode: Option<String>, external_cancel: Option<Arc<AtomicBool>>) -> Result<Value> {
    run_say_with_acks(shared, session, text, images, parent_session, model_ov, max_rounds, fresh, workspace, control, route, route_mode, external_cancel, Vec::new())
}

#[allow(clippy::too_many_arguments)]
fn run_say_with_acks(shared: &Shared, session: String, text: String, images: Vec<String>, parent_session: Option<String>, model_ov: Option<String>, max_rounds: Option<usize>, fresh: bool, workspace: Option<String>, control: Option<String>, route: Option<String>, route_mode: Option<String>, external_cancel: Option<Arc<AtomicBool>>, ack_items: Vec<(PathBuf, String)>) -> Result<Value> {
    let paths = SessionPaths::from_root_with_workspace(&shared.state_dir, &session, workspace.map(PathBuf::from));
    let lock = shared.session_lock(&paths.session_id);
    let _g = lock.lock().unwrap();
    let cancel = external_cancel.unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
    let clean_parent = parent_session.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(session::sanitize_session_id);
    if clean_parent.as_deref().is_some_and(|p| shared.active_cancels.lock().unwrap().get(p).is_some_and(|f| f.load(Ordering::Relaxed))) { cancel.store(true, Ordering::Relaxed); }
    if cancel.load(Ordering::Relaxed) {
        return Ok(serde_json::to_value(agent::TurnOutput { session: paths.session_id.clone(), reply: "Stopped.".into(), files: Vec::new(), meter: paths.load_meter(), cancelled: true, stopped_reason: Some("cancelled".into()) })?);
    }
    let _turn_guard = shared.register_turn(&paths.session_id, clean_parent.as_deref(), cancel.clone())?;
    let val = run_say_registered(shared, &paths, text, images, clean_parent, model_ov, max_rounds, fresh, control, route, route_mode, cancel, ack_items)?;
    let _ = write_json(&paths.last_turn_path(), &val, true);
    Ok(val)
}

#[allow(clippy::too_many_arguments)]
fn run_say_registered(shared: &Shared, paths: &SessionPaths, text: String, images: Vec<String>, clean_parent: Option<String>, model_ov: Option<String>, max_rounds: Option<usize>, fresh: bool, control: Option<String>, route: Option<String>, route_mode: Option<String>, cancel: Arc<AtomicBool>, initial_acks: Vec<(PathBuf, String)>) -> Result<Value> {
    let _session_lock = crate::control::acquire_session_lock(paths, 2_000)?;
    if fresh { paths.ensure_dirs()?; paths.reset()?; }
    let mut opts = shared.options.clone();
    if let Some(cap) = max_rounds { opts.max_rounds = cap.clamp(1, agent::MAX_ALLOWED_ROUNDS); }
    if control.is_some() { opts.control_mode = crate::control::parse_control_mode(control.as_deref()); }
    if route.is_some() || route_mode.is_some() { opts.route_policy = crate::control::RoutePolicy::from_args(route.as_deref(), route_mode.as_deref()); }
    let effective_text = if clean_parent.is_some() { format!("[Subagent worker: complete your task directly in bash; do NOT spawn nested `yohaku chat` subagents, and do NOT modify `$YOHAKU_GLOBAL_MEMORY`, `$YOHAKU_MEMORY_DIR`, or `$YOHAKU_SKILLS`—return findings to your parent.]\n{text}") } else { text };
    let allow_steer = clean_parent.is_none() && !effective_text.starts_with("[Scheduled task:");
    let mut provider = shared.provider.clone();
    if let Some(m) = model_ov.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        provider = provider.resolve_override_in(m, &shared.providers_dir, session::env_str)?;
    } else if allow_steer && opts.route_policy.is_active() {
        let sel = crate::control::select_turn_provider(&provider, paths, &shared.providers_dir, None, &opts.route_policy, opts.max_rounds);
        if let Some(reason) = sel.unavailable_reason { bail!("{reason}"); }
        provider = sel.provider;
        opts.active_tier = sel.active_tier;
        opts.active_spec = sel.active_spec;
        opts.profile_key = sel.profile_key;
        opts.failover_specs = sel.failover_specs;
        opts.admission_gen = sel.admission_gen;
        opts.providers_dir = Some(shared.providers_dir.clone());
        opts.provider_epoch_suffix = sel.provider_epoch_suffix;
        if let Some(d) = sel.decision { shared.log_event(&paths.session_id, &format!("route {:?}->{:?} ({:?}: {})", d.from, d.to, d.mode, d.reason)); }
    }
    let (client, sid) = (ModelClient::new(provider)?, paths.session_id.clone());
    opts.ack_items = initial_acks;
    if allow_steer { opts.steer_queue = Some(shared.attach_steer_queue(&sid)); }
    let result = agent::run_turn(&client, paths, &opts, &effective_text, &images, &cancel, |ev| shared.log_event(&sid, ev));
    if allow_steer {
        let (_unconsumed, held_claims) = shared.detach_steer_queue_keeping_claims(&sid);
        let _cg = ClaimGuard(shared, held_claims);
    }
    Ok(serde_json::to_value(result?)?)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn spawn_detached_say(shared: &Arc<Shared>, session: String, text: String, images: Vec<String>, parent_session: Option<String>, model: Option<String>, max_rounds: Option<usize>, fresh: bool, workspace: Option<String>, control: Option<String>, route: Option<String>, route_mode: Option<String>) -> Result<Value> {
    let paths = SessionPaths::from_root_with_workspace(&shared.state_dir, &session, workspace.map(PathBuf::from));
    let sid = paths.session_id.clone();
    let clean_parent = parent_session.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(session::sanitize_session_id);
    anyhow::ensure!(clean_parent.as_deref() != Some(sid.as_str()), "cannot --detach into the current session '{sid}'; specify a distinct -s <worker>");
    let cancel = Arc::new(AtomicBool::new(false));
    let guard = shared.register_detached_turn(&sid, clean_parent.as_deref(), cancel.clone())?;
    let (result_file, sh) = (paths.last_turn_path(), shared.clone());
    thread::spawn(move || {
        let lock = sh.session_lock(&paths.session_id);
        let _g = lock.lock().unwrap();
        let payload = run_say_registered(&sh, &paths, text, images, clean_parent, model, max_rounds, fresh, control, route, route_mode, cancel, Vec::new())
            .unwrap_or_else(|e| json!({"session": paths.session_id, "error": format!("{e:#}"), "completed_at_ms": session::now_ms()}));
        let _ = write_json(&paths.last_turn_path(), &payload, true);
        drop(guard);
    });
    Ok(json!({"session": sid, "status": "running", "detached": true, "result_file": result_file}))
}
