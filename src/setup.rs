use crate::{chrome_cdp, daemon, model::{self, ProviderConfig}, secrets, session::{self, env_str, write_atomic}, telegram};
use anyhow::{bail, ensure, Context, Result};
use serde_json::json;
use std::{fmt::Write as _, fs, io::{self, BufRead, Read, Write}, path::{Path, PathBuf}, process::{Command, Stdio}};

pub fn missing_profile<'a>(dir: &Path, prof: Option<&'a str>) -> Option<&'a str> { prof.filter(|p| !model::has_saved_profile(dir, p)) }
fn fmt_provider(c: &ProviderConfig) -> String { format!("{} ({:?}, effort: {})", c.model, c.protocol, c.effort.as_deref().unwrap_or("default")) }
fn ensure_private_dir(dir: &Path) -> Result<()> { fs::create_dir_all(dir)?; #[cfg(unix)] { use std::os::unix::fs::PermissionsExt; let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700)); } Ok(()) }

fn prompt_provider_env(req_m: bool) -> Result<(Vec<String>, &'static str)> {
    println!("  1) OpenAI (Responses API)\n  2) Anthropic (Claude)\n  3) Google Gemini\n  4) Local / OpenAI-compatible (Ollama, vLLM, llama.cpp, LiteLLM)\n  5) OpenAI Codex (uses `codex login`)\n  6) OpenRouter\n  7) Antigravity CLI (uses `agy login`)");
    let (kh, mp) = if req_m { ("", "Model name: ") } else { (" (Enter to reuse env)", "Default model name (Enter to skip): ") };
    let ask_key = |label| read_hidden(&format!("{label} API key{kh}: ")).map(Some);
    let Some(choice) = prompt_raw("Provider [1/2/3/4/5/6/7] (default 1): ")? else { bail!("interactive setup aborted (EOF); pass --protocol for non-interactive use"); };
    let mut agy_skip = false;
    let (proto, sug, url, key) = match choice.as_str() {
        "" | "1" | "2" | "3" | "6" => {
            let (p, lbl) = match choice.as_str() { "2" => ("anthropic", "Anthropic"), "3" => ("gemini", "Gemini"), "6" => ("openrouter", "OpenRouter"), _ => ("openai", "OpenAI") };
            (p, p, None, ask_key(lbl)?)
        }
        "4" => {
            let u = Some(prompt_line(&format!("Base URL (Enter for Ollama {}): ", model::OLLAMA_URL))?).filter(|s| !s.is_empty()).unwrap_or_else(|| model::OLLAMA_URL.into());
            model::validate_base_url(&u)?;
            ("openai_compat", if u == model::OLLAMA_URL { "ollama" } else { "local" }, Some(u), Some(read_hidden("API key (Enter to skip): ")?))
        }
        "5" => {
            let auth = model::codex_auth_path();
            if !auth.is_file() { println!("  Note: {} not found — run `codex login` before chatting.", auth.display()); }
            ("codex", "codex", None, None)
        }
        "7" => {
            let which = if cfg!(windows) { "where" } else { "which" };
            if !run_quiet(which, &["agy"]) { println!("  Note: `agy` not found on PATH — install Antigravity CLI and run `agy login` before chatting."); }
            agy_skip = matches!(prompt_line("Skip agy permission prompts for unattended Telegram/daemon use? [y/N]: ")?.to_ascii_lowercase().as_str(), "y" | "yes");
            ("agy", "agy", None, None)
        }
        other => bail!("invalid provider choice '{other}' (enter 1-7)"),
    };
    let m = if req_m { Some(prompt_required(mp)?) } else { Some(prompt_line(mp)?).filter(|s| !s.is_empty()) };
    let eff = prompt_line("Reasoning effort [none/minimal/low/medium/high/xhigh/max] (Enter for default): ")?;
    let mut lines = model::build_profile_env_lines(proto, m.as_deref(), key.as_deref(), url.as_deref(), Some(&eff))?;
    if agy_skip { lines.push("YOHAKU_AGY_PERMISSIONS=skip".into()); }
    Ok((lines, sug))
}

pub fn run_setup(state_dir: &Path) -> Result<()> {
    let config_dir = session::default_config_dir();
    ensure_private_dir(&config_dir)?;
    fs::create_dir_all(state_dir)?;
    println!("=== Yohaku Setup ===");
    let (mut env_lines, _) = prompt_provider_env(true)?;
    let tg = read_hidden("\nTelegram BotFather token (Enter to skip): ")?;
    if !tg.trim().is_empty() {
        env_lines.push(format!("TELEGRAM_BOT_TOKEN={}", tg.trim()));
        match telegram::verify_telegram_token(tg.trim()) { Ok(u) => println!("  Verified Telegram bot: @{u}"), Err(_) => println!("  Saved Telegram token (offline).") }
    }
    let cfg = config_dir.join("config.env");
    write_atomic(&cfg, format!("{}\n", env_lines.join("\n")).as_bytes(), true)?;
    println!("Saved config to {}", cfg.display());
    if matches!(prompt_line("Open Yohaku's signed-in Chrome now? [y/N]: ")?.to_ascii_lowercase().as_str(), "y" | "yes") {
        if let Err(e) = chrome_cdp::launch_browser_with_profile(state_dir, None, 9222, false, None) { eprintln!("Browser launch skipped: {e:#}"); }
    }
    if !matches!(prompt_line("Install & start background service? [Y/n]: ")?.to_ascii_lowercase().as_str(), "n" | "no") { service_cmd(state_dir, "install")?; }
    println!("Done! Run `yohaku` to chat, or `yohaku doctor` to verify.");
    Ok(())
}

#[cfg(test)]
pub fn format_model_overview(active: Option<&ProviderConfig>, fallback: Option<&str>) -> String { format_model_overview_in(&model::providers_dir(), active, fallback) }
pub fn format_model_overview_with_health(state_dir: &Path, active: Option<&ProviderConfig>, fallback: Option<&str>) -> String {
    let mut out = format_model_overview_in(&model::providers_dir(), active, fallback);
    let health = crate::control::load_provider_health(state_dir);
    if !health.is_empty() {
        let now = session::now_ms();
        out.push_str("\nCooldowns (auto-failover):");
        for (k, c) in health {
            let rem_s = c.until_ms.saturating_sub(now) / 1000;
            let rem = if rem_s >= 60 { format!("{}m", rem_s.div_ceil(60)) } else { format!("{rem_s}s") };
            let fk = crate::control::format_health_key(&k);
            let _ = write!(out, "\n  - {fk}: {} ({rem} left; run `yohaku model health --reset {fk}` to clear)", c.reason);
        }
    }
    out
}
pub fn format_model_overview_in(dir: &Path, active: Option<&ProviderConfig>, fallback: Option<&str>) -> String {
    let mut out = active.map_or_else(|| format!("Active: {}", fallback.unwrap_or("not configured (`yohaku setup`)")), |c| format!("Active: {}", fmt_provider(c)));
    let profiles = model::summarize_provider_profiles(dir);
    if profiles.is_empty() { out.push_str("\nProfiles: none yet (use `yohaku model add` or `/model add`)"); }
    else { out.push_str("\nProfiles:"); for (n, d) in profiles { let _ = write!(out, "\n  - {n} ({d})"); } }
    out
}

pub fn run_model_add(name: Option<&str>, protocol: Option<&str>, model_name: Option<&str>, base_url: Option<&str>, effort: Option<&str>, api_key_stdin: bool, agy_skip_permissions: bool) -> Result<()> { run_model_add_in(&model::providers_dir(), name, protocol, model_name, base_url, effort, api_key_stdin, agy_skip_permissions)?; ensure_private_dir(&session::default_config_dir()) }
#[allow(clippy::too_many_arguments)]
pub fn run_model_add_in(dir: &Path, name: Option<&str>, protocol: Option<&str>, model_name: Option<&str>, base_url: Option<&str>, effort: Option<&str>, api_key_stdin: bool, agy_skip_permissions: bool) -> Result<()> {
    let explicit_name = name.map(|n| model::validate_profile_name(n).map(str::to_owned)).transpose()?;
    let (env_lines, sug, interactive) = if let Some(proto) = protocol {
        let key = api_key_stdin.then(|| -> Result<String> { let mut b = String::new(); io::stdin().read_to_string(&mut b)?; let t = b.trim(); ensure!(!t.is_empty(), "--api-key-stdin received empty input"); Ok(t.to_owned()) }).transpose()?;
        let p_low = proto.trim().to_ascii_lowercase();
        ensure!(!agy_skip_permissions || p_low == "agy", "--agy-skip-permissions is only valid with --protocol agy");
        let def = match p_low.as_str() { "openai_responses" => "openai", "anthropic_compat" => "anthropic", "openai_compat" | "compat" => "local", other => other }.to_owned();
        let mut lines = model::build_profile_env_lines(proto, model_name, key.as_deref(), base_url, effort)?;
        if agy_skip_permissions { lines.push("YOHAKU_AGY_PERMISSIONS=skip".into()); }
        (lines, def, false)
    } else { println!("=== Add Provider Profile ==="); let (l, s) = prompt_provider_env(false)?; (l, s.to_owned(), true) };
    let chosen = match explicit_name {
        Some(n) => n,
        None if !interactive => sug,
        None => Some(prompt_line(&format!("Profile name (default {sug}): "))?).filter(|s| !s.is_empty()).unwrap_or(sug),
    };
    let clean = model::validate_profile_name(&chosen)?;
    let existed = dir.join(format!("{clean}.env")).is_file();
    let path = model::save_provider_profile(dir, clean, &env_lines)?;
    println!("{} profile '{clean}' to {}\nSwitch with: /model {clean}  or  yohaku chat --model {clean}", if existed { "Updated" } else { "Saved" }, path.display());
    Ok(())
}

pub fn run_model_remove(name: &str) -> Result<()> { run_model_remove_in(&model::providers_dir(), name) }
pub fn run_model_remove_in(dir: &Path, name: &str) -> Result<()> {
    let clean = name.trim();
    ensure!(!clean.eq_ignore_ascii_case("default"), "'default' is the base config, not a removable profile");
    ensure!(model::remove_provider_profile(dir, clean)?, "profile '{clean}' not found");
    println!("Removed profile '{clean}'.");
    Ok(())
}

#[cfg(test)]
pub fn handle_repl_model_cmd(arg: &str, base: Option<&ProviderConfig>, daemon_model: Option<&str>, active: &mut Option<String>, local: &mut Option<model::ModelClient>) { handle_repl_model_cmd_in(&model::providers_dir(), arg, base, daemon_model, active, local); }
#[cfg(test)]
pub fn handle_repl_model_cmd_in(dir: &Path, arg: &str, base: Option<&ProviderConfig>, daemon_model: Option<&str>, active: &mut Option<String>, local: &mut Option<model::ModelClient>) { let mut p = model::active_profile_in(dir, active.as_deref()); handle_repl_model_cmd_tracked(dir, arg, base, daemon_model, active, &mut p, local); }
pub fn handle_repl_model_cmd_tracked(dir: &Path, arg: &str, base: Option<&ProviderConfig>, daemon_model: Option<&str>, active: &mut Option<String>, active_profile: &mut Option<String>, local: &mut Option<model::ModelClient>) {
    let a = arg.trim();
    let (sub, rest) = a.split_once(char::is_whitespace).map_or((a, ""), |(l, r)| (l, r.trim()));
    match sub.to_ascii_lowercase().as_str() {
        "" | "list" | "ls" => {
            let missing = missing_profile(dir, active_profile.as_deref()).map(|p| format!("profile '{p}' (profile removed — run /model default or /model <profile>)"));
            let resolved = if local.is_some() || missing.is_some() { None } else { active.as_deref().and_then(|s| base.and_then(|b| b.resolve_override_in(s, dir, env_str).ok()).or_else(|| ProviderConfig::from_lookup_with_override(env_str, dir, Some(s)).ok())) };
            let cur = if missing.is_some() { None } else { resolved.as_ref().or_else(|| local.as_ref().map(model::ModelClient::config)).or(base) };
            eprintln!("{}\nUse: /model <profile|model> [effort], /model @<effort>, /model add [name], /model rm <name>, /model default", format_model_overview_in(dir, cur, missing.as_deref().or(active.as_deref()).or(daemon_model)));
        }
        "add" => if let Err(e) = run_model_add_in(dir, (!rest.is_empty()).then_some(rest), None, None, None, None, false, false) { eprintln!("Model add error: {e:#}"); },
        "rm" | "remove" | "delete" => if rest.is_empty() { eprintln!("Usage: /model rm <name>"); } else if let Err(e) = run_model_remove_in(dir, rest).map(|()| if active.as_deref().is_some_and(|s| s.split([':', '@']).next() == Some(rest)) {
            *active = None; *active_profile = None;
            match (base, local) {
                (Some(b), Some(lc)) => { if let Ok(c) = model::ModelClient::new(b.clone()) { *lc = c; } eprintln!("Reset active model to {}.", b.model); }
                (Some(b), None) => eprintln!("Reset active model to {}.", b.model),
                (None, Some(lc)) => eprintln!("Active profile removed; staying on {} until you switch with /model <profile>.", lc.model_name()),
                (None, None) => eprintln!("Reset active model to {}.", daemon_model.unwrap_or("default")),
            }
        }) { eprintln!("Model remove error: {e:#}"); },
        _ => {
            let res: Result<String> = (|| {
                if a.starts_with('@') { if let Some(p) = missing_profile(dir, active_profile.as_deref()) { bail!("profile '{p}' was removed (run /model default or switch with /model <profile>)"); } }
                if let Some(b) = base {
                    let opt = model::switch_model_override(b, active, a, dir, env_str)?;
                    let (verb, cfg) = opt.as_ref().map_or(("Reset model", b), |c| ("Switched", c));
                    if let Some(lc) = local { *lc = model::ModelClient::new(cfg.clone())?; }
                    *active_profile = model::active_profile_in(dir, active.as_deref());
                    return Ok(format!("{verb} to {}.", fmt_provider(cfg)));
                }
                let raw = model::normalize_model_switch_in(active.as_deref(), a, dir);
                if raw.eq_ignore_ascii_case("default") {
                    ensure!(local.is_none(), "no default provider configured (run `yohaku setup`)");
                    *active = None; *active_profile = None;
                    return Ok(format!("Reset model to {}.", daemon_model.unwrap_or("daemon default")));
                }
                let spec = match model::split_model_spec(&raw)? { (t, Some(e)) => format!("{t}@{e}"), (t, None) => t.to_owned() };
                let resolved = ProviderConfig::from_lookup_with_override(env_str, dir, Some(&spec));
                let msg = if let Some(lc) = local {
                    let c = model::ModelClient::new(resolved?)?;
                    let s = format!("Switched to {}.", fmt_provider(c.config()));
                    *lc = c;
                    s
                } else {
                    match resolved {
                        Ok(c) => format!("Switched to {}.", fmt_provider(&c)),
                        Err(_) => match (spec.strip_prefix('@'), daemon_model) { (Some(eff), Some(dm)) => format!("Switched to {dm} (effort: {eff})."), _ => format!("Switched model override to '{spec}'.") },
                    }
                };
                *active = Some(spec); *active_profile = model::active_profile_in(dir, active.as_deref());
                Ok(msg)
            })();
            match res { Ok(m) => eprintln!("{m}"), Err(e) => eprintln!("Model error: {e:#}") }
        }
    }
}

pub fn run_doctor(state_dir: &Path) -> Result<()> {
    println!("Yohaku Doctor (v{})\n", env!("CARGO_PKG_VERSION"));
    let cfg = session::default_config_dir().join("config.env");
    status_line(cfg.is_file(), "Config file", &cfg.display().to_string());
    match ProviderConfig::from_env() {
        Ok(p) => status_line(true, "Model provider", &format!("{} ({:?})", p.model, p.protocol)),
        Err(e) => status_line(false, "Model provider", &format!("{e:#}")),
    }
    let profiles = model::summarize_provider_profiles(&model::providers_dir());
    let pnames: Vec<String> = profiles.iter().map(|(n, _)| n.clone()).collect();
    let bad: Vec<&str> = profiles.iter().filter(|(_, d)| d.contains("error:")).map(|(n, _)| n.as_str()).collect();
    let fmt_list = |v: &[String]| if v.is_empty() { "0 yet".into() } else { format!("{} ({})", v.len(), v.join(", ")) };
    if bad.is_empty() { status_line(true, "Model profiles", &fmt_list(&pnames)); }
    else { status_line(false, "Model profiles", &format!("{} ({}; invalid: {})", pnames.len(), pnames.join(", "), bad.join(", "))); }
    match daemon::call(state_dir, &json!({"action": "ping"})) {
        Ok(v) => status_line(true, "Background daemon", &format!("running (model: {})", v["model"].as_str().unwrap_or("?"))),
        Err(_) => status_line(false, "Background daemon", "not running (`yohaku serve` or `yohaku service install`)"),
    }
    match env_str("TELEGRAM_BOT_TOKEN") {
        Some(t) => match telegram::verify_telegram_token(t.trim()) {
            Ok(u) => status_line(true, "Telegram bot", &format!("@{u}")),
            Err(e) => status_line(false, "Telegram bot", &format!("error ({e:#})")),
        },
        None => status_line(false, "Telegram bot", "TELEGRAM_BOT_TOKEN not set"),
    }
    match chrome_cdp::discover(Some(state_dir), None, None) {
        Some(ep) => status_line(true, "Chrome CDP", &ep.ws_url),
        None => status_line(false, "Chrome CDP", "none active (`yohaku browser`)"),
    }
    let pw_cmds: &[&[&str]] = if cfg!(windows) { &[&["py", "-3", "-c", "import playwright"], &["python", "-c", "import playwright"], &["python3", "-c", "import playwright"]] }
        else { &[&["python3", "-c", "import playwright"], &["python", "-c", "import playwright"]] };
    let pw = pw_cmds.iter().any(|c| run_quiet(c[0], &c[1..]));
    status_line(pw, "Python Playwright", if pw { "installed" } else { "not found" });
    let which = if cfg!(windows) { "where" } else { "which" };
    if ProviderConfig::from_env().is_ok_and(|p| p.protocol == model::Protocol::Agy) || profiles.iter().any(|(_, d)| d.starts_with("agy")) {
        let ok = run_quiet(which, &["agy"]);
        status_line(ok, "Antigravity CLI", if ok { "agy on PATH" } else { "not found on PATH (install `agy` and run `agy login`)" });
    }
    let (ts, cf) = (run_quiet(which, &["tailscale"]), run_quiet(which, &["cloudflared"]));
    status_line(ts || cf, "Remote handoff", match (ts, cf) { (true, true) => "tailscale + cloudflared", (true, false) => "tailscale", (false, true) => "cloudflared", _ => "localhost only" });
    status_line(true, "Learned skills", &fmt_list(&session::list_skills(state_dir)));
    status_line(true, "Blind secrets", &format!("{} stored", secrets::list_names(state_dir).len()));
    Ok(())
}

pub fn service_cmd(state_dir: &Path, action: &str) -> Result<()> {
    ensure!(matches!(action, "install" | "uninstall" | "start" | "stop" | "status" | "logs"), "Unknown action '{action}'. Use: install, uninstall, start, stop, status, logs");
    let (exe, log_path) = (std::env::current_exe().context("locate yohaku")?, state_dir.join("yohaku.log"));
    if action == "status" && !cfg!(all(unix, not(target_os = "macos"))) {
        println!("{}", daemon::call(state_dir, &json!({"action": "ping"})).map_or_else(|_| "Not running".into(), |v| format!("Running (model: {})", v["model"].as_str().unwrap_or("?"))));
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
            _ => unreachable!(),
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
            _ => unreachable!(),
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
            _ => unreachable!(),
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
        ensure!(res? > 0, "aborted (EOF)");
        Ok(input.trim_end_matches(&['\r', '\n'][..]).to_owned())
    }
}

#[cfg(any(target_os = "windows", test))]
fn windows_service_script(exe: &Path, state_dir: &Path, log_path: &Path) -> String {
    let esc = |p: &Path| p.to_string_lossy().replace('\'', "''");
    format!("$ErrorActionPreference = 'Continue'\r\n$env:PATH = '{};' + $env:PATH\r\n$env:YOHAKU_STATE_DIR = '{}'\r\nwhile ($true) {{\r\n  & '{}' serve *>> '{}'\r\n  Start-Sleep -Seconds 3\r\n}}\r\n", exe.parent().map(esc).unwrap_or_default(), esc(state_dir), esc(exe), esc(log_path))
}

fn prompt_raw(label: &str) -> Result<Option<String>> {
    print!("{label}"); io::stdout().flush()?;
    let mut s = String::new();
    Ok((io::stdin().lock().read_line(&mut s)? > 0).then(|| s.trim().to_owned()))
}
fn prompt_line(label: &str) -> Result<String> { prompt_raw(label)?.context("aborted (EOF)") }
fn prompt_required(label: &str) -> Result<String> {
    loop {
        let Some(val) = prompt_raw(label)? else { bail!("{} is required", label.trim_end_matches([':', ' '])); };
        if !val.is_empty() { return Ok(val); }
    }
}

fn status_line(ok: bool, label: &str, detail: &str) { println!("  {} {label:<18} {detail}", if ok { "[OK]" } else { "[--]" }); }
fn run_quiet(bin: &str, args: &[&str]) -> bool { Command::new(bin).args(args).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success()) }

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::mock_provider;

    #[test]
    fn generates_escaped_windows_service_script() {
        let s = windows_service_script(Path::new(r"C:\Users\O'Brien\AppData\Local\yohaku\bin\yohaku.exe"), Path::new(r"C:\Users\O'Brien\AppData\Local\yohaku"), Path::new(r"C:\Users\O'Brien\AppData\Local\yohaku\yohaku.log"));
        assert!(s.contains("O''Brien") && s.contains("$env:YOHAKU_STATE_DIR") && s.contains("serve *>>") && s.contains("while ($true)"));
    }

    #[test]
    fn format_model_overview_renders_active_and_fallback_states() {
        let mut cfg = mock_provider("http://127.0.0.1:1/v1/chat/completions", "test-model");
        let ov_default = format_model_overview(Some(&cfg), None);
        assert!(ov_default.contains("Active: test-model (OpenAiCompat, effort: default)") && ov_default.contains("Profiles:"));

        cfg.effort = Some("high".into());
        assert!(format_model_overview(Some(&cfg), Some("ignored-fallback")).contains("Active: test-model (OpenAiCompat, effort: high)"));
        assert!(format_model_overview(None, Some("daemon-m1")).contains("Active: daemon-m1"));
        assert!(format_model_overview(None, None).contains("Active: not configured"));
    }

    #[test]
    fn repl_model_cmd_switches_resets_and_recovers_in_local_and_daemon_modes() {
        let base = mock_provider("http://127.0.0.1:1/v1/chat/completions", "yh-ut-base-m1");

        // 1. Local mode: updates both active override and live ModelClient; rejects invalid specs cleanly.
        let mut active: Option<String> = None;
        let mut local = Some(model::ModelClient::new(base.clone()).unwrap());
        handle_repl_model_cmd("yh-ut-fast-m1 low", Some(&base), None, &mut active, &mut local);
        assert_eq!(active.as_deref(), Some("yh-ut-fast-m1@low"));
        assert_eq!((local.as_ref().unwrap().model_name(), local.as_ref().unwrap().config().effort.as_deref()), ("yh-ut-fast-m1", Some("low")));

        handle_repl_model_cmd("@high", Some(&base), None, &mut active, &mut local);
        assert_eq!(active.as_deref(), Some("yh-ut-fast-m1@high"));
        assert_eq!((local.as_ref().unwrap().model_name(), local.as_ref().unwrap().config().effort.as_deref()), ("yh-ut-fast-m1", Some("high")));

        // Invalid spec & invalid rm arguments must not disturb active model or local client.
        handle_repl_model_cmd("default:", Some(&base), None, &mut active, &mut local);
        handle_repl_model_cmd("rm", Some(&base), None, &mut active, &mut local);
        handle_repl_model_cmd("rm ../escape", Some(&base), None, &mut active, &mut local);
        assert_eq!(active.as_deref(), Some("yh-ut-fast-m1@high"));
        assert_eq!(local.as_ref().unwrap().model_name(), "yh-ut-fast-m1");

        // Listing commands are read-only and preserve active state.
        for cmd in ["", "list", "ls"] { handle_repl_model_cmd(cmd, Some(&base), None, &mut active, &mut local); }
        assert_eq!(active.as_deref(), Some("yh-ut-fast-m1@high"));

        handle_repl_model_cmd("DEFAULT", Some(&base), None, &mut active, &mut local);
        assert_eq!(active, None);
        assert_eq!((local.as_ref().unwrap().model_name(), local.as_ref().unwrap().config().effort.as_deref()), ("yh-ut-base-m1", None));

        // 2. Daemon mode (base = None, local = None): normalizes overrides and resets on default.
        let mut d_active: Option<String> = None;
        let mut d_local: Option<model::ModelClient> = None;
        handle_repl_model_cmd("yh-ut-alt-m1 low", None, Some("daemon-base"), &mut d_active, &mut d_local);
        assert_eq!(d_active.as_deref(), Some("yh-ut-alt-m1@low"));
        handle_repl_model_cmd("@max", None, Some("daemon-base"), &mut d_active, &mut d_local);
        assert_eq!(d_active.as_deref(), Some("yh-ut-alt-m1@max"));
        handle_repl_model_cmd("Default:yh-ut-alt-m2@medium", None, Some("daemon-base"), &mut d_active, &mut d_local);
        assert_eq!(d_active.as_deref(), Some("yh-ut-alt-m2@medium"));
        handle_repl_model_cmd("default", None, Some("daemon-base"), &mut d_active, &mut d_local);
        assert_eq!(d_active, None);
    }

    #[test]
    fn repl_model_cmd_in_handles_profiles_removal_and_case_insensitive_subcommands() {
        use crate::test_util::TempDir;

        let dir = TempDir::new("yh-repl-prof");
        let pdir = dir.join("providers");
        assert!(run_model_add_in(&pdir, Some("   "), Some("ollama"), Some("local-m1"), None, None, false, false).is_err());
        run_model_add_in(&pdir, None, Some("ollama"), Some("local-m1"), None, Some("low"), false, false).unwrap();
        // Updating an existing profile succeeds cleanly.
        run_model_add_in(&pdir, Some("ollama"), Some("ollama"), Some("local-m2"), None, Some("medium"), false, false).unwrap();
        model::save_provider_profile(&pdir, "alt", &model::build_profile_env_lines("anthropic", Some("alt-m1"), Some("sk-secret-alt"), None, Some("low")).unwrap()).unwrap();

        let base = mock_provider("http://127.0.0.1:1/v1/chat/completions", "yh-ut-base-m1");
        let overview = format_model_overview_in(&pdir, Some(&base), None);
        assert!(overview.contains("ollama") && overview.contains("alt") && !overview.contains("sk-secret-alt"), "{overview}");

        let mut active: Option<String> = None;
        let mut local = Some(model::ModelClient::new(base.clone()).unwrap());
        handle_repl_model_cmd_in(&pdir, "ollama", Some(&base), None, &mut active, &mut local);
        assert_eq!(active.as_deref(), Some("ollama"));
        assert_eq!((local.as_ref().unwrap().model_name(), local.as_ref().unwrap().config().effort.as_deref()), ("local-m2", Some("medium")));
        assert!(local.as_ref().unwrap().config().url.starts_with(model::OLLAMA_URL));

        handle_repl_model_cmd_in(&pdir, "alt:alt-m2 high", Some(&base), None, &mut active, &mut local);
        assert_eq!(active.as_deref(), Some("alt:alt-m2@high"));
        assert_eq!((local.as_ref().unwrap().model_name(), &local.as_ref().unwrap().config().protocol, local.as_ref().unwrap().config().effort.as_deref()), ("alt-m2", &model::Protocol::Anthropic, Some("high")));

        handle_repl_model_cmd_in(&pdir, "@max", Some(&base), None, &mut active, &mut local);
        assert_eq!(active.as_deref(), Some("alt:alt-m2@max"));
        assert_eq!(local.as_ref().unwrap().config().effort.as_deref(), Some("max"));

        // Case-insensitive LIST/LS and invalid specs preserve active state and local client.
        for cmd in ["LIST", "LS", "List", "@", "alt@", "alt @"] {
            handle_repl_model_cmd_in(&pdir, cmd, Some(&base), None, &mut active, &mut local);
            assert_eq!(active.as_deref(), Some("alt:alt-m2@max"), "{cmd}");
            assert_eq!(local.as_ref().unwrap().model_name(), "alt-m2");
        }

        // Removing `default` or missing profile errors cleanly without mutating active state.
        assert!(run_model_remove_in(&pdir, "default").is_err());
        assert!(run_model_remove_in(&pdir, "missing").is_err());
        handle_repl_model_cmd_in(&pdir, "RM default", Some(&base), None, &mut active, &mut local);
        handle_repl_model_cmd_in(&pdir, "RM missing", Some(&base), None, &mut active, &mut local);
        assert_eq!(active.as_deref(), Some("alt:alt-m2@max"));

        // Case-insensitive RM of the active profile deletes it, resets active to None, and rebuilds local to base.
        handle_repl_model_cmd_in(&pdir, "RM alt", Some(&base), None, &mut active, &mut local);
        assert_eq!(active, None);
        assert!(!pdir.join("alt.env").exists());
        assert_eq!((local.as_ref().unwrap().model_name(), &local.as_ref().unwrap().config().protocol), ("yh-ut-base-m1", &model::Protocol::OpenAiCompat));
    }

    #[test]
    fn repl_model_cmd_in_profile_only_local_and_daemon_only_validation() {
        use crate::test_util::TempDir;

        let dir = TempDir::new("yh-repl-prof-only");
        let pdir = dir.join("providers");
        model::save_provider_profile(&pdir, "prof-a", &model::build_profile_env_lines("anthropic", Some("ant-m1"), Some("sk-a"), None, Some("low")).unwrap()).unwrap();
        model::save_provider_profile(&pdir, "prof-b", &model::build_profile_env_lines("openai_compat", Some("cmp-m1"), Some("sk-b"), Some("http://127.0.0.1:9999/v1"), None).unwrap()).unwrap();
        fs::write(pdir.join("broken.env"), "YOHAKU_MODEL_PROTOCOL=bogus\n").unwrap();

        // Profile-only local startup (base = None, local = Some(prof-a)): switching updates live ModelClient.
        let init_cfg = ProviderConfig::from_lookup_with_override(|_| None, &pdir, Some("prof-a")).unwrap();
        let mut active = Some("prof-a".to_owned());
        let mut local = Some(model::ModelClient::new(init_cfg).unwrap());

        handle_repl_model_cmd_in(&pdir, "prof-b", None, None, &mut active, &mut local);
        assert_eq!(active.as_deref(), Some("prof-b"));
        assert_eq!((local.as_ref().unwrap().model_name(), &local.as_ref().unwrap().config().protocol), ("cmp-m1", &model::Protocol::OpenAiCompat));

        handle_repl_model_cmd_in(&pdir, "prof-a:ant-m2 high", None, None, &mut active, &mut local);
        assert_eq!(active.as_deref(), Some("prof-a:ant-m2@high"));
        assert_eq!((local.as_ref().unwrap().model_name(), &local.as_ref().unwrap().config().protocol, local.as_ref().unwrap().config().effort.as_deref()), ("ant-m2", &model::Protocol::Anthropic, Some("high")));

        // Invalid switches & /model default must leave both local ModelClient and active untouched.
        for bad in ["broken", "@", "prof-a@", "prof-a @", "default:", "default"] {
            handle_repl_model_cmd_in(&pdir, bad, None, None, &mut active, &mut local);
            assert_eq!(active.as_deref(), Some("prof-a:ant-m2@high"), "profile-only mutated on {bad:?}");
            assert_eq!((local.as_ref().unwrap().model_name(), &local.as_ref().unwrap().config().protocol), ("ant-m2", &model::Protocol::Anthropic));
        }

        // Daemon-only mode (base = None, local = None) rejects malformed specs without overwriting active.
        let mut d_active = Some("prof-a:ant-m1@low".to_owned());
        let mut d_local: Option<model::ModelClient> = None;
        for bad in ["", "@", "prof-a@", "prof-a @", "default:"] {
            handle_repl_model_cmd_in(&pdir, bad, None, Some("daemon-m1"), &mut d_active, &mut d_local);
            assert_eq!(d_active.as_deref(), Some("prof-a:ant-m1@low"), "daemon-only mutated on {bad:?}");
        }
        handle_repl_model_cmd_in(&pdir, "prof-b @high", None, Some("daemon-m1"), &mut d_active, &mut d_local);
        assert_eq!(d_active.as_deref(), Some("prof-b@high"));
        handle_repl_model_cmd_in(&pdir, "default", None, Some("daemon-m1"), &mut d_active, &mut d_local);
        assert_eq!(d_active, None);
    }

    #[test]
    fn repl_model_cmd_in_rejects_bad_runtime_effort_and_preserves_local_after_profile_only_rm() {
        use crate::test_util::TempDir;

        let dir = TempDir::new("yh-repl-r3");
        let pdir = dir.join("providers");
        model::save_provider_profile(&pdir, "prof-a", &model::build_profile_env_lines("anthropic", Some("ant-m1"), Some("sk-a"), None, Some("low")).unwrap()).unwrap();
        model::save_provider_profile(&pdir, "prof-b", &model::build_profile_env_lines("openai_compat", Some("cmp-m1"), Some("sk-b"), Some("http://127.0.0.1:9999/v1"), None).unwrap()).unwrap();

        // Base-backed local mode: bogus runtime effort leaves active & local untouched; mixed-case effort normalizes.
        let base = mock_provider("http://127.0.0.1:1/v1/chat/completions", "yh-ut-base-m1");
        let mut active = Some("prof-a".to_owned());
        let init_a = ProviderConfig::from_lookup_with_override(|_| None, &pdir, Some("prof-a")).unwrap();
        let mut local = Some(model::ModelClient::new(init_a.clone()).unwrap());
        for bad in ["@bogus", "fast@turbo", "prof-a@nope"] {
            handle_repl_model_cmd_in(&pdir, bad, Some(&base), None, &mut active, &mut local);
            assert_eq!(active.as_deref(), Some("prof-a"), "base-backed mutated on {bad:?}");
            assert_eq!(local.as_ref().unwrap().model_name(), "ant-m1");
        }
        handle_repl_model_cmd_in(&pdir, "default:MixedCaseModel@HIGH", Some(&base), None, &mut active, &mut local);
        assert_eq!((active.as_deref(), local.as_ref().unwrap().model_name(), local.as_ref().unwrap().config().effort.as_deref()), (Some("MixedCaseModel@high"), "MixedCaseModel", Some("high")));
        handle_repl_model_cmd_in(&pdir, "MixedCaseModel@DEFAULT", Some(&base), None, &mut active, &mut local);
        assert_eq!((active.as_deref(), local.as_ref().unwrap().model_name(), local.as_ref().unwrap().config().effort.as_deref()), (Some("MixedCaseModel@default"), "MixedCaseModel", None));

        // Profile-only local mode (base = None, local = Some): bogus effort ignored, and `rm <active>` clears `active` while keeping `local` usable until switched.
        let mut p_active = Some("prof-a".to_owned());
        let mut p_local = Some(model::ModelClient::new(init_a).unwrap());
        for bad in ["@bogus", "fast@turbo"] {
            handle_repl_model_cmd_in(&pdir, bad, None, None, &mut p_active, &mut p_local);
            assert_eq!(p_active.as_deref(), Some("prof-a"), "profile-only mutated on {bad:?}");
            assert_eq!(p_local.as_ref().unwrap().model_name(), "ant-m1");
        }
        handle_repl_model_cmd_in(&pdir, "rm prof-a", None, None, &mut p_active, &mut p_local);
        assert_eq!(p_active, None);
        assert!(!pdir.join("prof-a.env").exists());
        assert_eq!((p_local.as_ref().unwrap().model_name(), &p_local.as_ref().unwrap().config().protocol), ("ant-m1", &model::Protocol::Anthropic));

        // Switching to remaining profile still works cleanly afterwards.
        handle_repl_model_cmd_in(&pdir, "prof-b", None, None, &mut p_active, &mut p_local);
        assert_eq!(p_active.as_deref(), Some("prof-b"));
        assert_eq!((p_local.as_ref().unwrap().model_name(), &p_local.as_ref().unwrap().config().protocol), ("cmp-m1", &model::Protocol::OpenAiCompat));
    }

    #[test]
    fn repl_model_cmd_in_handles_default_effort_shorthand_in_base_and_daemon_modes() {
        use crate::test_util::TempDir;

        let dir = TempDir::new("yh-repl-def-eff");
        let pdir = dir.join("providers");
        model::save_provider_profile(&pdir, "alt", &model::build_profile_env_lines("anthropic", Some("alt-m1"), Some("sk-a"), None, Some("low")).unwrap()).unwrap();
        let base = mock_provider("http://127.0.0.1:1/v1/chat/completions", "yh-ut-base-m1");
        let alt_cfg = ProviderConfig::from_lookup_with_override(|_| None, &pdir, Some("alt:alt-m1@low")).unwrap();

        // Base-backed local mode: default <effort> breaks out to base provider; default default resets; default @bogus preserves state.
        for cmd in ["default high", "default @high", "DEFAULT@HIGH"] {
            let mut active = Some("alt:alt-m1@low".to_owned());
            let mut local = Some(model::ModelClient::new(alt_cfg.clone()).unwrap());
            handle_repl_model_cmd_in(&pdir, cmd, Some(&base), None, &mut active, &mut local);
            assert_eq!(active.as_deref(), Some("@high"), "{cmd}");
            assert_eq!((local.as_ref().unwrap().model_name(), &local.as_ref().unwrap().config().protocol, local.as_ref().unwrap().config().effort.as_deref()), ("yh-ut-base-m1", &model::Protocol::OpenAiCompat, Some("high")), "{cmd}");
        }
        for reset in ["default default", "default @default"] {
            let mut active = Some("alt:alt-m1@low".to_owned());
            let mut local = Some(model::ModelClient::new(alt_cfg.clone()).unwrap());
            handle_repl_model_cmd_in(&pdir, reset, Some(&base), None, &mut active, &mut local);
            assert_eq!(active, None, "{reset}");
            assert_eq!((local.as_ref().unwrap().model_name(), &local.as_ref().unwrap().config().protocol, local.as_ref().unwrap().config().effort.as_deref()), ("yh-ut-base-m1", &model::Protocol::OpenAiCompat, None), "{reset}");
        }
        let mut active = Some("alt:alt-m1@low".to_owned());
        let mut local = Some(model::ModelClient::new(alt_cfg).unwrap());
        handle_repl_model_cmd_in(&pdir, "default @bogus", Some(&base), None, &mut active, &mut local);
        assert_eq!(active.as_deref(), Some("alt:alt-m1@low"));
        assert_eq!((local.as_ref().unwrap().model_name(), &local.as_ref().unwrap().config().protocol), ("alt-m1", &model::Protocol::Anthropic));

        // Daemon-only mode (base = None, local = None).
        for cmd in ["default high", "default @high", "DEFAULT@HIGH"] {
            let mut d_active = Some("alt:alt-m1@low".to_owned());
            let mut d_local: Option<model::ModelClient> = None;
            handle_repl_model_cmd_in(&pdir, cmd, None, Some("daemon-base"), &mut d_active, &mut d_local);
            assert_eq!(d_active.as_deref(), Some("@high"), "daemon {cmd}");
        }
        for reset in ["default default", "default @default"] {
            let mut d_active = Some("alt:alt-m1@low".to_owned());
            let mut d_local: Option<model::ModelClient> = None;
            handle_repl_model_cmd_in(&pdir, reset, None, Some("daemon-base"), &mut d_active, &mut d_local);
            assert_eq!(d_active, None, "daemon {reset}");
        }
        let mut d_active = Some("alt:alt-m1@low".to_owned());
        let mut d_local: Option<model::ModelClient> = None;
        handle_repl_model_cmd_in(&pdir, "default @bogus", None, Some("daemon-base"), &mut d_active, &mut d_local);
        assert_eq!(d_active.as_deref(), Some("alt:alt-m1@low"));
    }

    #[test]
    fn repl_model_cmd_tracked_guards_externally_deleted_profile_until_reset() {
        use crate::test_util::TempDir;

        let dir = TempDir::new("yh-repl-delprof");
        let pdir = dir.join("providers");
        model::save_provider_profile(&pdir, "alt", &model::build_profile_env_lines("anthropic", Some("alt-m1"), Some("sk-a"), None, Some("low")).unwrap()).unwrap();
        let base = mock_provider("http://127.0.0.1:1/v1/chat/completions", "yh-ut-base-m1");

        // Base-backed local mode: tracks `active_profile = Some("alt")`, blocks `@high` after external delete, clears on `default`.
        let mut active: Option<String> = None;
        let mut active_profile: Option<String> = None;
        let mut local = Some(model::ModelClient::new(base.clone()).unwrap());
        handle_repl_model_cmd_tracked(&pdir, "alt", Some(&base), None, &mut active, &mut active_profile, &mut local);
        assert_eq!((active.as_deref(), active_profile.as_deref(), local.as_ref().unwrap().model_name()), (Some("alt"), Some("alt"), "alt-m1"));

        fs::remove_file(pdir.join("alt.env")).unwrap();
        handle_repl_model_cmd_tracked(&pdir, "@high", Some(&base), None, &mut active, &mut active_profile, &mut local);
        assert_eq!((active.as_deref(), active_profile.as_deref(), local.as_ref().unwrap().model_name()), (Some("alt"), Some("alt"), "alt-m1"));
        handle_repl_model_cmd_tracked(&pdir, "list", Some(&base), None, &mut active, &mut active_profile, &mut local);
        assert_eq!((active.as_deref(), active_profile.as_deref()), (Some("alt"), Some("alt")));

        handle_repl_model_cmd_tracked(&pdir, "default", Some(&base), None, &mut active, &mut active_profile, &mut local);
        assert_eq!((active, active_profile, local.as_ref().unwrap().model_name()), (None, None, "yh-ut-base-m1"));

        // Daemon-only mode: same deleted-profile guard blocks `@high` and clears on `default`.
        let mut d_active = Some("alt".to_owned());
        let mut d_prof = Some("alt".to_owned());
        let mut d_local: Option<model::ModelClient> = None;
        handle_repl_model_cmd_tracked(&pdir, "@high", None, Some("daemon-base"), &mut d_active, &mut d_prof, &mut d_local);
        assert_eq!((d_active.as_deref(), d_prof.as_deref()), (Some("alt"), Some("alt")));
        handle_repl_model_cmd_tracked(&pdir, "default", None, Some("daemon-base"), &mut d_active, &mut d_prof, &mut d_local);
        assert_eq!((d_active, d_prof), (None, None));
    }
}
