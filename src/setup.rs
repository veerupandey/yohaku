use crate::{
    chrome_cdp, connect, daemon,
    model::ProviderConfig,
    secrets,
    session::{self, env_str, http_client, http_fast, write_atomic},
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

    println!("=== Yohaku Setup ===\n\nChoose your model provider:\n  1) OpenAI (Responses API)\n  2) Anthropic (Claude Messages API)\n  3) OpenAI-compatible (vLLM, Ollama, OpenRouter, etc.)");
    let mut env_lines = Vec::new();
    match prompt_line("Provider [1/2/3] (default 1): ")?.as_str() {
        "2" => {
            env_lines.extend(["YOHAKU_MODEL_PROTOCOL=anthropic_compat".into(), format!("ANTHROPIC_API_KEY={}", connect::read_hidden("Anthropic API key: ")?)]);
            let m = prompt_line("Model (Enter for claude-sonnet-4-6): ")?;
            if !m.is_empty() { env_lines.push(format!("ANTHROPIC_MODEL={m}")); }
        }
        "3" => {
            env_lines.extend(["YOHAKU_MODEL_PROTOCOL=openai_compat".into(), format!("OPENAI_BASE_URL={}", prompt_line("Base URL (e.g. http://127.0.0.1:8080/v1): ")?), format!("OPENAI_MODEL={}", prompt_line("Model name: ")?)]);
            let k = connect::read_hidden("API key (optional, Enter to skip): ")?;
            if !k.is_empty() { env_lines.push(format!("OPENAI_API_KEY={k}")); }
        }
        _ => {
            env_lines.extend(["YOHAKU_MODEL_PROTOCOL=openai_responses".into(), format!("OPENAI_API_KEY={}", connect::read_hidden("OpenAI API key: ")?)]);
            let m = prompt_line("Model (Enter for gpt-5.4): ")?;
            if !m.is_empty() { env_lines.push(format!("OPENAI_MODEL={m}")); }
        }
    }

    let tg = connect::read_hidden("\nTelegram BotFather token (optional, Enter to skip): ")?;
    if !tg.trim().is_empty() {
        env_lines.push(format!("TELEGRAM_BOT_TOKEN={}", tg.trim()));
        match verify_telegram_token(tg.trim()) {
            Ok(u) => println!("  Verified Telegram bot: @{u} (pairs on your first message)"),
            Err(_) => println!("  Saved Telegram token (could not verify online right now)."),
        }
    }

    let cfg = config_dir.join("config.env");
    write_atomic(&cfg, format!("{}\n", env_lines.join("\n")).as_bytes(), true)?;
    println!("\nSaved config to {}", cfg.display());

    if matches!(prompt_line("Open Yohaku's signed-in Chrome now? [y/N]: ")?.to_ascii_lowercase().as_str(), "y" | "yes") {
        if let Err(e) = connect::run(state_dir, "browser", 9222) { eprintln!("Browser launch skipped: {e:#}"); }
    }
    if !matches!(prompt_line("Install & start Yohaku as an always-on background service? [Y/n]: ")?.to_ascii_lowercase().as_str(), "n" | "no") {
        service_cmd(state_dir, "install")?;
    }
    println!("\nDone! Run `yohaku` to chat, or `yohaku doctor` to verify.");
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
        Err(_) => status_line(false, "Background daemon", "not running (run `yohaku serve` or `yohaku service install`)"),
    }
    match env_str("TELEGRAM_BOT_TOKEN") {
        Some(t) => match verify_telegram_token(t.trim()) {
            Ok(name) => status_line(true, "Telegram bot", &format!("@{name}")),
            Err(e) => status_line(false, "Telegram bot", &format!("token invalid/unreachable ({e:#})")),
        },
        None => status_line(false, "Telegram bot", "TELEGRAM_BOT_TOKEN not set"),
    }
    match chrome_cdp::discover(Some(state_dir), None, None) {
        Some(ep) => status_line(true, "Chrome CDP", &ep.ws_url),
        None => status_line(false, "Chrome CDP", "none active (run `yohaku browser`)"),
    }
    let pw = has_python_playwright();
    status_line(pw, "Python Playwright", if pw { "installed" } else { "not found (agent can use raw CDP)" });
    let (ts, cf) = (command_exists("tailscale"), command_exists("cloudflared"));
    status_line(ts || cf, "Remote handoff", match (ts, cf) { (true, true) => "tailscale + cloudflared", (true, false) => "tailscale", (false, true) => "cloudflared", _ => "localhost only" });
    let skills = session::list_skills(state_dir);
    status_line(true, "Learned skills", &if skills.is_empty() { "0 yet".into() } else { format!("{} ({})", skills.len(), skills.join(", ")) });
    status_line(true, "Blind secrets", &format!("{} stored", secrets::list_names(state_dir).len()));
    Ok(())
}

