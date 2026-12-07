use crate::{
    chrome_cdp, connect, daemon,
    model::ProviderConfig,
    secrets, session,
};
use anyhow::{bail, Context, Result};
use reqwest::blocking::Client;
use serde_json::{json, Value};
use std::{
    fs,
    io::{self, BufRead, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

pub fn run_setup(state_dir: &Path) -> Result<()> {
    let config_dir = session::default_config_dir();
    fs::create_dir_all(&config_dir)?;
    fs::create_dir_all(state_dir)?;

    println!("=== Yohaku Setup ===\n");
    println!("Choose your model provider:");
    println!("  1) OpenAI (Responses API)");
    println!("  2) Anthropic (Claude Messages API)");
    println!("  3) OpenAI-compatible endpoint (local vLLM, Ollama, OpenRouter, etc.)");
    let choice = prompt_line("Provider [1/2/3] (default 1): ")?;

    let mut env_lines: Vec<String> = Vec::new();
    match choice.as_str() {
        "2" => {
            let key = connect::read_hidden("Anthropic API key (ANTHROPIC_API_KEY): ")?;
            let model = prompt_line("Model (Enter for claude-sonnet-4-6): ")?;
            env_lines.push("YOHAKU_MODEL_PROTOCOL=anthropic_compat".into());
            env_lines.push(format!("ANTHROPIC_API_KEY={key}"));
            if !model.is_empty() {
                env_lines.push(format!("ANTHROPIC_MODEL={model}"));
            }
        }
        "3" => {
            let base = prompt_line("Base URL (e.g. http://127.0.0.1:8080/v1): ")?;
            let model = prompt_line("Model name: ")?;
            let key = connect::read_hidden("API key (optional, Enter to skip): ")?;
            env_lines.push("YOHAKU_MODEL_PROTOCOL=openai_compat".into());
            env_lines.push(format!("OPENAI_BASE_URL={base}"));
            env_lines.push(format!("OPENAI_MODEL={model}"));
            if !key.is_empty() {
                env_lines.push(format!("OPENAI_API_KEY={key}"));
            }
        }
        _ => {
            let key = connect::read_hidden("OpenAI API key (OPENAI_API_KEY): ")?;
            let model = prompt_line("Model (Enter for gpt-5.4): ")?;
            env_lines.push("YOHAKU_MODEL_PROTOCOL=openai_responses".into());
            env_lines.push(format!("OPENAI_API_KEY={key}"));
            if !model.is_empty() {
                env_lines.push(format!("OPENAI_MODEL={model}"));
            }
        }
    }

    println!();
    let tg_token = connect::read_hidden(
        "Telegram BotFather token (optional, Enter to skip): ",
    )?;
    if !tg_token.trim().is_empty() {
        let token = tg_token.trim();
        env_lines.push(format!("TELEGRAM_BOT_TOKEN={token}"));
        if let Ok(username) = verify_telegram_token(token) {
            println!("  Verified Telegram bot: @{username} (pairs on your first message)");
        } else {
            println!("  Saved Telegram token (could not verify online right now).");
        }
    }

    let config_path = config_dir.join("config.env");
    write_private(&config_path, format!("{}\n", env_lines.join("\n")).as_bytes())?;
    println!("\nSaved config to {}", config_path.display());

    let browser_ans = prompt_line("Open Yohaku's signed-in Chrome now for Gmail/LinkedIn? [y/N]: ")?;
    if browser_ans.eq_ignore_ascii_case("y") || browser_ans.eq_ignore_ascii_case("yes") {
        if let Err(err) = connect::run(state_dir, "browser", 9222) {
            eprintln!("Browser launch skipped: {err:#}");
        }
    }

    let svc_ans = prompt_line("Install & start Yohaku as an always-on background service? [Y/n]: ")?;
    if !svc_ans.eq_ignore_ascii_case("n") && !svc_ans.eq_ignore_ascii_case("no") {
        service_cmd(state_dir, "install")?;
    }

    println!("\nDone! Run `yohaku` to chat, or `yohaku doctor` to verify everything.");
    Ok(())
}

pub fn run_doctor(state_dir: &Path) -> Result<()> {
    println!("Yohaku Doctor (v{})\n", env!("CARGO_PKG_VERSION"));
    let cfg_path = session::default_config_dir().join("config.env");
    status_line(
        cfg_path.is_file(),
        "Config file",
        &cfg_path.display().to_string(),
    );

    match ProviderConfig::from_env() {
        Ok(p) => status_line(true, "Model provider", &format!("{} ({:?})", p.model, p.protocol)),
        Err(e) => status_line(false, "Model provider", &format!("{e:#}")),
    }

    match daemon::call(state_dir, &json!({"action": "ping"})) {
        Ok(v) => status_line(
            true,
            "Background daemon",
            &format!("running (model: {})", v["model"].as_str().unwrap_or("?")),
        ),
        Err(_) => status_line(false, "Background daemon", "not running (run `yohaku serve` or `yohaku service install`)"),
    }

    match std::env::var("TELEGRAM_BOT_TOKEN").ok().filter(|v| !v.trim().is_empty()) {
        Some(token) => match verify_telegram_token(token.trim()) {
            Ok(name) => status_line(true, "Telegram bot", &format!("@{name}")),
            Err(e) => status_line(false, "Telegram bot", &format!("token invalid/unreachable ({e:#})")),
        },
        None => status_line(false, "Telegram bot", "TELEGRAM_BOT_TOKEN not set"),
    }

    match chrome_cdp::discover(Some(state_dir), None, None) {
        Some(ep) => status_line(true, "Chrome CDP", &ep.ws_url),
        None => status_line(false, "Chrome CDP", "none active (run `yohaku browser` or `yohaku connect browser`)"),
    }

    let playwright_ok = Command::new("python3")
        .args(["-c", "import playwright"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    status_line(
        playwright_ok,
        "Python Playwright",
        if playwright_ok { "installed" } else { "not found (agent can use raw CDP or install on demand)" },
    );

    let has_ts = command_exists("tailscale");
    let has_cf = command_exists("cloudflared");
    let remote = match (has_ts, has_cf) {
        (true, true) => "tailscale + cloudflared",
        (true, false) => "tailscale",
        (false, true) => "cloudflared",
        (false, false) => "localhost only (install tailscale or cloudflared for phone /handoff links)",
    };
    status_line(has_ts || has_cf, "Remote handoff", remote);

    let skill_list = session::list_skills(state_dir);
    status_line(
        true,
        "Learned skills",
        &if skill_list.is_empty() {
            "0 yet".into()
        } else {
            format!("{} ({})", skill_list.len(), skill_list.join(", "))
        },
    );

    let secret_list = secrets::list_names(state_dir);
    status_line(
        true,
        "Blind secrets",
        &if secret_list.is_empty() {
            "0 stored".into()
        } else {
            format!("{} stored", secret_list.len())
        },
    );

    Ok(())
}

pub fn service_cmd(state_dir: &Path, action: &str) -> Result<()> {
    let exe = std::env::current_exe().context("locate yohaku executable")?;
    #[allow(unused_variables)]
    let log_path = state_dir.join("yohaku.log");

    #[cfg(target_os = "macos")]
    {
        let home = std::env::var("HOME").context("HOME not set")?;
        let agents_dir = PathBuf::from(&home).join("Library/LaunchAgents");
        let plist_path = agents_dir.join("com.yohaku.agent.plist");
        let uid = Command::new("id").arg("-u").output()?;
        let uid = String::from_utf8_lossy(&uid.stdout).trim().to_owned();
        let domain = format!("gui/{uid}");
        let label = format!("{domain}/com.yohaku.agent");

        match action {
            "install" => {
                fs::create_dir_all(&agents_dir)?;
                fs::create_dir_all(state_dir)?;
                let current_path = std::env::var("PATH").unwrap_or_default();
                let merged_path = format!(
                    "{home}/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin:{current_path}"
                );
                let plist = format!(
                    r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>com.yohaku.agent</string>
  <key>ProgramArguments</key>
  <array>
    <string>{exe}</string>
    <string>serve</string>
  </array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>PATH</key><string>{path}</string>
    <key>YOHAKU_STATE_DIR</key><string>{state}</string>
  </dict>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>StandardOutPath</key><string>{log}</string>
  <key>StandardErrorPath</key><string>{log}</string>
</dict>
</plist>
"#,
                    exe = exe.display(),
                    path = xml_escape(&merged_path),
                    state = state_dir.display(),
                    log = log_path.display(),
                );
                fs::write(&plist_path, plist)?;
                let _ = Command::new("launchctl")
                    .args(["bootout", &domain, &plist_path.to_string_lossy()])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
                let st = Command::new("launchctl")
                    .args(["bootstrap", &domain, &plist_path.to_string_lossy()])
                    .status()?;
                if !st.success() {
                    bail!("launchctl bootstrap failed");
                }
                println!("Installed & started macOS LaunchAgent: {}", plist_path.display());
                println!("Logs: {}", log_path.display());
            }
            "uninstall" => {
                let _ = Command::new("launchctl")
                    .args(["bootout", &domain, &plist_path.to_string_lossy()])
                    .status();
                let _ = fs::remove_file(&plist_path);
                println!("Uninstalled macOS LaunchAgent.");
            }
            "start" => {
                Command::new("launchctl").args(["kickstart", "-k", &label]).status()?;
                println!("Started Yohaku service.");
            }
            "stop" => {
                let _ = Command::new("launchctl")
                    .args(["bootout", &domain, &plist_path.to_string_lossy()])
                    .status();
                println!("Stopped Yohaku service.");
            }
            "status" => {
                match daemon::call(state_dir, &json!({"action": "ping"})) {
                    Ok(v) => println!("Running (model: {})", v["model"].as_str().unwrap_or("?")),
                    Err(_) => println!("Not running"),
                }
            }
            "logs" => {
                let content = fs::read_to_string(&log_path).unwrap_or_default();
                let lines: Vec<&str> = content.lines().collect();
                let start = lines.len().saturating_sub(50);
                for l in &lines[start..] {
                    println!("{l}");
                }
            }
            other => bail!("Unknown service action '{other}'. Use: install, uninstall, start, stop, status, logs"),
        }
        return Ok(());
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let home = std::env::var("HOME").context("HOME not set")?;
        let unit_dir = PathBuf::from(&home).join(".config/systemd/user");
        let unit_path = unit_dir.join("yohaku.service");
        match action {
            "install" => {
                fs::create_dir_all(&unit_dir)?;
                let unit = format!(
                    "[Unit]\nDescription=Yohaku Autonomous Agent\nAfter=network-online.target\n\n\
                     [Service]\nExecStart={} serve\nEnvironment=YOHAKU_STATE_DIR={}\nRestart=always\nRestartSec=3\n\n\
                     [Install]\nWantedBy=default.target\n",
                    exe.display(),
                    state_dir.display()
                );
                fs::write(&unit_path, unit)?;
                Command::new("systemctl").args(["--user", "daemon-reload"]).status()?;
                Command::new("systemctl").args(["--user", "enable", "--now", "yohaku.service"]).status()?;
                println!("Installed & started systemd user service: {}", unit_path.display());
            }
            "uninstall" => {
                let _ = Command::new("systemctl").args(["--user", "disable", "--now", "yohaku.service"]).status();
                let _ = fs::remove_file(&unit_path);
                let _ = Command::new("systemctl").args(["--user", "daemon-reload"]).status();
                println!("Uninstalled systemd user service.");
            }
            "start" => {
                Command::new("systemctl").args(["--user", "restart", "yohaku.service"]).status()?;
                println!("Started Yohaku service.");
            }
            "stop" => {
                Command::new("systemctl").args(["--user", "stop", "yohaku.service"]).status()?;
                println!("Stopped Yohaku service.");
            }
            "status" => {
                Command::new("systemctl").args(["--user", "status", "--no-pager", "yohaku.service"]).status()?;
            }
            "logs" => {
                Command::new("journalctl").args(["--user", "-u", "yohaku.service", "-n", "50", "--no-pager"]).status()?;
            }
            other => bail!("Unknown service action '{other}'. Use: install, uninstall, start, stop, status, logs"),
        }
        return Ok(());
    }

    #[cfg(target_os = "windows")]
    {
        match action {
            "install" => {
                let cmd_str = format!("\"{}\" serve", exe.display());
                let st = Command::new("schtasks")
                    .args(["/Create", "/F", "/SC", "ONLOGON", "/TN", "Yohaku", "/TR", &cmd_str])
                    .status()?;
                if !st.success() {
                    bail!("schtasks /Create failed");
                }
                let _ = Command::new("schtasks").args(["/Run", "/TN", "Yohaku"]).status();
                println!("Installed & started Windows Scheduled Task 'Yohaku'.");
            }
            "uninstall" => {
                let _ = Command::new("schtasks").args(["/End", "/TN", "Yohaku"]).status();
                let _ = Command::new("schtasks").args(["/Delete", "/F", "/TN", "Yohaku"]).status();
                println!("Removed Windows Scheduled Task 'Yohaku'.");
            }
            "start" => {
                Command::new("schtasks").args(["/Run", "/TN", "Yohaku"]).status()?;
            }
            "stop" => {
                let _ = Command::new("schtasks").args(["/End", "/TN", "Yohaku"]).status();
            }
            "status" => {
                match daemon::call(state_dir, &json!({"action": "ping"})) {
                    Ok(v) => println!("Running (model: {})", v["model"].as_str().unwrap_or("?")),
                    Err(_) => println!("Not running"),
                }
            }
            "logs" => {
                println!("Logs: {}", log_path.display());
            }
            other => bail!("Unknown service action '{other}'. Use: install, uninstall, start, stop, status, logs"),
        }
        Ok(())
    }
}

pub fn run_upgrade(state_dir: &Path, check_only: bool) -> Result<()> {
    let repo = std::env::var("YOHAKU_REPO")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "veerupandey/yohaku".into());
    let current = format!("v{}", env!("CARGO_PKG_VERSION"));
    let client = Client::builder()
        .timeout(Duration::from_secs(30))
        .user_agent(format!("yohaku/{}", env!("CARGO_PKG_VERSION")))
        .build()?;
    let rel: Value = client
        .get(format!("https://api.github.com/repos/{repo}/releases/latest"))
        .send()
        .context("check latest GitHub Release")?
        .error_for_status()
        .context("no published GitHub Release found yet")?
        .json()?;
    let latest = rel["tag_name"]
        .as_str()
        .context("missing tag_name in GitHub Release")?;
    println!("Current: {current}  |  Latest: {latest}");
    if semver_tuple(latest) <= semver_tuple(&current) {
        println!("Already up to date.");
        return Ok(());
    }
    if check_only {
        println!("Upgrade available: run `yohaku upgrade` to install {latest}.");
        return Ok(());
    }

    let (asset, is_zip) = release_asset_name()?;
    let base_url = format!("https://github.com/{repo}/releases/download/{latest}");
    let tmp = std::env::temp_dir().join(format!("yh-upg-{}", uuid::Uuid::new_v4().simple()));
    fs::create_dir_all(&tmp)?;
    let archive = tmp.join(&asset);
    let bytes = client
        .get(format!("{base_url}/{asset}"))
        .send()?
        .error_for_status()?
        .bytes()?;
    fs::write(&archive, &bytes)?;

    if let Ok(resp) = client.get(format!("{base_url}/{asset}.sha256")).send() {
        if resp.status().is_success() {
            let expected = resp
                .text()?
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            let actual = sha256_file(&archive)?;
            if !expected.is_empty() && expected != actual {
                let _ = fs::remove_dir_all(&tmp);
                bail!("SHA-256 mismatch: expected {expected}, got {actual}");
            }
        }
    }

    let bin_name = if cfg!(windows) { "yohaku.exe" } else { "yohaku" };
    if is_zip {
        let st = Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-Command",
                "Expand-Archive -Path $env:YH_ARC -DestinationPath $env:YH_DST -Force",
            ])
            .env("YH_ARC", &archive)
            .env("YH_DST", &tmp)
            .status()?;
        if !st.success() {
            bail!("failed to extract {asset}");
        }
    } else {
        let st = Command::new("tar")
            .args(["-xzf", &archive.to_string_lossy(), "-C", &tmp.to_string_lossy()])
            .status()?;
        if !st.success() {
            bail!("failed to extract {asset}");
        }
    }

    let new_bin = tmp.join(bin_name);
    let exe = std::env::current_exe().context("locate current executable")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&new_bin, fs::Permissions::from_mode(0o755))?;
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

    if daemon::call(state_dir, &json!({"action": "ping"})).is_ok() {
        let _ = service_cmd(state_dir, "start");
    }
    Ok(())
}

