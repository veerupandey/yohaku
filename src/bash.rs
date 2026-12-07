use crate::{
    chrome_cdp::ChromeEndpoints,
    secrets,
    session::{ceil_char_boundary, env_str, floor_char_boundary, SessionPaths},
};
use anyhow::{Context, Result};
use serde::Serialize;
use std::{
    fs,
    io::Read,
    process::{Command, Stdio},
    sync::{atomic::{AtomicBool, Ordering}, Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

#[cfg(unix)]
use std::os::unix::process::CommandExt;
#[cfg(windows)]
use std::os::windows::process::CommandExt;

const MAX_OUTPUT_BYTES: usize = 32 * 1024;

#[derive(Debug, Clone, Serialize)]
pub struct BashResult {
    pub exit_code: i32,
    pub timed_out: bool,
    pub cancelled: bool,
    pub duration_ms: u64,
    pub output: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated_log: Option<String>,
}

pub fn run(paths: &SessionPaths, chrome: Option<&ChromeEndpoints>, command: &str, timeout_s: u64, cancelled: &Arc<AtomicBool>) -> Result<BashResult> {
    let (timeout, start) = (Duration::from_secs(timeout_s.clamp(1, 3600)), Instant::now());
    let mut cmd = build_shell_command(command);
    cmd.current_dir(&paths.workspace)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("YOHAKU_SESSION", &paths.session_id)
        .env("YOHAKU_STATE_DIR", &paths.root)
        .env("YOHAKU_WORKSPACE", &paths.workspace)
        .env("YOHAKU_HISTORY", &paths.history)
        .env("YOHAKU_MEMORY", &paths.memory)
        .env("YOHAKU_GLOBAL_MEMORY", &paths.global_memory)
        .env("YOHAKU_SKILLS", &paths.skills_dir)
        .env("YOHAKU_SESSIONS", &paths.sessions_dir)
        .env("YOHAKU_SCHEDULES", paths.root.join("schedules.json"))
        .env("YOHAKU_INBOX", &paths.inbox)
        .env("YOHAKU_OUTBOX", &paths.outbox)
        .env("YOHAKU_CHROME_PROFILE", paths.root.join("chrome-profile"))
        .env_remove("TELEGRAM_BOT_TOKEN");

    let resolved_secrets = secrets::resolve_all(&paths.root);
    for (k, v) in &resolved_secrets { cmd.env(secrets::env_var_name(k), v); }
    if let Some(ep) = chrome {
        cmd.env("YOHAKU_CHROME_CDP_URL", &ep.ws_url).env("YOHAKU_CHROME_HTTP_URL", &ep.http_url);
    }
    if let Some(bin_dir) = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.to_path_buf())) {
        let mut paths: Vec<std::path::PathBuf> = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
        if !paths.iter().any(|p| p == &bin_dir) {
            paths.insert(0, bin_dir);
            if let Ok(joined) = std::env::join_paths(paths) { cmd.env("PATH", joined); }
        }
    }

    #[cfg(unix)]
    unsafe { cmd.pre_exec(|| { libc::setpgid(0, 0); Ok(()) }); }
    #[cfg(windows)]
    cmd.creation_flags(0x0000_0200);

    let mut child = cmd.spawn().context("spawn shell")?;
    let pid = child.id();
    let (out_buf, err_buf) = (Arc::new(Mutex::new(Vec::new())), Arc::new(Mutex::new(Vec::new())));
    let out_r = spawn_reader(child.stdout.take(), out_buf.clone());
    let err_r = spawn_reader(child.stderr.take(), err_buf.clone());

    let (mut timed_out, mut was_cancelled) = (false, false);
    let exit_code = loop {
        if let Some(st) = child.try_wait()? { break st.code().unwrap_or(-1); }
        if cancelled.load(Ordering::Relaxed) {
            was_cancelled = true;
            kill_tree(pid);
            let _ = child.wait();
            break -1;
        }
        if start.elapsed() >= timeout {
            timed_out = true;
            kill_tree(pid);
            let _ = child.wait();
            break -1;
        }
        thread::sleep(Duration::from_millis(if start.elapsed() < Duration::from_millis(50) { 2 } else { 15 }));
    };

    for h in [out_r, err_r].into_iter().flatten() {
        let t0 = Instant::now();
        while !h.is_finished() && t0.elapsed() < Duration::from_millis(300) {
            thread::sleep(Duration::from_millis(2));
        }
    }

    let stdout = String::from_utf8_lossy(&out_buf.lock().unwrap()).into_owned();
    let stderr = String::from_utf8_lossy(&err_buf.lock().unwrap()).into_owned();
    let combined = match (stdout.is_empty(), stderr.is_empty()) {
        (false, false) => format!("{stdout}\n[stderr]\n{stderr}"),
        (false, true) => stdout,
        (true, false) => format!("[stderr]\n{stderr}"),
        (true, true) => String::new(),
    };
    let combined = secrets::redact(&combined, &resolved_secrets);

    let (output, truncated_log) = if combined.len() > MAX_OUTPUT_BYTES {
        let log_path = paths.workspace.join(".yohaku-last-output.log");
        let _ = fs::write(&log_path, combined.as_bytes());
        let half = MAX_OUTPUT_BYTES / 2;
        let clipped = format!(
            "{}\n\n... [truncated {} bytes; full output saved at {}] ...\n\n{}",
            &combined[..floor_char_boundary(&combined, half)],
            combined.len() - MAX_OUTPUT_BYTES,
            log_path.display(),
            &combined[ceil_char_boundary(&combined, combined.len() - half)..]
        );
        (clipped, Some(log_path.display().to_string()))
    } else {
        (combined, None)
    };

    Ok(BashResult { exit_code, timed_out, cancelled: was_cancelled, duration_ms: start.elapsed().as_millis() as u64, output, truncated_log })
}

