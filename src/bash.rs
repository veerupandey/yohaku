use crate::chrome_cdp::ChromeEndpoints;
use crate::secrets;
use crate::session::SessionPaths;
use anyhow::{Context, Result};
use serde::Serialize;
use std::{
    fs,
    io::Read,
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

#[cfg(unix)]
use std::os::unix::process::CommandExt;
#[cfg(windows)]
use std::os::windows::process::CommandExt;

const MAX_OUTPUT_BYTES: usize = 32 * 1024;
const POLL_MS: u64 = 25;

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

pub fn run(
    paths: &SessionPaths,
    chrome: Option<&ChromeEndpoints>,
    command: &str,
    timeout_s: u64,
    cancelled: &Arc<AtomicBool>,
) -> Result<BashResult> {
    let timeout = Duration::from_secs(timeout_s.clamp(1, 3600));
    let start = Instant::now();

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
    for (name, val) in &resolved_secrets {
        cmd.env(secrets::env_var_name(name), val);
    }

    if let Some(ep) = chrome {
        cmd.env("YOHAKU_CHROME_CDP_URL", &ep.ws_url)
            .env("YOHAKU_CHROME_HTTP_URL", &ep.http_url);
    }

    #[cfg(unix)]
    unsafe {
        cmd.pre_exec(|| {
            libc::setpgid(0, 0);
            Ok(())
        });
    }
    #[cfg(windows)]
    {
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP);
    }

    let mut child = cmd.spawn().context("spawn shell")?;
    let child_pid = child.id();

    let stdout_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
    let stderr_buf = Arc::new(Mutex::new(Vec::<u8>::new()));

    let out_reader = child.stdout.take().map(|mut pipe| {
        let buf = stdout_buf.clone();
        thread::spawn(move || {
            let mut chunk = [0u8; 4096];
            while let Ok(n) = pipe.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                if let Ok(mut guard) = buf.lock() {
                    guard.extend_from_slice(&chunk[..n]);
                }
            }
        })
    });

    let err_reader = child.stderr.take().map(|mut pipe| {
        let buf = stderr_buf.clone();
        thread::spawn(move || {
            let mut chunk = [0u8; 4096];
            while let Ok(n) = pipe.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                if let Ok(mut guard) = buf.lock() {
                    guard.extend_from_slice(&chunk[..n]);
                }
            }
        })
    });

    let mut timed_out = false;
    let mut was_cancelled = false;
    let exit_code = loop {
        if let Some(status) = child.try_wait()? {
            break status.code().unwrap_or(-1);
        }
        if cancelled.load(Ordering::Relaxed) {
            was_cancelled = true;
            kill_tree(child_pid);
            let _ = child.wait();
            break -1;
        }
        if start.elapsed() >= timeout {
            timed_out = true;
            kill_tree(child_pid);
            let _ = child.wait();
            break -1;
        }
        thread::sleep(Duration::from_millis(POLL_MS));
    };

    // Wait briefly for stdout/stderr readers to drain. If a backgrounded child
    // accidentally inherited stdout/stderr, don't hang forever.
    wait_reader(out_reader, Duration::from_millis(300));
    wait_reader(err_reader, Duration::from_millis(300));

    let stdout = stdout_buf
        .lock()
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default();
    let stderr = stderr_buf
        .lock()
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default();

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
        let head_len = MAX_OUTPUT_BYTES / 2;
        let tail_len = MAX_OUTPUT_BYTES / 2;
        let head_end = floor_char_boundary(&combined, head_len);
        let tail_start = ceil_char_boundary(&combined, combined.len() - tail_len);
        let clipped = format!(
            "{}\n\n... [truncated {} bytes; full output saved at {}] ...\n\n{}",
            &combined[..head_end],
            combined.len() - MAX_OUTPUT_BYTES,
            log_path.display(),
            &combined[tail_start..]
        );
        (clipped, Some(log_path.display().to_string()))
    } else {
        (combined, None)
    };

    Ok(BashResult {
        exit_code,
        timed_out,
        cancelled: was_cancelled,
        duration_ms: start.elapsed().as_millis() as u64,
        output,
        truncated_log,
    })
}

