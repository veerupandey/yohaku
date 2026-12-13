use crate::{
    chrome_cdp, daemon,
    model::ProviderConfig,
    secrets,
    session::{self, env_str, http_fast, write_atomic},
};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::{
    fs,
    io::{self, BufRead, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

pub fn run_setup(state_dir: &Path) -> Result<()> {
    let config_dir = session::default_config_dir();
    fs::create_dir_all(&config_dir)?;
    fs::create_dir_all(state_dir)?;
    println!("=== Yohaku Setup ===\n  1) OpenAI (Responses API)\n  2) Anthropic (Claude)\n  3) Google Gemini\n  4) OpenAI-compatible (vLLM, Ollama, OpenRouter)\n  5) OpenAI Codex (uses `codex login`)");
    let mut env_lines = Vec::new();
    match prompt_line("Provider [1/2/3/4/5] (default 1): ")?.as_str() {
        "2" => env_lines.extend([
            "YOHAKU_MODEL_PROTOCOL=anthropic_compat".into(),
            format!("ANTHROPIC_API_KEY={}", read_hidden("Anthropic API key: ")?),
            format!("ANTHROPIC_MODEL={}", prompt_required("Model name: ")?),
        ]),
        "3" => env_lines.extend([
            "YOHAKU_MODEL_PROTOCOL=gemini".into(),
            format!("GEMINI_API_KEY={}", read_hidden("Gemini API key: ")?),
            format!("GEMINI_MODEL={}", prompt_required("Model name: ")?),
        ]),
        "4" => {
            env_lines.extend([
                "YOHAKU_MODEL_PROTOCOL=openai_compat".into(),
                format!("OPENAI_BASE_URL={}", prompt_required("Base URL: ")?),
                format!("OPENAI_MODEL={}", prompt_required("Model name: ")?),
            ]);
            let k = read_hidden("API key (Enter to skip): ")?;
            if !k.is_empty() { env_lines.push(format!("OPENAI_API_KEY={k}")); }
        }
        "5" => {
            env_lines.extend([
                "YOHAKU_MODEL_PROTOCOL=codex".into(),
                format!("OPENAI_MODEL={}", prompt_required("Model name: ")?),
            ]);
            let codex_auth = env_str("CODEX_HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(env_str("HOME").or_else(|| env_str("USERPROFILE")).unwrap_or_default()).join(".codex")).join("auth.json");
            if !codex_auth.is_file() {
                println!("  Note: {} not found — run `codex login` before chatting.", codex_auth.display());
            }
        }
        _ => env_lines.extend([
            "YOHAKU_MODEL_PROTOCOL=openai_responses".into(),
            format!("OPENAI_API_KEY={}", read_hidden("OpenAI API key: ")?),
            format!("OPENAI_MODEL={}", prompt_required("Model name: ")?),
        ]),
    }
    let eff = prompt_line("Reasoning effort [low/medium/high/max] (Enter for default): ")?;
    if !eff.is_empty() && !eff.eq_ignore_ascii_case("default") {
        env_lines.push(format!("YOHAKU_REASONING_EFFORT={eff}"));
    }
    let tg = read_hidden("\nTelegram BotFather token (Enter to skip): ")?;
    if !tg.trim().is_empty() {
        env_lines.push(format!("TELEGRAM_BOT_TOKEN={}", tg.trim()));
        match verify_telegram_token(tg.trim()) {
            Ok(u) => println!("  Verified Telegram bot: @{u}"),
            Err(_) => println!("  Saved Telegram token (offline)."),
        }
    }
    let cfg = config_dir.join("config.env");
    write_atomic(&cfg, format!("{}\n", env_lines.join("\n")).as_bytes(), true)?;
    println!("Saved config to {}", cfg.display());
    if matches!(prompt_line("Open Yohaku's signed-in Chrome now? [y/N]: ")?.to_ascii_lowercase().as_str(), "y" | "yes") {
        if let Err(e) = chrome_cdp::launch_browser(state_dir, 9222, false, None) { eprintln!("Browser launch skipped: {e:#}"); }
    }
    if !matches!(prompt_line("Install & start background service? [Y/n]: ")?.to_ascii_lowercase().as_str(), "n" | "no") {
        service_cmd(state_dir, "install")?;
    }
    println!("Done! Run `yohaku` to chat, or `yohaku doctor` to verify.");
    Ok(())
}

pub fn run_doctor(state_dir: &Path) -> Result<()> {
    println!("Yohaku Doctor (v{})\n", env!("CARGO_PKG_VERSION"));
    let cfg = session::default_config_dir().join("config.env");
    status_line(cfg.is_file(), "Config file", &cfg.display().to_string());
    match ProviderConfig::from_env() {
        Ok(p) => status_line(true, "Model provider", &format!("{} ({:?})", p.model, p.protocol)),
        Err(e) => status_line(false, "Model provider", &format!("{e:#}")),
    }
    match daemon::call(state_dir, &json!({"action": "ping"})) {
        Ok(v) => status_line(true, "Background daemon", &format!("running (model: {})", v["model"].as_str().unwrap_or("?"))),
        Err(_) => status_line(false, "Background daemon", "not running (`yohaku serve` or `yohaku service install`)"),
    }
    match env_str("TELEGRAM_BOT_TOKEN") {
        Some(t) => match verify_telegram_token(t.trim()) {
            Ok(u) => status_line(true, "Telegram bot", &format!("@{u}")),
            Err(e) => status_line(false, "Telegram bot", &format!("error ({e:#})")),
        },
        None => status_line(false, "Telegram bot", "TELEGRAM_BOT_TOKEN not set"),
    }
    match chrome_cdp::discover(Some(state_dir), None, None) {
        Some(ep) => status_line(true, "Chrome CDP", &ep.ws_url),
        None => status_line(false, "Chrome CDP", "none active (`yohaku browser`)"),
    }
    let pw = if cfg!(windows) { &[["py", "-3"], ["python", "-c"], ["python3", "-c"]][..] } else { &[["python3", "-c"], ["python", "-c"]][..] }
        .iter().any(|c| if c[1] == "-3" { run_quiet("py", &["-3", "-c", "import playwright"]) } else { run_quiet(c[0], &["-c", "import playwright"]) });
    status_line(pw, "Python Playwright", if pw { "installed" } else { "not found" });
    let (ts, cf) = (run_quiet(if cfg!(windows) { "where" } else { "which" }, &["tailscale"]), run_quiet(if cfg!(windows) { "where" } else { "which" }, &["cloudflared"]));
    status_line(ts || cf, "Remote handoff", match (ts, cf) { (true, true) => "tailscale + cloudflared", (true, false) => "tailscale", (false, true) => "cloudflared", _ => "localhost only" });
    let skills = session::list_skills(state_dir);
    status_line(true, "Learned skills", &if skills.is_empty() { "0 yet".into() } else { format!("{} ({})", skills.len(), skills.join(", ")) });
    status_line(true, "Blind secrets", &format!("{} stored", secrets::list_names(state_dir).len()));
    Ok(())
}

pub fn service_cmd(state_dir: &Path, action: &str) -> Result<()> {
    let (exe, log_path) = (std::env::current_exe().context("locate yohaku")?, state_dir.join("yohaku.log"));
    if action == "status" && !cfg!(all(unix, not(target_os = "macos"))) {
        println!("{}", daemon::call(state_dir, &json!({"action": "ping"})).map(|v| format!("Running (model: {})", v["model"].as_str().unwrap_or("?"))).unwrap_or_else(|_| "Not running".into()));
        return Ok(());
    }
    if action == "logs" && !cfg!(all(unix, not(target_os = "macos"))) {
        let content = fs::read_to_string(&log_path).unwrap_or_default();
        let lines: Vec<&str> = content.lines().collect();
        for l in &lines[lines.len().saturating_sub(50)..] { println!("{l}"); }
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var("HOME").context("HOME not set")?;
        let plist = PathBuf::from(&home).join("Library/LaunchAgents/com.yohaku.agent.plist");
        let uid = String::from_utf8_lossy(&Command::new("id").arg("-u").output()?.stdout).trim().to_owned();
        let (domain, label, ps) = (format!("gui/{uid}"), format!("gui/{uid}/com.yohaku.agent"), plist.to_string_lossy().into_owned());
        match action {
            "install" => {
                fs::create_dir_all(plist.parent().unwrap())?;
                fs::create_dir_all(state_dir)?;
                let path = format!("{home}/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin:{}", std::env::var("PATH").unwrap_or_default()).replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
                fs::write(&plist, format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\"><dict><key>Label</key><string>com.yohaku.agent</string><key>ProgramArguments</key><array><string>{}</string><string>serve</string></array><key>EnvironmentVariables</key><dict><key>PATH</key><string>{path}</string><key>YOHAKU_STATE_DIR</key><string>{}</string></dict><key>RunAtLoad</key><true/><key>KeepAlive</key><true/><key>StandardOutPath</key><string>{}</string><key>StandardErrorPath</key><string>{}</string></dict></plist>\n", exe.display(), state_dir.display(), log_path.display(), log_path.display()))?;
                let _ = run_quiet("launchctl", &["bootout", &domain, &ps]);
                if !Command::new("launchctl").args(["bootstrap", &domain, &ps]).status()?.success() { bail!("launchctl bootstrap failed"); }
                println!("Installed & started macOS LaunchAgent: {}", plist.display());
            }
            "uninstall" => { let _ = run_quiet("launchctl", &["bootout", &domain, &ps]); let _ = fs::remove_file(&plist); println!("Uninstalled LaunchAgent."); }
            "start" => { if !run_quiet("launchctl", &["kickstart", "-k", &label]) && !Command::new("launchctl").args(["bootstrap", &domain, &ps]).status()?.success() { bail!("run `yohaku service install` first"); } println!("Started Yohaku service."); }
            "stop" => { let _ = run_quiet("launchctl", &["bootout", &domain, &ps]); println!("Stopped Yohaku service."); }
            other => bail!("Unknown action '{other}'. Use: install, uninstall, start, stop, status, logs"),
        }
        Ok(())
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let home = std::env::var("HOME").context("HOME not set")?;
        let unit = PathBuf::from(&home).join(".config/systemd/user/yohaku.service");
        match action {
            "install" => {
                fs::create_dir_all(unit.parent().unwrap())?;
                fs::write(&unit, format!("[Unit]\nDescription=Yohaku Autonomous Agent\nAfter=network-online.target\n\n[Service]\nExecStart={} serve\nEnvironment=PATH={home}/.local/bin:/usr/local/bin:/usr/bin:/bin\nEnvironment=YOHAKU_STATE_DIR={}\nRestart=always\nRestartSec=3\n\n[Install]\nWantedBy=default.target\n", exe.display(), state_dir.display()))?;
                let ok = run_quiet("systemctl", &["--user", "daemon-reload"]) && run_quiet("systemctl", &["--user", "enable", "--now", "yohaku.service"]);
                if ok {
                    println!("Installed & started systemd service: {}", unit.display());
                    let user = env_str("USER").unwrap_or_default();
                    if !user.is_empty() && !run_quiet("loginctl", &["enable-linger", &user]) {
                        println!("  Note: run `sudo loginctl enable-linger {user}` so Yohaku stays running after SSH logout.");
                    }
                } else {
                    println!("Wrote {}; run `yohaku serve` directly.", unit.display());
                }
            }
            "uninstall" => { let _ = run_quiet("systemctl", &["--user", "disable", "--now", "yohaku.service"]); let _ = fs::remove_file(&unit); let _ = run_quiet("systemctl", &["--user", "daemon-reload"]); println!("Uninstalled systemd service."); }
            "start" => { Command::new("systemctl").args(["--user", "restart", "yohaku.service"]).status()?; println!("Started Yohaku service."); }
            "stop" => { Command::new("systemctl").args(["--user", "stop", "yohaku.service"]).status()?; println!("Stopped Yohaku service."); }
            "status" => { Command::new("systemctl").args(["--user", "status", "--no-pager", "yohaku.service"]).status()?; }
            "logs" => { Command::new("journalctl").args(["--user", "-u", "yohaku.service", "-n", "50", "--no-pager"]).status()?; }
            other => bail!("Unknown action '{other}'. Use: install, uninstall, start, stop, status, logs"),
        }
        Ok(())
    }
    #[cfg(target_os = "windows")]
    {
        let script = state_dir.join("yohaku-service.ps1");
        let stop_win = || {
            let _ = run_quiet("schtasks", &["/End", "/TN", "Yohaku"]);
            if let Ok(info) = fs::read_to_string(daemon::daemon_info_path(state_dir)).and_then(|r| serde_json::from_str::<daemon::DaemonInfo>(&r).map_err(Into::into)) {
                let _ = run_quiet("taskkill", &["/PID", &info.pid.to_string(), "/T", "/F"]);
            }
        };
        match action {
            "install" => {
                fs::create_dir_all(state_dir)?;
                fs::write(&script, windows_service_script(&exe, state_dir, &log_path))?;
                let tr = format!("powershell.exe -NoProfile -WindowStyle Hidden -ExecutionPolicy Bypass -File \"{}\"", script.display());
                if !Command::new("schtasks").args(["/Create", "/F", "/SC", "ONLOGON", "/TN", "Yohaku", "/TR", &tr]).status()?.success() { bail!("schtasks /Create failed"); }
                stop_win();
                let _ = run_quiet("schtasks", &["/Run", "/TN", "Yohaku"]);
                println!("Installed & started Windows Scheduled Task 'Yohaku'.");
            }
            "uninstall" => { stop_win(); let _ = run_quiet("schtasks", &["/Delete", "/F", "/TN", "Yohaku"]); let _ = fs::remove_file(&script); println!("Removed Scheduled Task 'Yohaku'."); }
            "start" => { stop_win(); Command::new("schtasks").args(["/Run", "/TN", "Yohaku"]).status()?; println!("Started Yohaku service."); }
            "stop" => { stop_win(); println!("Stopped Yohaku service."); }
            other => bail!("Unknown action '{other}'. Use: install, uninstall, start, stop, status, logs"),
        }
        Ok(())
    }
}

pub fn read_hidden(prompt: &str) -> Result<String> {
    print!("{prompt}");
    io::stdout().flush()?;
    #[cfg(windows)]
    {
        let out = Command::new("powershell.exe").args(["-NoProfile", "-Command", "$s = Read-Host -AsSecureString; [Runtime.InteropServices.Marshal]::PtrToStringAuto([Runtime.InteropServices.Marshal]::SecureStringToBSTR($s))"]).output().context("read masked input")?;
        return Ok(String::from_utf8_lossy(&out.stdout).trim_end_matches(&['\r', '\n'][..]).to_owned());
    }
    #[cfg(not(windows))]
    {
        struct EchoGuard(Option<libc::termios>);
        impl Drop for EchoGuard { fn drop(&mut self) { if let Some(orig) = self.0 { unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &orig) }; } } }
        let guard = unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(libc::STDIN_FILENO, &mut t) == 0 {
                let orig = t;
                t.c_lflag &= !libc::ECHO;
                let _ = libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &t);
                EchoGuard(Some(orig))
            } else { EchoGuard(None) }
        };
        let mut input = String::new();
        let res = io::stdin().lock().read_line(&mut input);
        drop(guard);
        println!();
        res?;
        Ok(input.trim_end_matches(&['\r', '\n'][..]).to_owned())
    }
}

