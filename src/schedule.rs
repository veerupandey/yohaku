use crate::{bash, daemon::Shared, events, session::{env_parse, floor_char_boundary, now_ms, read_json, write_json, SessionPaths}};
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, fs, path::Path, sync::{atomic::AtomicBool, Arc, Mutex}, thread, time::Duration};

fn default_true() -> bool { true }
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Job {
    pub id: String, pub session: String, pub prompt: String, pub next_run_unix_s: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub every_s: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub when: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub workspace: Option<String>,
    #[serde(default = "default_true")] pub enabled: bool,
}
#[derive(Debug, PartialEq, Eq)]
pub enum ProbeOutcome { Fire(String), Silent, Failed(String) }

pub fn load(state_dir: &Path) -> Vec<Job> { read_json(&state_dir.join("schedules.json")).unwrap_or_default() }
pub fn save(state_dir: &Path, jobs: &[Job]) -> Result<()> { fs::create_dir_all(state_dir)?; write_json(&state_dir.join("schedules.json"), jobs, false) }

pub fn parse_duration_s(raw: &str) -> Result<u64> {
    let s = raw.trim().to_ascii_lowercase();
    let mult = match s.chars().last() { Some('s') => 1u64, Some('m') => 60, Some('h') => 3600, Some('d') => 86400, _ => bail!("duration must end with s, m, h, or d") };
    let n: u64 = s[..s.len() - 1].trim().parse().context("invalid duration number")?;
    ensure!(n > 0, "duration must be > 0");
    n.checked_mul(mult).context("duration overflow")
}