fn floor_char_boundary(s: &str, mut index: usize) -> usize {
    index = index.min(s.len());
    while index > 0 && !s.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn ceil_char_boundary(s: &str, mut index: usize) -> usize {
    index = index.min(s.len());
    while index < s.len() && !s.is_char_boundary(index) {
        index += 1;
    }
    index
}

fn build_shell_command(command: &str) -> Command {
    if let Ok(custom) = std::env::var("YOHAKU_SHELL") {
        if !custom.trim().is_empty() {
            let mut c = Command::new(custom);
            c.arg("-c").arg(command);
            return c;
        }
    }
    #[cfg(unix)]
    {
        let mut c = Command::new("/bin/bash");
        c.arg("-c").arg(command);
        c
    }
    #[cfg(windows)]
    {
        let shell = if Command::new("pwsh")
            .arg("-Version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok()
        {
            "pwsh"
        } else {
            "powershell.exe"
        };
        let mut c = Command::new(shell);
        c.args(["-NoProfile", "-NonInteractive", "-Command", command]);
        c
    }
}

fn kill_tree(pid: u32) {
    #[cfg(unix)]
    {
        let pgid = pid as libc::pid_t;
        unsafe {
            libc::kill(-pgid, libc::SIGTERM);
        }
        thread::sleep(Duration::from_millis(150));
        unsafe {
            libc::kill(-pgid, libc::SIGKILL);
        }
    }
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

fn wait_reader(handle: Option<thread::JoinHandle<()>>, max_wait: Duration) {
    let Some(handle) = handle else { return };
    let start = Instant::now();
    while !handle.is_finished() && start.elapsed() < max_wait {
        thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_bash_in_workspace_with_env() {
        let dir = std::env::temp_dir().join(format!("yh-bash-{}", uuid::Uuid::new_v4().simple()));
        let paths = SessionPaths::from_root(&dir, "test");
        paths.ensure_dirs().unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let cmd = if cfg!(windows) {
            "Write-Output hello; Get-Location"
        } else {
            "echo hello && pwd"
        };
        let res = run(&paths, None, cmd, 10, &cancel).unwrap();
        assert_eq!(res.exit_code, 0);
        assert!(!res.timed_out);
        assert!(res.output.contains("hello"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn enforces_timeout() {
        let dir = std::env::temp_dir().join(format!("yh-bash-to-{}", uuid::Uuid::new_v4().simple()));
        let paths = SessionPaths::from_root(&dir, "test");
        paths.ensure_dirs().unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let cmd = if cfg!(windows) {
            "Start-Sleep -Seconds 10"
        } else {
            "sleep 10"
        };
        let res = run(&paths, None, cmd, 1, &cancel).unwrap();
        assert!(res.timed_out);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn injects_and_redacts_blind_secrets() {
        std::env::set_var("YOHAKU_SECRET_BACKEND", "file");
        let dir = std::env::temp_dir().join(format!("yh-bash-sec-{}", uuid::Uuid::new_v4().simple()));
        let paths = SessionPaths::from_root(&dir, "test");
        paths.ensure_dirs().unwrap();
        secrets::set(&dir, "workday_pass", "MyTopSecret#42").unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let cmd = if cfg!(windows) {
            r#"if ($env:YOHAKU_SECRET_WORKDAY_PASS -ne 'MyTopSecret#42') { exit 1 }; Write-Output ("ok leaked=" + $env:YOHAKU_SECRET_WORKDAY_PASS)"#
        } else {
            r#"test "$YOHAKU_SECRET_WORKDAY_PASS" = "MyTopSecret#42" && echo "ok leaked=$YOHAKU_SECRET_WORKDAY_PASS""#
        };
        let res = run(&paths, None, cmd, 10, &cancel).unwrap();
        assert_eq!(res.exit_code, 0);
        assert!(res.output.contains("ok leaked=[REDACTED]"));
        assert!(!res.output.contains("MyTopSecret#42"));
        let _ = fs::remove_dir_all(&dir);
    }
}