fn semver_tuple(tag: &str) -> (u64, u64, u64) {
    let mut parts = tag.trim_start_matches('v').split('.');
    let major = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let minor = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let patch = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    (major, minor, patch)
}

fn release_asset_name() -> Result<(String, bool)> {
    let os = if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else {
        bail!("unsupported OS for self-upgrade");
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x86_64",
        "aarch64" => "arm64",
        other => bail!("unsupported arch '{other}' for self-upgrade"),
    };
    let is_zip = os == "windows";
    let ext = if is_zip { "zip" } else { "tar.gz" };
    Ok((format!("yohaku-{os}-{arch}.{ext}"), is_zip))
}

fn sha256_file(path: &Path) -> Result<String> {
    #[cfg(windows)]
    let out = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-Command",
            "(Get-FileHash -Algorithm SHA256 -LiteralPath $env:YH_F).Hash.ToLower()",
        ])
        .env("YH_F", path)
        .output()?;
    #[cfg(not(windows))]
    let out = if command_exists("sha256sum") {
        Command::new("sha256sum").arg(path).output()?
    } else {
        Command::new("shasum").args(["-a", "256"]).arg(path).output()?
    };
    if !out.status.success() {
        bail!("failed to compute SHA-256");
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase())
}

fn verify_telegram_token(token: &str) -> Result<String> {
    let client = Client::builder().timeout(Duration::from_secs(6)).build()?;
    let data: Value = client
        .get(format!("https://api.telegram.org/bot{token}/getMe"))
        .send()?
        .json()?;
    if data["ok"].as_bool() != Some(true) {
        bail!("getMe returned not ok");
    }
    Ok(data["result"]["username"]
        .as_str()
        .unwrap_or("bot")
        .to_owned())
}

fn prompt_line(label: &str) -> Result<String> {
    print!("{label}");
    io::stdout().flush()?;
    let mut s = String::new();
    io::stdin().lock().read_line(&mut s)?;
    Ok(s.trim().to_owned())
}

fn status_line(ok: bool, label: &str, detail: &str) {
    let mark = if ok { "[OK]" } else { "[--]" };
    println!("  {mark} {label:<18} {detail}");
}

fn command_exists(name: &str) -> bool {
    let checker = if cfg!(windows) { "where" } else { "which" };
    Command::new(checker)
        .arg(name)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension(format!("tmp.{}", uuid::Uuid::new_v4().simple()));
    fs::write(&tmp, bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
    }
    fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}