pub fn service_cmd(state_dir: &Path, action: &str) -> Result<()> {
    let (exe, log_path) = (std::env::current_exe().context("locate yohaku")?, state_dir.join("yohaku.log"));

    if action == "status" && !cfg!(all(unix, not(target_os = "macos"))) {
        match daemon::call(state_dir, &json!({"action": "ping"})) {
            Ok(v) => println!("Running (model: {})", v["model"].as_str().unwrap_or("?")),
            Err(_) => println!("Not running"),
        }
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
        let plist_path = PathBuf::from(&home).join("Library/LaunchAgents/com.yohaku.agent.plist");
        let uid = String::from_utf8_lossy(&Command::new("id").arg("-u").output()?.stdout).trim().to_owned();
        let (domain, label, plist_s) = (format!("gui/{uid}"), format!("gui/{uid}/com.yohaku.agent"), plist_path.to_string_lossy().into_owned());
        match action {
            "install" => {
                fs::create_dir_all(plist_path.parent().unwrap())?;
                fs::create_dir_all(state_dir)?;
                let path = format!("{home}/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin:{}", std::env::var("PATH").unwrap_or_default());
                let esc = path.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
                fs::write(&plist_path, format!(
                    "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\"><dict><key>Label</key><string>com.yohaku.agent</string><key>ProgramArguments</key><array><string>{}</string><string>serve</string></array><key>EnvironmentVariables</key><dict><key>PATH</key><string>{esc}</string><key>YOHAKU_STATE_DIR</key><string>{}</string></dict><key>RunAtLoad</key><true/><key>KeepAlive</key><true/><key>StandardOutPath</key><string>{}</string><key>StandardErrorPath</key><string>{}</string></dict></plist>\n",
                    exe.display(), state_dir.display(), log_path.display(), log_path.display()
                ))?;
                let _ = run_quiet("launchctl", &["bootout", &domain, &plist_s]);
                if !Command::new("launchctl").args(["bootstrap", &domain, &plist_s]).status()?.success() { bail!("launchctl bootstrap failed"); }
                println!("Installed & started macOS LaunchAgent: {}\nLogs: {}", plist_path.display(), log_path.display());
            }
            "uninstall" => { let _ = run_quiet("launchctl", &["bootout", &domain, &plist_s]); let _ = fs::remove_file(&plist_path); println!("Uninstalled macOS LaunchAgent."); }
            "start" => {
                if !run_quiet("launchctl", &["kickstart", "-k", &label]) && !Command::new("launchctl").args(["bootstrap", &domain, &plist_s]).status()?.success() {
                    bail!("failed to start macOS LaunchAgent (run `yohaku service install` first)");
                }
                println!("Started Yohaku service.");
            }
            "stop" => { let _ = run_quiet("launchctl", &["bootout", &domain, &plist_s]); println!("Stopped Yohaku service."); }
            other => bail!("Unknown service action '{other}'. Use: install, uninstall, start, stop, status, logs"),
        }
        Ok(())
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let home = std::env::var("HOME").context("HOME not set")?;
        let unit_path = PathBuf::from(&home).join(".config/systemd/user/yohaku.service");
        match action {
            "install" => {
                fs::create_dir_all(unit_path.parent().unwrap())?;
                let svc_path = format!("{home}/.local/bin:/usr/local/bin:/usr/bin:/bin");
                fs::write(&unit_path, format!("[Unit]\nDescription=Yohaku Autonomous Agent\nAfter=network-online.target\n\n[Service]\nExecStart={} serve\nEnvironment=PATH={svc_path}\nEnvironment=YOHAKU_STATE_DIR={}\nRestart=always\nRestartSec=3\n\n[Install]\nWantedBy=default.target\n", exe.display(), state_dir.display()))?;
                let reloaded = Command::new("systemctl").args(["--user", "daemon-reload"]).status().is_ok_and(|s| s.success());
                let enabled = reloaded && Command::new("systemctl").args(["--user", "enable", "--now", "yohaku.service"]).status().is_ok_and(|s| s.success());
                if enabled {
                    println!("Installed & started systemd user service: {}", unit_path.display());
                } else {
                    println!("Wrote systemd unit to {}, but `systemctl --user` is unavailable here.\nRun `yohaku serve` directly (or enable systemd user session / lingering).", unit_path.display());
                }
            }
            "uninstall" => { let _ = run_quiet("systemctl", &["--user", "disable", "--now", "yohaku.service"]); let _ = fs::remove_file(&unit_path); let _ = run_quiet("systemctl", &["--user", "daemon-reload"]); println!("Uninstalled systemd user service."); }
            "start" => { Command::new("systemctl").args(["--user", "restart", "yohaku.service"]).status()?; println!("Started Yohaku service."); }
            "stop" => { Command::new("systemctl").args(["--user", "stop", "yohaku.service"]).status()?; println!("Stopped Yohaku service."); }
            "status" => { Command::new("systemctl").args(["--user", "status", "--no-pager", "yohaku.service"]).status()?; }
            "logs" => { Command::new("journalctl").args(["--user", "-u", "yohaku.service", "-n", "50", "--no-pager"]).status()?; }
            other => bail!("Unknown service action '{other}'. Use: install, uninstall, start, stop, status, logs"),
        }
        Ok(())
    }

    #[cfg(target_os = "windows")]
    {
        let script = state_dir.join("yohaku-service.ps1");
        match action {
            "install" => {
                fs::create_dir_all(state_dir)?;
                fs::write(&script, windows_service_script(&exe, state_dir, &log_path))?;
                let tr = format!("powershell.exe -NoProfile -WindowStyle Hidden -ExecutionPolicy Bypass -File \"{}\"", script.display());
                if !Command::new("schtasks").args(["/Create", "/F", "/SC", "ONLOGON", "/TN", "Yohaku", "/TR", &tr]).status()?.success() { bail!("schtasks /Create failed"); }
                stop_windows_daemon(state_dir);
                let _ = run_quiet("schtasks", &["/Run", "/TN", "Yohaku"]);
                println!("Installed & started Windows Scheduled Task 'Yohaku'.\nLogs: {}", log_path.display());
            }
            "uninstall" => { let _ = run_quiet("schtasks", &["/End", "/TN", "Yohaku"]); stop_windows_daemon(state_dir); let _ = run_quiet("schtasks", &["/Delete", "/F", "/TN", "Yohaku"]); let _ = fs::remove_file(&script); println!("Removed Windows Scheduled Task 'Yohaku'."); }
            "start" => { let _ = run_quiet("schtasks", &["/End", "/TN", "Yohaku"]); stop_windows_daemon(state_dir); Command::new("schtasks").args(["/Run", "/TN", "Yohaku"]).status()?; println!("Started Yohaku service."); }
            "stop" => { let _ = run_quiet("schtasks", &["/End", "/TN", "Yohaku"]); stop_windows_daemon(state_dir); println!("Stopped Yohaku service."); }
            other => bail!("Unknown service action '{other}'. Use: install, uninstall, start, stop, status, logs"),
        }
        Ok(())
    }
}

