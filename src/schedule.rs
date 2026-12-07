use crate::{
    daemon::{self, Request, Shared},
    session::{floor_char_boundary, now_ms, write_atomic},
    telegram,
};
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{fs, path::{Path, PathBuf}, sync::Arc, thread, time::Duration};

fn default_true() -> bool { true }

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

pub fn load(state_dir: &Path) -> Vec<Job> {
    fs::read_to_string(state_dir.join("schedules.json")).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

pub fn save(state_dir: &Path, jobs: &[Job]) -> Result<()> {
    fs::create_dir_all(state_dir)?;
    write_atomic(&state_dir.join("schedules.json"), &serde_json::to_vec_pretty(jobs)?, false)
}

pub fn parse_duration_s(raw: &str) -> Result<u64> {
    let s = raw.trim().to_ascii_lowercase();
    let (num, mult) = match s.chars().last() {
        Some('s') => (&s[..s.len() - 1], 1u64),
        Some('m') => (&s[..s.len() - 1], 60),
        Some('h') => (&s[..s.len() - 1], 3600),
        Some('d') => (&s[..s.len() - 1], 86400),
        _ => bail!("duration must end with s, m, h, or d (e.g. 30m, 2h, 1d)"),
    };
    let n: u64 = num.trim().parse().context("invalid duration number")?;
    ensure!(n > 0, "duration must be > 0");
    n.checked_mul(mult).context("duration overflow")
}

pub fn add(state_dir: &Path, id: Option<&str>, session: &str, prompt: &str, in_s: Option<u64>, every_s: Option<u64>) -> Result<Job> {
    ensure!(!prompt.trim().is_empty(), "schedule prompt cannot be empty");
    let delay = in_s.or(every_s).context("specify --in <dur> or --every <dur>")?;
    let mut jobs = load(state_dir);
    let job_id = id.map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)
        .unwrap_or_else(|| format!("job-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]));
    jobs.retain(|j| j.id != job_id);
    let job = Job { id: job_id, session: session.to_owned(), prompt: prompt.trim().to_owned(), next_run_unix_s: now_ms() / 1000 + delay, every_s, enabled: true };
    jobs.push(job.clone());
    save(state_dir, &jobs)?;
    Ok(job)
}

pub fn remove(state_dir: &Path, id: &str) -> Result<bool> {
    let mut jobs = load(state_dir);
    let before = jobs.len();
    jobs.retain(|j| j.id != id);
    if jobs.len() != before { save(state_dir, &jobs)?; Ok(true) } else { Ok(false) }
}

pub fn claim_due(state_dir: &Path, now: u64) -> Result<Vec<Job>> {
    let mut jobs = load(state_dir);
    let mut due = Vec::new();
    for job in &mut jobs {
        if !job.enabled || job.next_run_unix_s > now { continue; }
        due.push(job.clone());
        if let Some(every) = job.every_s.filter(|&e| e > 0) {
            let mut next = job.next_run_unix_s.saturating_add(every);
            while next <= now { next = next.saturating_add(every); }
            job.next_run_unix_s = next;
        } else {
            job.enabled = false;
        }
    }
    if !due.is_empty() { save(state_dir, &jobs)?; }
    Ok(due)
}

pub fn format_summary(jobs: &[Job]) -> String {
    let active: Vec<&Job> = jobs.iter().filter(|j| j.enabled).collect();
    if active.is_empty() { return "No active schedules.".into(); }
    let now = now_ms() / 1000;
    active.into_iter().map(|j| {
        let when = match j.next_run_unix_s.saturating_sub(now) {
            0 => "due now".into(),
            r @ 1..=59 => format!("in {r}s"),
            r @ 60..=3599 => format!("in {}m", r / 60),
            r => format!("in {:.1}h", r as f64 / 3600.0),
        };
        let cadence = j.every_s.map(|e| format!(" (every {e}s)")).unwrap_or_default();
        let snippet = if j.prompt.len() > 80 { format!("{}…", &j.prompt[..floor_char_boundary(&j.prompt, 80)]) } else { j.prompt.clone() };
        format!("- `{}` [{}] {when}{cadence}: {snippet}", j.id, j.session)
    }).collect::<Vec<_>>().join("\n")
}

pub fn run_ticker(state_dir: PathBuf, shared: Arc<Shared>) {
    let poll_ms = std::env::var("YOHAKU_SCHEDULE_POLL_MS").ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(15_000).clamp(200, 60_000);
    loop {
        thread::sleep(Duration::from_millis(poll_ms));
        let Ok(due) = claim_due(&state_dir, now_ms() / 1000) else { continue };
        for job in due {
            let sh = shared.clone();
            thread::spawn(move || {
                let req = Request::Say {
                    session: job.session.clone(),
                    text: format!("[Scheduled task: {}]\n{}", job.id, job.prompt),
                    images: Vec::new(), parent_session: None, model: None, max_rounds: None, fresh: false,
                };
                match daemon::dispatch(req, &sh) {
                    Ok(res) => if let Some((base, tok, cid)) = sh.resolve_telegram_chat(&job.session) {
                        let files: Vec<String> = res["files"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect();
                        let _ = telegram::deliver_proactive(&base, &tok, cid, res["reply"].as_str().unwrap_or("").trim(), &files);
                    },
                    Err(err) => {
                        eprintln!("scheduled job '{}' failed: {err:#}", job.id);
                        if let Some((base, tok, cid)) = sh.resolve_telegram_chat(&job.session) {
                            let _ = telegram::send_proactive_text(&base, &tok, cid, &format!("Scheduled task `{}` error: {err:#}", job.id));
                        }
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
        assert_eq!((parse_duration_s("30s").unwrap(), parse_duration_s("15m").unwrap(), parse_duration_s("2h").unwrap(), parse_duration_s("1d").unwrap()), (30, 900, 7200, 86400));
        assert!(parse_duration_s("0m").is_err());
        let dir = std::env::temp_dir().join(format!("yh-sched-{}", uuid::Uuid::new_v4().simple()));
        save(&dir, &[
            Job { id: "once".into(), session: "telegram".into(), prompt: "remind".into(), next_run_unix_s: 100, every_s: None, enabled: true },
            Job { id: "daily".into(), session: "telegram".into(), prompt: "scan".into(), next_run_unix_s: 100, every_s: Some(3600), enabled: true },
        ]).unwrap();
        assert_eq!(claim_due(&dir, 150).unwrap().len(), 2);
        let after = load(&dir);
        assert!(!after.iter().find(|j| j.id == "once").unwrap().enabled);
        assert_eq!(after.iter().find(|j| j.id == "daily").unwrap().next_run_unix_s, 3700);
        let _ = fs::remove_dir_all(&dir);
    }
}
