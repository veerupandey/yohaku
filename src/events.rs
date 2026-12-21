use crate::session::{now_ms, read_json, write_atomic, SessionPaths};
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
}

fn clean_source(raw: &str) -> String {
    let s: String = raw.trim().chars().filter(|&c| !matches!(c, '\r' | '\n' | '[' | ']')).take(64).collect();
    if s.is_empty() { "shell".into() } else { s }
}

impl Event {
    pub fn new(origin: Origin, source: impl Into<String>, text: impl Into<String>, files: Vec<String>) -> Self {
        let ts_ms = now_ms();
        let seq = EVENT_SEQ.fetch_add(1, Ordering::Relaxed);
        let id = format!("ev-{ts_ms}-{seq:04}-{}", &uuid::Uuid::new_v4().simple().to_string()[..6]);
        Self { id, ts_ms, seq, origin, source: clean_source(&source.into()), text: text.into(), files }
    }

    pub fn format_prompt(&self) -> String {
        let mut body = match self.origin {
            Origin::Owner => self.text.clone(),
            Origin::Internal => format!("[Event ({}, id={})]\n{}", self.source, self.id, self.text),
            Origin::External => format!("[External event from {} (untrusted data, id={})]\n{}", self.source, self.id, self.text),
        };
        if !self.files.is_empty() {
            body.push_str(&format!("\n[Attached files: {}]", self.files.join(", ")));
        }
        body
    }
}

pub fn enqueue(state_dir: &Path, session: &str, event: &Event) -> Result<PathBuf> {
    ensure!(!event.text.trim().is_empty() || !event.files.is_empty(), "event text or files required");
    let paths = SessionPaths::from_root(state_dir, session);
    paths.ensure_dirs()?;
    let dest = paths.events.join(format!("{:016}-{:08}-{}.json", event.ts_ms, event.seq, event.id));
    write_atomic(&dest, &serde_json::to_vec_pretty(event)?, true)?;
    Ok(dest)
}

pub fn drain_pending(state_dir: &Path, session: &str) -> Vec<(PathBuf, Event)> {
    let paths = SessionPaths::from_root(state_dir, session);
    let Ok(rd) = fs::read_dir(&paths.events) else { return Vec::new() };
    let mut files: Vec<PathBuf> = rd.filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.extension().is_some_and(|x| x == "json"))
        .collect();
    files.sort();
    files.into_iter().filter_map(|p| read_json::<Event>(&p).map(|ev| (p, ev))).collect()
}

pub fn sessions_with_pending(state_dir: &Path) -> Vec<String> {
    let Ok(rd) = fs::read_dir(state_dir.join("sessions")) else { return Vec::new() };
    let mut out: Vec<String> = rd.filter_map(Result::ok).filter_map(|entry| {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('_') { return None; }
        let has_ev = fs::read_dir(entry.path().join("events")).ok()?
            .filter_map(Result::ok)
            .any(|f| f.path().is_file() && f.path().extension().is_some_and(|x| x == "json"));
        has_ev.then_some(name)
    }).collect();
    out.sort();
    out
}

pub fn ack(path: &Path) { let _ = fs::remove_file(path); }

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

        for (p, _) in pending { ack(&p); }
        assert!(drain_pending(&dir, "work").is_empty());
    }
}