pub fn run_upgrade(state_dir: &Path, check_only: bool) -> Result<()> {
    let (repo, current) = (env_str("YOHAKU_REPO").unwrap_or_else(|| "veerupandey/yohaku".into()), format!("v{}", env!("CARGO_PKG_VERSION")));
    let rel: Value = http_client().get(format!("https://api.github.com/repos/{repo}/releases/latest")).send()?.error_for_status().context("no GitHub Release found")?.json()?;
    let latest = rel["tag_name"].as_str().context("missing tag_name")?;
    println!("Current: {current}  |  Latest: {latest}");
    if semver_tuple(latest) <= semver_tuple(&current) { println!("Already up to date."); return Ok(()); }
    if check_only { println!("Upgrade available: run `yohaku upgrade` to install {latest}."); return Ok(()); }

    let (asset, is_zip) = release_asset_name_for(std::env::consts::OS, std::env::consts::ARCH)?;
    let base_url = format!("https://github.com/{repo}/releases/download/{latest}");
    let tmp = std::env::temp_dir().join(format!("yh-upg-{}", uuid::Uuid::new_v4().simple()));
    fs::create_dir_all(&tmp)?;
    let archive = tmp.join(&asset);
    fs::write(&archive, http_client().get(format!("{base_url}/{asset}")).send()?.error_for_status()?.bytes()?)?;

    if let Some(resp) = http_client().get(format!("{base_url}/{asset}.sha256")).send().ok().filter(|r| r.status().is_success()) {
        let expected = resp.text()?.split_whitespace().next().unwrap_or("").to_ascii_lowercase();
        let actual = sha256_file(&archive)?;
        if !expected.is_empty() && expected != actual { let _ = fs::remove_dir_all(&tmp); bail!("SHA-256 mismatch"); }
    }

    let ok = if is_zip {
        Command::new("powershell.exe").args(["-NoProfile", "-Command", "Expand-Archive -Path $env:YH_ARC -DestinationPath $env:YH_DST -Force"]).env("YH_ARC", &archive).env("YH_DST", &tmp).status()?.success()
    } else {
        Command::new("tar").args(["-xzf", &archive.to_string_lossy(), "-C", &tmp.to_string_lossy()]).status()?.success()
    };
    if !ok { bail!("failed to extract {asset}"); }

    let (new_bin, exe) = (tmp.join(if cfg!(windows) { "yohaku.exe" } else { "yohaku" }), std::env::current_exe()?);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let staged = exe.with_extension("new");
        fs::copy(&new_bin, &staged)?;
        fs::set_permissions(&staged, fs::Permissions::from_mode(0o755))?;
        fs::rename(&staged, &exe)?;
    }
    #[cfg(windows)]
    {
        let backup = exe.with_extension("old");
        let _ = fs::remove_file(&backup);
        fs::rename(&exe, &backup)?;
        fs::copy(&new_bin, &exe)?;
    }
    let _ = fs::remove_dir_all(&tmp);
    println!("Upgraded {} to {latest}.", exe.display());
    if daemon::call(state_dir, &json!({"action": "ping"})).is_ok() { let _ = service_cmd(state_dir, "start"); }
    Ok(())
}

