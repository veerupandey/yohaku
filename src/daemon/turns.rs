//! Single-Vec TurnRegistry: generation-fenced lease-scoped cancellation (D7/D8)
//! and zero-allocation live progress correlation.

use crate::session::{now_ms, read_json, sanitize_session_id};
use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::{path::Path, sync::{atomic::{AtomicBool, Ordering}, Arc}};

#[derive(Clone, Debug)]
pub struct Lease {
    pub gen: u64,
    pub rid: String,
    pub session: String,
    pub running: bool,
    pub cancel: Arc<AtomicBool>,
    pub parent_session: Option<String>,
    pub parent_rid: Option<String>,
    pub depth: usize,
    pub detached: bool,
    pub last_event: Option<String>,
    pub admitted_ms: u64,
    pub running_since_ms: u64,
}

#[derive(Default)]
pub struct TurnRegistry { leases: Vec<Lease>, next_gen: u64 }

impl TurnRegistry {
    pub fn gen_rid() -> String { format!("req-{}", &uuid::Uuid::new_v4().simple().to_string()[..12]) }

    #[allow(clippy::too_many_arguments)]
    fn push_lease(&mut self, rid: String, session: String, running: bool, cancel: Arc<AtomicBool>, parent_session: Option<String>, parent_rid: Option<String>, depth: usize, detached: bool) -> u64 {
        self.next_gen = self.next_gen.wrapping_add(1).max(1);
        let (gen, now) = (self.next_gen, now_ms());
        self.leases.push(Lease { gen, rid, session, running, cancel, parent_session, parent_rid, depth, detached, last_event: None, admitted_ms: now, running_since_ms: if running { now } else { 0 } });
        gen
    }