fn spawn_reader<R: Read + Send + 'static>(pipe: Option<R>, buf: Arc<Mutex<Vec<u8>>>) -> Option<thread::JoinHandle<()>> {
    pipe.map(|mut r| thread::spawn(move || {
        let mut chunk = [0u8; 4096];
        while let Ok(n) = r.read(&mut chunk) {
            if n == 0 { break; }
            if let Ok(mut g) = buf.lock() { g.extend_from_slice(&chunk[..n]); }
        }
    }))
}

fn build_shell_command(command: &str) -> Command {
    if let Some(custom) = env_str("YOHAKU_SHELL") {
        let mut c = Command::new(&custom);
        let l = custom.to_ascii_lowercase();
        if l.ends_with("pwsh") || l.ends_with("pwsh.exe") || l.ends_with("powershell") || l.ends_with("powershell.exe") {
            c.args(["-NoProfile", "-NonInteractive", "-Command", command]);
        } else {
            c.arg("-c").arg(command);
        }
        return c;
    }
    #[cfg(unix)]
    {
        let mut c = Command::new(if std::path::Path::new("/bin/bash").is_file() { "/bin/bash" } else { "/bin/sh" });
        c.arg("-c").arg(command);
        c
    }
    #[cfg(windows)]
    {
        let shell = if Command::new("pwsh").arg("-Version").stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok() { "pwsh" } else { "powershell.exe" };
        let mut c = Command::new(shell);
        c.args(["-NoProfile", "-NonInteractive", "-Command", command]);
        c
    }
}

fn kill_tree(pid: u32) {
    #[cfg(unix)]
    {
        let pgid = pid as libc::pid_t;
        unsafe { libc::kill(-pgid, libc::SIGTERM) };
        thread::sleep(Duration::from_millis(120));
        unsafe { libc::kill(-pgid, libc::SIGKILL) };
    }
    #[cfg(windows)]
    { let _ = Command::new("taskkill").args(["/PID", &pid.to_string(), "/T", "/F"]).stdout(Stdio::null()).stderr(Stdio::null()).status(); }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_bash_in_workspace_with_env() {
        let dir = std::env::temp_dir().join(format!("yh-bash-{}", uuid::Uuid::new_v4().simple()));
        let paths = SessionPaths::from_root(&dir, "test");
        paths.ensure_dirs().unwrap();
        let cmd = if cfg!(windows) { "Write-Output hello; Get-Location" } else { "echo hello && pwd" };
        let res = run(&paths, None, cmd, 10, &Arc::new(AtomicBool::new(false))).unwrap();
        assert_eq!(res.exit_code, 0);
        assert!(!res.timed_out && res.output.contains("hello"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn enforces_timeout() {
        let dir = std::env::temp_dir().join(format!("yh-bash-to-{}", uuid::Uuid::new_v4().simple()));
        let paths = SessionPaths::from_root(&dir, "test");
        paths.ensure_dirs().unwrap();
        let cmd = if cfg!(windows) { "Start-Sleep -Seconds 10" } else { "sleep 10" };
        assert!(run(&paths, None, cmd, 1, &Arc::new(AtomicBool::new(false))).unwrap().timed_out);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn injects_and_redacts_blind_secrets() {
        std::env::set_var("YOHAKU_SECRET_BACKEND", "file");
        let dir = std::env::temp_dir().join(format!("yh-bash-sec-{}", uuid::Uuid::new_v4().simple()));
        let paths = SessionPaths::from_root(&dir, "test");
        paths.ensure_dirs().unwrap();
        secrets::set(&dir, "workday_pass", "MyTopSecret#42").unwrap();
        let cmd = if cfg!(windows) {
            r#"if ($env:YOHAKU_SECRET_WORKDAY_PASS -ne 'MyTopSecret#42') { exit 1 }; Write-Output ("ok leaked=" + $env:YOHAKU_SECRET_WORKDAY_PASS)"#
        } else {
            r#"test "$YOHAKU_SECRET_WORKDAY_PASS" = "MyTopSecret#42" && echo "ok leaked=$YOHAKU_SECRET_WORKDAY_PASS""#
        };
        let res = run(&paths, None, cmd, 10, &Arc::new(AtomicBool::new(false))).unwrap();
        assert_eq!(res.exit_code, 0);
        assert!(res.output.contains("ok leaked=[REDACTED]") && !res.output.contains("MyTopSecret#42"));
        let _ = fs::remove_dir_all(&dir);
    }
}