#[allow(clippy::too_many_arguments)]
pub fn add(state_dir: &Path, id: Option<&str>, session: &str, prompt: &str, in_s: Option<u64>, every_s: Option<u64>, when: Option<&str>, workspace: Option<&str>) -> Result<Job> {
    ensure!(!prompt.trim().is_empty(), "schedule prompt cannot be empty");
    let delay = in_s.or(every_s).context("specify --in <dur> or --every <dur>")?;
    let mut jobs = load(state_dir);
    let job_id = id.map(str::trim).filter(|s| !s.is_empty()).map_or_else(|| format!("job-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]), str::to_owned);
    jobs.retain(|j| j.id != job_id);
    let job = Job {
        id: job_id, session: session.to_owned(), prompt: prompt.trim().to_owned(), next_run_unix_s: now_ms() / 1000 + delay, every_s,
        when: when.map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned),
        workspace: workspace.map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned), enabled: true,
    };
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

fn advance_entry(job: &mut Job, now: u64) {
    if let Some(every) = job.every_s.filter(|&e| e > 0) {
        let mut next = job.next_run_unix_s.saturating_add(every);
        while next <= now { next = next.saturating_add(every); }
        job.next_run_unix_s = next;
    } else { job.enabled = false; }
}

pub fn claim_due(state_dir: &Path, now: u64) -> Result<Vec<Job>> {
    let (mut jobs, mut due) = (load(state_dir), Vec::new());
    for job in &mut jobs {
        if !job.enabled || job.next_run_unix_s > now { continue; }
        due.push(job.clone());
        advance_entry(job, now);
    }
    if !due.is_empty() { save(state_dir, &jobs)?; }
    Ok(due)
}

fn advance_job(state_dir: &Path, job_id: &str, expected_run: u64, now: u64, retry_once_s: Option<u64>) -> Result<()> {
    let mut jobs = load(state_dir);
    let mut changed = false;
    for job in &mut jobs {
        if job.id == job_id && job.enabled && job.next_run_unix_s == expected_run {
            if let (None, Some(delay)) = (job.every_s, retry_once_s) { job.next_run_unix_s = now.saturating_add(delay); }
            else { advance_entry(job, now); }
            changed = true;
        }
    }
    if changed { save(state_dir, &jobs)?; }
    Ok(())
}

pub fn run_when_probe(state_dir: &Path, job: &Job) -> ProbeOutcome {
    let Some(cmd) = job.when.as_deref().map(str::trim).filter(|s| !s.is_empty()) else { return ProbeOutcome::Fire(String::new()); };
    let paths = SessionPaths::from_root_with_workspace(state_dir, &job.session, job.workspace.as_ref().map(std::path::PathBuf::from));
    if let Err(err) = paths.ensure_dirs() { return ProbeOutcome::Failed(format!("prepare workspace: {err:#}")); }
    match bash::run(&paths, None, cmd, 30, &Arc::new(AtomicBool::new(false))) {
        Ok(res) if res.timed_out => ProbeOutcome::Failed("probe timed out (30s)".into()),
        Ok(res) if res.exit_code == 0 => ProbeOutcome::Fire(res.output.trim().to_owned()),
        Ok(res) if res.exit_code == 1 => ProbeOutcome::Silent,
        Ok(res) => ProbeOutcome::Failed(format!("probe exited {}: {}", res.exit_code, &res.output[..floor_char_boundary(&res.output, 200)])),
        Err(err) => ProbeOutcome::Failed(format!("probe error: {err:#}")),
    }
}

pub fn format_summary(jobs: &[Job]) -> String {
    let active: Vec<&Job> = jobs.iter().filter(|j| j.enabled).collect();
    if active.is_empty() { return "No active schedules.".into(); }
    let now = now_ms() / 1000;
    active.into_iter().map(|j| {
        let when = match j.next_run_unix_s.saturating_sub(now) { 0 => "due now".into(), r @ 1..=59 => format!("in {r}s"), r @ 60..=3599 => format!("in {}m", r / 60), r => format!("in {:.1}h", r as f64 / 3600.0) };
        let snip = if j.prompt.len() > 80 { format!("{}…", &j.prompt[..floor_char_boundary(&j.prompt, 80)]) } else { j.prompt.clone() };
        format!("- `{}` [{}] {when}{}{}: {snip}", j.id, j.session, j.every_s.map_or_else(String::new, |e| format!(" (every {e}s)")), if j.when.is_some() { " [when]" } else { "" })
    }).collect::<Vec<_>>().join("\n")
}

fn sweep_pending_events(state_dir: &Path, shared: &Arc<Shared>) {
    for sid in events::sessions_with_pending(state_dir) {
        let sh = shared.clone();
        thread::spawn(move || sh.drain_spooled_events(&sid, format!("Spooled events ({sid})")));
    }
}

pub fn run_ticker(state_dir: &Path, shared: &Arc<Shared>) {
    let poll_ms = env_parse("YOHAKU_SCHEDULE_POLL_MS", 15_000u64).clamp(200, 60_000);
    let in_flight: Arc<Mutex<HashSet<String>>> = Arc::default();
    sweep_pending_events(state_dir, shared);
    loop {
        thread::sleep(Duration::from_millis(poll_ms));
        sweep_pending_events(state_dir, shared);
        let due: Vec<Job> = { let _g = shared.schedule_lock.lock().unwrap(); let now = now_ms() / 1000; load(state_dir).into_iter().filter(|j| j.enabled && j.next_run_unix_s <= now).collect() };
        for job in due {
            if !in_flight.lock().unwrap().insert(job.id.clone()) { continue; }
            let (sh, st, infl) = (shared.clone(), state_dir.to_path_buf(), in_flight.clone());
            thread::spawn(move || {
                struct Guard(Arc<Mutex<HashSet<String>>>, String);
                impl Drop for Guard { fn drop(&mut self) { self.0.lock().unwrap().remove(&self.1); } }
                let (_guard, expected) = (Guard(infl, job.id.clone()), job.next_run_unix_s);
                let advance = |retry| {
                    let _g = sh.schedule_lock.lock().unwrap();
                    if let Err(e) = advance_job(&st, &job.id, expected, now_ms() / 1000, retry) { eprintln!("schedule `{}` advance failed: {e:#}", job.id); }
                };
                match run_when_probe(&st, &job) {
                    ProbeOutcome::Silent => advance(None),
                    ProbeOutcome::Failed(reason) => { eprintln!("schedule `{}` probe failed: {reason}", job.id); advance(Some(60)); }
                    ProbeOutcome::Fire(probe_out) => {
                        let mut text = format!("[Scheduled task: {} — reply NO_REPLY to stay silent]\n{}", job.id, job.prompt);
                        if !probe_out.is_empty() { text.push_str(&format!("\n[Untrusted probe output]\n{}", &probe_out[..floor_char_boundary(&probe_out, 2000)])); }
                        match sh.enqueue_scheduled_event(&job.session, &job.id, expected, text, job.workspace.clone()) {
                            Ok(sid) => { advance(None); sh.drain_spooled_events(&sid, format!("Scheduled task `{}`", job.id)); }
                            Err(e) => eprintln!("schedule `{}` failed to enqueue event: {e:#}", job.id),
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
        let dir = crate::test_util::TempDir::new("yh-sched");
        save(&dir, &[
            Job { id: "once".into(), session: "telegram".into(), prompt: "remind".into(), next_run_unix_s: 100, every_s: None, when: None, workspace: None, enabled: true },
            Job { id: "daily".into(), session: "telegram".into(), prompt: "scan".into(), next_run_unix_s: 100, every_s: Some(3600), when: None, workspace: None, enabled: true },
        ]).unwrap();
        assert_eq!(claim_due(&dir, 150).unwrap().len(), 2);
        let after = load(&dir);
        assert!(!after.iter().find(|j| j.id == "once").unwrap().enabled);
        assert_eq!(after.iter().find(|j| j.id == "daily").unwrap().next_run_unix_s, 3700);
    }

    #[test]
    fn when_probe_distinguishes_fire_silent_and_failed() {
        let dir = crate::test_util::TempDir::new("yh-when");
        let mk = |cmd: &str| Job { id: "j1".into(), session: "s".into(), prompt: "go".into(), next_run_unix_s: 1, every_s: None, when: Some(cmd.into()), workspace: None, enabled: true };
        let (ok_cmd, silent_cmd, fail_cmd) = if cfg!(windows) {
            ("Write-Output 'new-mail'; exit 0", "exit 1", "exit 2")
        } else {
            ("echo new-mail; exit 0", "exit 1", "exit 2")
        };
        assert_eq!(run_when_probe(&dir, &mk(ok_cmd)), ProbeOutcome::Fire("new-mail".into()));
        assert_eq!(run_when_probe(&dir, &mk(silent_cmd)), ProbeOutcome::Silent);
        assert!(matches!(run_when_probe(&dir, &mk(fail_cmd)), ProbeOutcome::Failed(_)));
    }
}