fn semver_tuple(tag: &str) -> (u64, u64, u64) {
    let mut p = tag.trim_start_matches('v').split('.').map(|s| s.parse().unwrap_or(0));
    (p.next().unwrap_or(0), p.next().unwrap_or(0), p.next().unwrap_or(0))
}

fn release_asset_name_for(raw_os: &str, raw_arch: &str) -> Result<(String, bool)> {
    let os = match raw_os { "macos" => "macos", "linux" => "linux", "windows" => "windows", o => bail!("unsupported OS '{o}'") };
    let arch = match (os, raw_arch) { ("windows", "x86_64" | "aarch64") | (_, "x86_64") => "x86_64", (_, "aarch64") => "arm64", (_, a) => bail!("unsupported arch '{a}'") };
    Ok((format!("yohaku-{os}-{arch}.{}", if os == "windows" { "zip" } else { "tar.gz" }), os == "windows"))
}

fn has_python_playwright() -> bool {
    let list: &[&[&str]] = if cfg!(windows) {
        &[&["py", "-3", "-c", "import playwright"], &["python", "-c", "import playwright"], &["python3", "-c", "import playwright"]]
    } else {
        &[&["python3", "-c", "import playwright"], &["python", "-c", "import playwright"]]
    };
    list.iter().any(|c| run_quiet(c[0], &c[1..]))
}

