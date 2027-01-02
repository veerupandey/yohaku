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
    #[serde(default)] pub generation: u64,
}
#[derive(Debug, PartialEq, Eq)]
pub enum ProbeOutcome { Fire(String), Silent, Failed(String) }

fn lock_schedules(state_dir: &Path) -> Result<crate::control::SessionLockGuard> {
    crate::control::acquire_flock(&state_dir.join("schedules.lock"), 5_000, "timed out waiting for schedule lock")
}

pub fn load_checked(state_dir: &Path) -> Result<Vec<Job>> {
    let p = state_dir.join("schedules.json");
    match fs::read_to_string(&p) {
        Ok(raw) => serde_json::from_str(&raw).with_context(|| format!("corrupt schedule file {}; refusing to overwrite", p.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e).with_context(|| format!("read {}", p.display())),
    }
}

fn next_schedule_gen(state_dir: &Path, jobs: &[Job]) -> Result<u64> {
    let p = state_dir.join(".schedules.seq");
    let persisted: u64 = match fs::read_to_string(&p) {
        Ok(s) => s.trim().parse().with_context(|| format!("corrupt {}", p.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
        Err(e) => return Err(e).with_context(|| format!("read {}", p.display())),
    };
    let next = jobs.iter().map(|j| j.generation).max().unwrap_or(0).max(persisted).saturating_add(1);
    crate::session::write_atomic(&p, next.to_string().as_bytes(), true)?;
    Ok(next)
}

pub fn load(state_dir: &Path) -> Vec<Job> { read_json(&state_dir.join("schedules.json")).unwrap_or_default() }
pub fn save(state_dir: &Path, jobs: &[Job]) -> Result<()> { fs::create_dir_all(state_dir)?; write_json(&state_dir.join("schedules.json"), jobs, false) }

fn edit_jobs<T>(state_dir: &Path, f: impl FnOnce(&mut Vec<Job>) -> Result<(bool, T)>) -> Result<T> {
    let _g = lock_schedules(state_dir)?;
    let mut jobs = load_checked(state_dir)?;
    let (dirty, out) = f(&mut jobs)?;
    if dirty { save(state_dir, &jobs)?; }
    Ok(out)
}
fn matches_job(j: &Job, id: &str, run: u64, gen: u64) -> bool { j.id == id && j.enabled && j.next_run_unix_s == run && j.generation == gen }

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
    edit_jobs(state_dir, |jobs| {
        let job_id = id.map(str::trim).filter(|s| !s.is_empty()).map_or_else(|| format!("job-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]), str::to_owned);
        let generation = next_schedule_gen(state_dir, jobs)?;
        jobs.retain(|j| j.enabled && j.id != job_id);
        let job = Job {
            id: job_id, session: session.to_owned(), prompt: prompt.trim().to_owned(), next_run_unix_s: now_ms() / 1000 + delay, every_s,
            when: when.map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned),
            workspace: workspace.map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned), enabled: true, generation,
        };
        jobs.push(job.clone());
        Ok((true, job))
    })
}

pub fn remove(state_dir: &Path, id: &str) -> Result<bool> {
    edit_jobs(state_dir, |jobs| { let b = jobs.len(); jobs.retain(|j| j.id != id); Ok((jobs.len() != b, jobs.len() != b)) })
}

fn advance_entry(job: &mut Job, now: u64) {
    if let Some(every) = job.every_s.filter(|&e| e > 0) {
        let next = job.next_run_unix_s.saturating_add(every);
        job.next_run_unix_s = if next > now { next } else { now.saturating_add(every - (now - next) % every) };
    } else { job.enabled = false; }
}

#[cfg(test)]
pub fn claim_due(state_dir: &Path, now: u64) -> Result<Vec<Job>> {
    edit_jobs(state_dir, |jobs| {
        let mut due = Vec::new();
        for job in jobs.iter_mut() { if job.enabled && job.next_run_unix_s <= now { due.push(job.clone()); advance_entry(job, now); } }
        Ok((!due.is_empty(), due))
    })
}

/// Atomically revalidates job identity & generation under the schedule lock before enqueueing and advancing.
fn commit_fired_job(state_dir: &Path, job_id: &str, expected_run: u64, expected_gen: u64, now: u64, enqueue: impl FnOnce(&Job) -> Result<String>) -> Result<Option<String>> {
    edit_jobs(state_dir, |jobs| {
        let Some(idx) = jobs.iter().position(|j| matches_job(j, job_id, expected_run, expected_gen)) else { return Ok((false, None)); };
        let sid = enqueue(&jobs[idx])?;
        advance_entry(&mut jobs[idx], now);
        Ok((true, Some(sid)))
    })
}

fn advance_job(state_dir: &Path, job_id: &str, expected_run: u64, expected_gen: u64, now: u64, retry_once_s: Option<u64>) -> Result<()> {
    edit_jobs(state_dir, |jobs| {
        let mut changed = false;
        for job in jobs.iter_mut().filter(|j| matches_job(j, job_id, expected_run, expected_gen)) {
            if let (None, Some(delay)) = (job.every_s, retry_once_s) { job.next_run_unix_s = now.saturating_add(delay); } else { advance_entry(job, now); }
            changed = true;
        }
        Ok((changed, ()))
    })
}

pub fn run_when_probe(state_dir: &Path, job: &Job, chrome_cdp: Option<&str>, chrome_data_dir: Option<&Path>) -> ProbeOutcome {
    let Some(cmd) = job.when.as_deref().map(str::trim).filter(|s| !s.is_empty()) else { return ProbeOutcome::Fire(String::new()); };
    let paths = SessionPaths::from_root_with_workspace(state_dir, &job.session, job.workspace.as_ref().map(std::path::PathBuf::from));
    if let Err(err) = paths.ensure_dirs() { return ProbeOutcome::Failed(format!("prepare workspace: {err:#}")); }
    let chrome = crate::chrome_cdp::discover(Some(state_dir), chrome_cdp, chrome_data_dir);
    match bash::run(&paths, chrome.as_ref(), cmd, 120, &Arc::new(AtomicBool::new(false))) {
        Ok(res) if res.timed_out => ProbeOutcome::Failed("probe timed out (120s)".into()),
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
        let due: Vec<Job> = { let now = now_ms() / 1000; load(state_dir).into_iter().filter(|j| j.enabled && j.next_run_unix_s <= now).collect() };
        for job in due {
            if !in_flight.lock().unwrap().insert(job.id.clone()) { continue; }
            let (sh, st, infl) = (shared.clone(), state_dir.to_path_buf(), in_flight.clone());
            thread::spawn(move || {
                struct Guard(Arc<Mutex<HashSet<String>>>, String);
                impl Drop for Guard { fn drop(&mut self) { self.0.lock().unwrap().remove(&self.1); } }
                let (_guard, expected, expected_gen) = (Guard(infl, job.id.clone()), job.next_run_unix_s, job.generation);
                let advance = |retry| if let Err(e) = advance_job(&st, &job.id, expected, expected_gen, now_ms() / 1000, retry) { eprintln!("schedule `{}` advance failed: {e:#}", job.id); };
                match run_when_probe(&st, &job, sh.options.chrome_cdp.as_deref(), sh.options.chrome_data_dir.as_deref()) {
                    ProbeOutcome::Silent => advance(None),
                    ProbeOutcome::Failed(reason) => { eprintln!("schedule `{}` probe failed: {reason}", job.id); advance(Some(60)); }
                    ProbeOutcome::Fire(probe_out) => {
                        let mut text = format!("[Scheduled task: {} — reply NO_REPLY to stay silent]\n{}", job.id, job.prompt);
                        if !probe_out.is_empty() { text.push_str(&format!("\n[Untrusted probe output]\n{}", &probe_out[..floor_char_boundary(&probe_out, 8000)])); }
                        match commit_fired_job(&st, &job.id, expected, expected_gen, now_ms() / 1000, |live| sh.enqueue_scheduled_event(&live.session, &live.id, expected_gen, expected, text, live.workspace.clone())) {
                            Ok(Some(sid)) => sh.drain_spooled_events(&sid, format!("Scheduled task `{}`", job.id)),
                            Ok(None) => {}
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
            Job { id: "once".into(), session: "telegram".into(), prompt: "remind".into(), next_run_unix_s: 100, every_s: None, when: None, workspace: None, enabled: true, generation: 1 },
            Job { id: "daily".into(), session: "telegram".into(), prompt: "scan".into(), next_run_unix_s: 100, every_s: Some(3600), when: None, workspace: None, enabled: true, generation: 1 },
        ]).unwrap();
        assert_eq!(claim_due(&dir, 150).unwrap().len(), 2);
        let after = load(&dir);
        assert!(!after.iter().find(|j| j.id == "once").unwrap().enabled);
        assert_eq!(after.iter().find(|j| j.id == "daily").unwrap().next_run_unix_s, 3700);
        // Closed-form catch-up advances across large missed intervals in O(1), and add() prunes completed one-shots.
        let mut missed = Job { id: "fast".into(), session: "s".into(), prompt: "p".into(), next_run_unix_s: 100, every_s: Some(7), when: None, workspace: None, enabled: true, generation: 1 };
        advance_entry(&mut missed, 100 + 7 * 1_000_000 + 3);
        assert_eq!(missed.next_run_unix_s, 100 + 7 * 1_000_001);
        let _ = add(&dir, Some("keep"), "s", "p", Some(10), None, None, None).unwrap();
        assert!(!load(&dir).iter().any(|j| j.id == "once"), "disabled one-shot should be pruned on add");

        // Generation fence: replacing OR deleting+recreating a job allocates a strictly higher generation and fences stale workers!
        let j1 = add(&dir, Some("rep"), "s", "old", Some(10), None, None, None).unwrap();
        let j2 = add(&dir, Some("rep"), "s", "new", Some(10), None, None, None).unwrap();
        assert!(j2.generation > j1.generation);
        assert!(remove(&dir, "rep").unwrap());
        let j3 = add(&dir, Some("rep"), "s", "recreated", Some(10), None, None, None).unwrap();
        assert!(j3.generation > j2.generation, "recreated job must get strictly monotonic generation");
        let mut fired_stale = false;
        assert!(commit_fired_job(&dir, "rep", j1.next_run_unix_s, j1.generation, j1.next_run_unix_s + 5, |_| { fired_stale = true; Ok("s".into()) }).unwrap().is_none());
        assert!(!fired_stale, "replaced job must never deliver obsolete event");
        advance_job(&dir, "rep", j1.next_run_unix_s, j1.generation, j1.next_run_unix_s + 5, None).unwrap();
        assert!(load(&dir).iter().find(|j| j.id == "rep").unwrap().enabled);

        // Corrupt OR truncated empty schedule file must fail closed on both reads and mutations.
        fs::write(dir.join("schedules.json"), "   ").unwrap();
        assert!(load_checked(&dir).is_err() && add(&dir, Some("x"), "s", "p", Some(10), None, None, None).is_err());
        fs::write(dir.join("schedules.json"), "{corrupt").unwrap();
        assert!(load_checked(&dir).is_err() && add(&dir, Some("x"), "s", "p", Some(10), None, None, None).is_err());
        assert_eq!(fs::read_to_string(dir.join("schedules.json")).unwrap(), "{corrupt");
    }

    #[test]
    fn when_probe_distinguishes_fire_silent_and_failed() {
        let dir = crate::test_util::TempDir::new("yh-when");
        let mk = |cmd: &str| Job { id: "j1".into(), session: "s".into(), prompt: "go".into(), next_run_unix_s: 1, every_s: None, when: Some(cmd.into()), workspace: None, enabled: true, generation: 1 };
        let (ok_cmd, silent_cmd, fail_cmd) = if cfg!(windows) {
            ("Write-Output 'new-mail'; exit 0", "exit 1", "exit 2")
        } else {
            ("echo new-mail; exit 0", "exit 1", "exit 2")
        };
        assert_eq!(run_when_probe(&dir, &mk(ok_cmd), None, None), ProbeOutcome::Fire("new-mail".into()));
        assert_eq!(run_when_probe(&dir, &mk(silent_cmd), None, None), ProbeOutcome::Silent);
        assert!(matches!(run_when_probe(&dir, &mk(fail_cmd), None, None), ProbeOutcome::Failed(_)));

        let cdp_cmd = if cfg!(windows) {
            "Write-Output \"$env:YOHAKU_CHROME_CDP_URL|$env:YOHAKU_CHROME_HTTP_URL\"; exit 0"
        } else {
            "printf '%s|%s' \"$YOHAKU_CHROME_CDP_URL\" \"$YOHAKU_CHROME_HTTP_URL\""
        };
        assert_eq!(
            run_when_probe(&dir, &mk(cdp_cmd), Some("ws://127.0.0.1:9222/devtools/browser/test"), None),
            ProbeOutcome::Fire("ws://127.0.0.1:9222/devtools/browser/test|http://127.0.0.1:9222".into())
        );
    }
}
