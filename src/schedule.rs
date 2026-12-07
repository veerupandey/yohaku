use crate::{
    daemon::{self, Request, Shared},
    session::now_ms,
    telegram,
};
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    thread,
    time::Duration,
};

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Job {
    pub id: String,
    pub session: String,
    pub prompt: String,
    pub next_run_unix_s: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub every_s: Option<u64>,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

pub fn path(state_dir: &Path) -> PathBuf {
    state_dir.join("schedules.json")
}

pub fn now_s() -> u64 {
    now_ms() / 1000
}

pub fn load(state_dir: &Path) -> Vec<Job> {
    fs::read_to_string(path(state_dir))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn save(state_dir: &Path, jobs: &[Job]) -> Result<()> {
    fs::create_dir_all(state_dir)?;
    let dest = path(state_dir);
    let tmp = dest.with_extension(format!("tmp.{}", uuid::Uuid::new_v4().simple()));
    fs::write(&tmp, serde_json::to_vec_pretty(jobs)?)?;
    fs::rename(&tmp, &dest)?;
    Ok(())
}

/// Parse human durations like `30s`, `15m`, `2h`, `1d`, `7d` into seconds.
pub fn parse_duration_s(raw: &str) -> Result<u64> {
    let s = raw.trim().to_ascii_lowercase();
    ensure!(!s.is_empty(), "empty duration");
    let (num_str, mult) = if let Some(n) = s.strip_suffix('s') {
        (n, 1u64)
    } else if let Some(n) = s.strip_suffix('m') {
        (n, 60)
    } else if let Some(n) = s.strip_suffix('h') {
        (n, 3600)
    } else if let Some(n) = s.strip_suffix('d') {
        (n, 86400)
    } else {
        bail!("duration must end with s, m, h, or d (e.g. 30m, 2h, 1d)");
    };
    let n: u64 = num_str.trim().parse().context("invalid duration number")?;
    ensure!(n > 0, "duration must be > 0");
    n.checked_mul(mult).context("duration overflow")
}

pub fn add(
    state_dir: &Path,
    id: Option<&str>,
    session: &str,
    prompt: &str,
    in_s: Option<u64>,
    every_s: Option<u64>,
) -> Result<Job> {
    ensure!(!prompt.trim().is_empty(), "schedule prompt cannot be empty");
    let delay = in_s.or(every_s).context("specify --in <dur> or --every <dur>")?;
    let mut jobs = load(state_dir);
    let job_id = id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("job-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]));
    jobs.retain(|j| j.id != job_id);
    let job = Job {
        id: job_id,
        session: session.to_owned(),
        prompt: prompt.trim().to_owned(),
        next_run_unix_s: now_s() + delay,
        every_s,
        enabled: true,
    };
    jobs.push(job.clone());
    save(state_dir, &jobs)?;
    Ok(job)
}

pub fn remove(state_dir: &Path, id: &str) -> Result<bool> {
    let mut jobs = load(state_dir);
    let before = jobs.len();
    jobs.retain(|j| j.id != id);
    if jobs.len() != before {
        save(state_dir, &jobs)?;
        Ok(true)
    } else {
        Ok(false)
    }
}

/// Atomically claim due jobs from `schedules.json` (advancing recurring jobs and
/// disabling one-shot jobs BEFORE execution so crashes never cause infinite replay).
pub fn claim_due(state_dir: &Path, now: u64) -> Result<Vec<Job>> {
    let mut jobs = load(state_dir);
    let mut due = Vec::new();
    let mut changed = false;

    for job in &mut jobs {
        if !job.enabled || job.next_run_unix_s > now {
            continue;
        }
        due.push(job.clone());
        if let Some(every) = job.every_s.filter(|&e| e > 0) {
            let mut next = job.next_run_unix_s.saturating_add(every);
            while next <= now {
                next = next.saturating_add(every);
            }
            job.next_run_unix_s = next;
        } else {
            job.enabled = false;
        }
        changed = true;
    }

    if changed {
        save(state_dir, &jobs)?;
    }
    Ok(due)
}

pub fn format_summary(jobs: &[Job]) -> String {
    let active: Vec<&Job> = jobs.iter().filter(|j| j.enabled).collect();
    if active.is_empty() {
        return "No active schedules.".into();
    }
    let now = now_s();
    active
        .into_iter()
        .map(|j| {
            let rem = j.next_run_unix_s.saturating_sub(now);
            let when = if rem == 0 {
                "due now".into()
            } else if rem < 60 {
                format!("in {rem}s")
            } else if rem < 3600 {
                format!("in {}m", rem / 60)
            } else {
                format!("in {:.1}h", rem as f64 / 3600.0)
            };
            let cadence = j
                .every_s
                .map(|e| format!(" (every {}s)", e))
                .unwrap_or_default();
            let snippet = if j.prompt.len() > 80 {
                format!("{}…", &j.prompt[..j.prompt.floor_char_boundary_compat(80)])
            } else {
                j.prompt.clone()
            };
            format!("- `{}` [{}] {when}{cadence}: {snippet}", j.id, j.session)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

trait StrFloor {
    fn floor_char_boundary_compat(&self, idx: usize) -> usize;
}

impl StrFloor for str {
    fn floor_char_boundary_compat(&self, mut idx: usize) -> usize {
        idx = idx.min(self.len());
        while idx > 0 && !self.is_char_boundary(idx) {
            idx -= 1;
        }
        idx
    }
}

/// Background ticker inside `yohaku serve` that fires due jobs and delivers results to Telegram.
pub fn run_ticker(state_dir: PathBuf, shared: Arc<Shared>) {
    let poll_ms: u64 = std::env::var("YOHAKU_SCHEDULE_POLL_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(15_000)
        .clamp(200, 60_000);

    loop {
        thread::sleep(Duration::from_millis(poll_ms));
        let due = match claim_due(&state_dir, now_s()) {
            Ok(list) => list,
            Err(err) => {
                eprintln!("schedule ticker error: {err:#}");
                continue;
            }
        };
        for job in due {
            let shared_ref = shared.clone();
            let state_ref = state_dir.clone();
            thread::spawn(move || {
                let text = format!("[Scheduled task: {}]\n{}", job.id, job.prompt);
                match daemon::dispatch(
                    Request::Say {
                        session: job.session.clone(),
                        text,
                        images: Vec::new(),
                    },
                    &shared_ref,
                ) {
                    Ok(res) => {
                        let reply = res["reply"].as_str().unwrap_or("").trim();
                        let files: Vec<String> = res["files"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect();
                        if let Some((api_base, token, chat_id)) =
                            shared_ref.resolve_telegram_chat(&job.session)
                        {
                            let _ = telegram::deliver_proactive(
                                &api_base,
                                &token,
                                chat_id,
                                reply,
                                &files,
                            );
                        }
                    }
                    Err(err) => {
                        eprintln!("scheduled job '{}' failed: {err:#}", job.id);
                        if let Some((api_base, token, chat_id)) =
                            shared_ref.resolve_telegram_chat(&job.session)
                        {
                            let _ = telegram::send_proactive_text(
                                &api_base,
                                &token,
                                chat_id,
                                &format!("Scheduled task `{}` error: {err:#}", job.id),
                            );
                        }
                        let _ = &state_ref;
                    }
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_durations_and_advances_due_jobs() {
        assert_eq!(parse_duration_s("30s").unwrap(), 30);
        assert_eq!(parse_duration_s("15m").unwrap(), 900);
        assert_eq!(parse_duration_s("2h").unwrap(), 7200);
        assert_eq!(parse_duration_s("1d").unwrap(), 86400);
        assert!(parse_duration_s("0m").is_err());

        let dir = std::env::temp_dir().join(format!("yh-sched-{}", uuid::Uuid::new_v4().simple()));
        save(
            &dir,
            &[
                Job {
                    id: "once".into(),
                    session: "telegram".into(),
                    prompt: "remind".into(),
                    next_run_unix_s: 100,
                    every_s: None,
                    enabled: true,
                },
                Job {
                    id: "daily".into(),
                    session: "telegram".into(),
                    prompt: "scan".into(),
                    next_run_unix_s: 100,
                    every_s: Some(3600),
                    enabled: true,
                },
            ],
        )
        .unwrap();

        let due = claim_due(&dir, 150).unwrap();
        assert_eq!(due.len(), 2);

        let after = load(&dir);
        let once = after.iter().find(|j| j.id == "once").unwrap();
        assert!(!once.enabled, "one-shot job should disable after firing");
        let daily = after.iter().find(|j| j.id == "daily").unwrap();
        assert!(daily.enabled);
        assert_eq!(daily.next_run_unix_s, 3700);
        let _ = fs::remove_dir_all(&dir);
    }
}
