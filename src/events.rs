use crate::session::{floor_char_boundary, now_ms, read_json, sanitize_session_id, write_json, SessionPaths};
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use std::{fs, path::{Path, PathBuf}, sync::atomic::{AtomicU64, Ordering}};

static EVENT_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin { Owner, Internal, External }

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    pub id: String, pub ts_ms: u64, #[serde(default)] pub seq: u64,
    pub origin: Origin, pub source: String, pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")] pub files: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub workspace: Option<String>,
}

fn clean_source(raw: &str) -> String {
    let s: String = raw.trim().chars().filter(|&c| !matches!(c, '\r' | '\n' | '[' | ']')).take(64).collect();
    if s.is_empty() { "shell".into() } else { s }
}

impl Event {
    pub fn new(origin: Origin, source: impl Into<String>, text: impl Into<String>, files: Vec<String>) -> Self {
        let (ts_ms, seq) = (now_ms(), EVENT_SEQ.fetch_add(1, Ordering::Relaxed));
        let id = format!("ev-{ts_ms}-{seq:04}-{}", &uuid::Uuid::new_v4().simple().to_string()[..6]);
        Self { id, ts_ms, seq, origin, source: clean_source(&source.into()), text: text.into(), files, workspace: None }
    }

    pub fn new_scheduled(job_id: &str, generation: u64, occurrence_unix_s: u64, text: String, workspace: Option<String>) -> Self {
        let (ts_ms, seq) = (now_ms(), EVENT_SEQ.fetch_add(1, Ordering::Relaxed));
        let id = format!("sched-{}-{:016x}-g{generation}-{occurrence_unix_s}", sanitize_session_id(&job_id[..floor_char_boundary(job_id, 32)]), crate::memory::fnv1a_64(job_id.as_bytes()));
        Self { id, ts_ms, seq, origin: Origin::Internal, source: clean_source(&format!("schedule:{job_id}")), text, files: Vec::new(), workspace }
    }

    pub fn format_prompt(&self) -> String {
        let mut body = match self.origin {
            Origin::Owner => self.text.clone(),
            Origin::Internal if self.source.starts_with("schedule:") && self.text.starts_with("[Scheduled task:") => self.text.clone(),
            Origin::Internal => format!("[Event ({}, id={})]\n{}", self.source, self.id, self.text),
            Origin::External => format!("[External event from {} (untrusted data, id={})]\n{}", self.source, self.id, self.text),
        };
        if !self.files.is_empty() { body.push_str(&format!("\n[Attached files: {}]", self.files.join(", "))); }
        body
    }
}

pub fn enqueue(state_dir: &Path, session: &str, event: &Event) -> Result<PathBuf> {
    ensure!(!event.text.trim().is_empty() || !event.files.is_empty(), "event text or files required");
    let paths = SessionPaths::from_root(state_dir, session);
    paths.ensure_dirs()?;
    let dest = paths.events.join(if event.id.starts_with("sched-") { format!("{}.json", event.id) } else { format!("{:016}-{:08}-{}.json", event.ts_ms, event.seq, event.id) });
    write_json(&dest, event, true)?;
    Ok(dest)
}

fn is_json_file(p: &Path) -> bool { p.is_file() && p.extension().is_some_and(|x| x == "json") }
fn adopted_path(paths: &SessionPaths) -> PathBuf { paths.session_dir.join("adopted-events.json") }

pub fn drain_pending(state_dir: &Path, session: &str) -> Vec<(PathBuf, Event)> {
    let Ok(rd) = fs::read_dir(&SessionPaths::from_root(state_dir, session).events) else { return Vec::new() };
    let mut files: Vec<PathBuf> = rd.filter_map(Result::ok).map(|e| e.path()).filter(|p| is_json_file(p)).collect();
    files.sort();
    files.into_iter().filter_map(|p| read_json::<Event>(&p).map(|ev| (p, ev))).collect()
}

pub fn sessions_with_pending(state_dir: &Path) -> Vec<String> {
    let Ok(rd) = fs::read_dir(state_dir.join("sessions")) else { return Vec::new() };
    let mut out: Vec<String> = rd.filter_map(Result::ok).filter_map(|entry| {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == crate::memory::CONSOLIDATOR_SESSION { return None; }
        fs::read_dir(entry.path().join("events")).ok()?.filter_map(Result::ok).any(|f| is_json_file(&f.path())).then_some(name)
    }).collect();
    out.sort();
    out
}

pub fn ack(path: &Path) -> std::io::Result<()> {
    match fs::remove_file(path) { Ok(()) => Ok(()), Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()), Err(e) => Err(e) }
}

pub fn adopted_ids(state_dir: &Path, session: &str) -> Vec<String> {
    let paths = SessionPaths::from_root(state_dir, session);
    let mut ids: Vec<String> = read_json(&adopted_path(&paths)).unwrap_or_default();
    for msg in paths.load_history().into_iter().flatten() {
        for id in msg["event_ids"].as_array().into_iter().flatten().filter_map(serde_json::Value::as_str) {
            if !ids.iter().any(|x| x == id) { ids.push(id.to_owned()); }
        }
    }
    ids
}

pub fn record_adopted(state_dir: &Path, session: &str, new_ids: &[String]) -> Result<()> {
    if new_ids.is_empty() { return Ok(()); }
    let p = adopted_path(&SessionPaths::from_root(state_dir, session));
    let mut ids: Vec<String> = read_json(&p).unwrap_or_default();
    for id in new_ids { if !ids.iter().any(|x| x == id) { ids.push(id.clone()); } }
    if ids.len() > 256 { ids.drain(..ids.len() - 256); }
    write_json(&p, &ids, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::TempDir;

    #[test]
    fn spools_tags_and_drains_events_in_order() {
        let dir = TempDir::new("yh-ev");
        let e1 = Event::new(Origin::External, "ci\n[spoof]", "Build #42 failed", vec!["/tmp/build.log".into()]);
        let e2 = Event::new(Origin::Internal, "handoff-ask", "Choice: Version A", vec![]);
        let p1 = enqueue(&dir, "work", &e1).unwrap();
        let p2 = enqueue(&dir, "work", &e2).unwrap();
        assert!(p1.is_file() && p2.is_file());
        assert_eq!(sessions_with_pending(&dir), vec!["work"]);

        let pending = drain_pending(&dir, "work");
        assert_eq!(pending.len(), 2);
        assert_eq!(pending[0].1.source, "cispoof");
        assert!(pending[0].1.format_prompt().contains("untrusted data"));
        assert!(pending[0].1.format_prompt().contains("/tmp/build.log"));
        assert!(pending[1].1.format_prompt().contains("[Event (handoff-ask"));

        for (p, _) in pending { ack(&p).unwrap(); }
        assert!(drain_pending(&dir, "work").is_empty());

        // Distinct schedule IDs sanitizing to the same prefix & distinct generations must not collide on disk.
        let s1 = Event::new_scheduled("report.a", 1, 1700000000, "a".into(), None);
        let s2 = Event::new_scheduled("report_a", 1, 1700000000, "b".into(), None);
        let s3 = Event::new_scheduled("report.a", 2, 1700000000, "c".into(), None);
        assert_ne!(enqueue(&dir, "work", &s1).unwrap(), enqueue(&dir, "work", &s2).unwrap());
        assert_ne!(s1.id, s3.id);
        record_adopted(&dir, "work", std::slice::from_ref(&s1.id)).unwrap();
        assert!(adopted_ids(&dir, "work").contains(&s1.id));
    }
}