#[allow(dead_code)]
fn windows_service_script(exe: &Path, state_dir: &Path, log_path: &Path) -> String {
    let esc = |p: &Path| p.to_string_lossy().replace('\'', "''");
    format!("$ErrorActionPreference = 'Continue'\r\n$env:PATH = '{};' + $env:PATH\r\n$env:YOHAKU_STATE_DIR = '{}'\r\nwhile ($true) {{\r\n  & '{}' serve *>> '{}'\r\n  Start-Sleep -Seconds 3\r\n}}\r\n", exe.parent().map(esc).unwrap_or_default(), esc(state_dir), esc(exe), esc(log_path))
}

fn verify_telegram_token(token: &str) -> Result<String> {
    let data: Value = http_fast().get(format!("https://api.telegram.org/bot{token}/getMe")).send()?.json()?;
    if data["ok"].as_bool() != Some(true) { bail!("getMe failed"); }
    Ok(data["result"]["username"].as_str().unwrap_or("bot").to_owned())
}

fn prompt_line(label: &str) -> Result<String> {
    print!("{label}");
    io::stdout().flush()?;
    let mut s = String::new();
    io::stdin().lock().read_line(&mut s)?;
    Ok(s.trim().to_owned())
}

fn prompt_required(label: &str) -> Result<String> {
    loop {
        print!("{label}");
        io::stdout().flush()?;
        let mut s = String::new();
        if io::stdin().lock().read_line(&mut s)? == 0 {
            bail!("{} is required", label.trim_end_matches([':', ' ']));
        }
        let trimmed = s.trim();
        if !trimmed.is_empty() { return Ok(trimmed.to_owned()); }
    }
}

fn status_line(ok: bool, label: &str, detail: &str) { println!("  {} {label:<18} {detail}", if ok { "[OK]" } else { "[--]" }); }
fn run_quiet(bin: &str, args: &[&str]) -> bool { Command::new(bin).args(args).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success()) }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_escaped_windows_service_script() {
        let s = windows_service_script(Path::new(r"C:\Users\O'Brien\AppData\Local\yohaku\bin\yohaku.exe"), Path::new(r"C:\Users\O'Brien\AppData\Local\yohaku"), Path::new(r"C:\Users\O'Brien\AppData\Local\yohaku\yohaku.log"));
        assert!(s.contains("O''Brien") && s.contains("$env:YOHAKU_STATE_DIR") && s.contains("serve *>>") && s.contains("while ($true)"));
    }
}