#[allow(dead_code)]
fn windows_service_script(exe: &Path, state_dir: &Path, log_path: &Path) -> String {
    let esc = |p: &Path| p.to_string_lossy().replace('\'', "''");
    let bin_dir = exe.parent().map(esc).unwrap_or_default();
    format!("$ErrorActionPreference = 'Continue'\r\n$env:PATH = '{bin_dir};' + $env:PATH\r\n$env:YOHAKU_STATE_DIR = '{}'\r\nwhile ($true) {{\r\n  & '{}' serve *>> '{}'\r\n  Start-Sleep -Seconds 3\r\n}}\r\n", esc(state_dir), esc(exe), esc(log_path))
}

#[cfg(target_os = "windows")]
fn stop_windows_daemon(state_dir: &Path) {
    if let Ok(info) = fs::read_to_string(daemon::daemon_info_path(state_dir)).and_then(|r| serde_json::from_str::<daemon::DaemonInfo>(&r).map_err(Into::into)) {
        let _ = run_quiet("taskkill", &["/PID", &info.pid.to_string(), "/T", "/F"]);
    }
}

fn sha256_file(path: &Path) -> Result<String> {
    #[cfg(windows)]
    let out = Command::new("powershell.exe").args(["-NoProfile", "-Command", "(Get-FileHash -Algorithm SHA256 -LiteralPath $env:YH_F).Hash.ToLower()"]).env("YH_F", path).output()?;
    #[cfg(not(windows))]
    let out = if command_exists("sha256sum") { Command::new("sha256sum").arg(path).output()? } else { Command::new("shasum").args(["-a", "256"]).arg(path).output()? };
    if !out.status.success() { bail!("failed to compute SHA-256"); }
    Ok(String::from_utf8_lossy(&out.stdout).split_whitespace().next().unwrap_or("").to_ascii_lowercase())
}

fn verify_telegram_token(token: &str) -> Result<String> {
    let data: Value = http_fast().get(format!("https://api.telegram.org/bot{token}/getMe")).send()?.json()?;
    if data["ok"].as_bool() != Some(true) { bail!("getMe returned not ok"); }
    Ok(data["result"]["username"].as_str().unwrap_or("bot").to_owned())
}

fn prompt_line(label: &str) -> Result<String> {
    print!("{label}");
    io::stdout().flush()?;
    let mut s = String::new();
    io::stdin().lock().read_line(&mut s)?;
    Ok(s.trim().to_owned())
}

fn status_line(ok: bool, label: &str, detail: &str) { println!("  {} {label:<18} {detail}", if ok { "[OK]" } else { "[--]" }); }
fn command_exists(name: &str) -> bool { run_quiet(if cfg!(windows) { "where" } else { "which" }, &[name]) }
fn run_quiet(bin: &str, args: &[&str]) -> bool { Command::new(bin).args(args).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success()) }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_release_assets_across_platforms() {
        assert_eq!(release_asset_name_for("macos", "aarch64").unwrap(), ("yohaku-macos-arm64.tar.gz".into(), false));
        assert_eq!(release_asset_name_for("linux", "x86_64").unwrap(), ("yohaku-linux-x86_64.tar.gz".into(), false));
        assert_eq!(release_asset_name_for("windows", "x86_64").unwrap(), ("yohaku-windows-x86_64.zip".into(), true));
        assert_eq!(release_asset_name_for("windows", "aarch64").unwrap(), ("yohaku-windows-x86_64.zip".into(), true));
    }

    #[test]
    fn generates_escaped_windows_service_script() {
        let s = windows_service_script(Path::new(r"C:\Users\O'Brien\AppData\Local\yohaku\bin\yohaku.exe"), Path::new(r"C:\Users\O'Brien\AppData\Local\yohaku"), Path::new(r"C:\Users\O'Brien\AppData\Local\yohaku\yohaku.log"));
        assert!(s.contains("O''Brien") && s.contains("$env:YOHAKU_STATE_DIR") && s.contains("serve *>>") && s.contains("while ($true)"));
    }
}