    pub fn admit_queued(&mut self, rid: String, session: &str, cancel: Arc<AtomicBool>, detached: bool) -> Result<u64> {
        if self.leases.iter().any(|l| l.rid == rid) { bail!("duplicate request_id '{rid}'"); }
        Ok(self.push_lease(rid, sanitize_session_id(session), false, cancel, None, None, 0, detached))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn activate(&mut self, rid: &str, expected_gen: Option<u64>, session: &str, parent: Option<&str>, cancel: Arc<AtomicBool>, max_depth: usize, max_children: usize, detached: bool) -> Result<u64> {
        let sid = sanitize_session_id(session);
        let clean_p = parent.map(str::trim).filter(|p| !p.is_empty()).map(sanitize_session_id).filter(|p| p != &sid);
        if self.leases.iter().any(|l| l.running && l.session == sid) { bail!("session '{sid}' is already running"); }
        if expected_gen.is_none() && self.leases.iter().any(|l| l.rid == rid) { bail!("duplicate request_id '{rid}'"); }

        let (mut parent_rid, mut depth) = (None, 0usize);
        if let Some(ref p_sid) = clean_p {
            if let Some(pl) = self.leases.iter().find(|l| l.running && l.session == *p_sid) {
                if pl.cancel.load(Ordering::Acquire) {
                    if detached { bail!("parent session is stopping"); }
                    cancel.store(true, Ordering::Release);
                }
                depth = pl.depth + 1;
                parent_rid = Some(pl.rid.clone());
            } else { depth = 1; }
            if depth > max_depth { bail!("Subagent recursion limit reached (max depth {max_depth}); execute directly in bash."); }
            if self.leases.iter().filter(|l| l.running && l.parent_session.as_deref() == Some(p_sid.as_str()) && l.session != sid).count() >= max_children {
                bail!("Active subagent limit ({max_children}) reached for parent '{p_sid}'.");
            }
        }
        if let Some(g) = expected_gen {
            let Some(l) = self.leases.iter_mut().find(|l| l.rid == rid && l.gen == g && !l.running) else { bail!("queued lease '{rid}' no longer active"); };
            l.running = true; l.cancel = cancel; l.parent_session = clean_p; l.parent_rid = parent_rid; l.depth = depth; l.detached = detached; l.running_since_ms = now_ms();
            Ok(g)
        } else {
            Ok(self.push_lease(rid.to_owned(), sid, true, cancel, clean_p, parent_rid, depth, detached))
        }
    }

    pub fn finish(&mut self, rid: &str, gen: u64) { self.leases.retain(|l| !(l.rid == rid && l.gen == gen)); }
    pub fn record_event(&mut self, rid: &str, ev: &str) { if let Some(l) = self.leases.iter_mut().find(|l| l.rid == rid) { l.last_event = Some(ev.to_owned()); } }
    pub fn active_sessions(&self) -> Vec<String> { let mut s: Vec<_> = self.leases.iter().filter(|l| l.running).map(|l| l.session.clone()).collect(); s.sort(); s }
    pub fn is_session_cancelling(&self, session: &str) -> bool { let sid = sanitize_session_id(session); self.leases.iter().any(|l| l.running && l.session == sid && l.cancel.load(Ordering::Acquire)) }

    /// Atomically cancels ONLY `rid` (and optional generation fence) and (if Running) its eligible descendants (fixes D7/D8).
    pub fn cancel_lease(&self, rid: &str, include_detached: bool) -> Vec<String> { self.cancel_lease_inner(rid, None, include_detached) }
    pub fn cancel_lease_gen(&self, rid: &str, expected_gen: u64, include_detached: bool) -> Vec<String> { self.cancel_lease_inner(rid, Some(expected_gen), include_detached) }

    fn cancel_lease_inner(&self, rid: &str, expected_gen: Option<u64>, include_detached: bool) -> Vec<String> {
        let Some(root) = self.leases.iter().find(|l| l.rid == rid && expected_gen.is_none_or(|g| l.gen == g)) else { return Vec::new(); };
        let (mut hit, mut i) = (vec![root], 0usize);
        if root.running {
            while i < hit.len() {
                let p = hit[i].rid.as_str();
                hit.extend(self.leases.iter().filter(|l| l.running && l.parent_rid.as_deref() == Some(p) && (include_detached || !l.detached)));
                i += 1;
            }
        }
        hit.into_iter().map(|l| { l.cancel.store(true, Ordering::Release); l.session.clone() }).collect()
    }

    pub fn cancel_session(&self, session: &str, include_detached: bool) -> Vec<String> {
        let sid = sanitize_session_id(session);
        self.leases.iter().find(|l| l.running && l.session == sid).map_or_else(Vec::new, |l| self.cancel_lease(&l.rid, include_detached))
    }

    /// Cancels all running AND queued leases (fixes C7 so queued turns cannot start after `/stop all` or shutdown).
    pub fn cancel_all(&self) -> Vec<String> {
        let mut out: Vec<_> = self.leases.iter().map(|l| { l.cancel.store(true, Ordering::Release); l.session.clone() }).collect();
        out.sort(); out.dedup(); out
    }

    pub fn snapshot(&self, rid: &str) -> Option<ProgressSnap> {
        let idx = self.leases.iter().position(|l| l.rid == rid)?;
        let l = &self.leases[idx];
        let ahead = self.leases[..idx].iter().filter(|o| o.session == l.session).count()
            + usize::from(!l.running && self.leases[idx + 1..].iter().any(|o| o.running && o.session == l.session));
        Some(ProgressSnap {
            session: l.session.clone(), running: l.running, cancelled: l.cancel.load(Ordering::Acquire),
            ahead, last_event: l.last_event.clone(), admitted_ms: l.admitted_ms, running_since_ms: l.running_since_ms,
        })
    }
}

pub struct ProgressSnap {
    pub session: String, pub running: bool, pub cancelled: bool, pub ahead: usize,
    pub last_event: Option<String>, pub admitted_ms: u64, pub running_since_ms: u64,
}

/// Builds `TurnProgress` JSON outside the registry mutex without cloning `Lease` or building full `SessionPaths`.
pub fn build_progress_json(snap: Option<ProgressSnap>, state_dir: &Path) -> Value {
    let Some(l) = snap else { return json!({"phase": "unknown"}); };
    let elapsed_ms = now_ms().saturating_sub(l.admitted_ms);
    if !l.running {
        return json!({"phase": if l.cancelled { "stopping" } else { "queued" }, "session": l.session, "ahead": l.ahead.max(1), "elapsed_ms": elapsed_ms, "cancelled": l.cancelled});
    }
    let ts = read_json::<Value>(&state_dir.join("sessions").join(&l.session).join("turn-state.json"))
        .filter(|v| v["updated_at_ms"].as_u64().is_some_and(|t| t >= l.running_since_ms));
    let count = |v: &Value| v.as_array().into_iter().flatten().filter(|x| x.is_string()).count();
    let (round, total, completed, in_flight) = ts.as_ref().map_or((None, None, None, None), |v| {
        let (calls, done, flt) = (count(&v["calls"]), count(&v["completed"]), count(&v["in_flight"]));
        let ok = calls > 0 && done <= calls && flt <= calls && done + flt <= calls;
        (v["round"].as_u64(), ok.then_some(calls), ok.then_some(done), ok.then_some(flt))
    });
    json!({"phase": if l.cancelled { "stopping" } else { "running" }, "session": l.session, "round": round, "total": total, "completed": completed, "in_flight": in_flight, "last_event": l.last_event, "elapsed_ms": elapsed_ms, "cancelled": l.cancelled})
}
