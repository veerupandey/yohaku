use anyhow::{bail, Context, Result};
use base64::Engine;
use clap::{Parser, Subcommand};
use serde_json::json;
use std::{
    fs,
    io::{self, BufRead, Read, Write},
    path::{Path, PathBuf},
    sync::{atomic::AtomicBool, Arc},
};
use yohaku::{
    agent::{self, AgentOptions},
    chrome_cdp, connect, daemon, handoff,
    model::{ModelClient, ProviderConfig},
    schedule, secrets,
    session::{self, SessionPaths},
    setup,
};

#[derive(Parser)]
#[command(
    version,
    about = "Yohaku — lean Freehand autonomous agent harness for macOS, Linux, and Windows"
)]
struct Cli {
    /// Directory for sessions, memory, skills, chrome-profile, and daemon state.
    #[arg(long, env = "YOHAKU_STATE_DIR", global = true)]
    state_dir: Option<PathBuf>,

    /// Explicit signed-in Chrome CDP URL (ws:// or http://).
    #[arg(long, env = "YOHAKU_CHROME_CDP_URL", global = true)]
    chrome_cdp: Option<String>,

    /// Chrome user data directory containing DevToolsActivePort.
    #[arg(long, env = "YOHAKU_CHROME_DATA_DIR", global = true)]
    chrome_data_dir: Option<PathBuf>,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Interactive chat or one-shot prompt (auto-uses running daemon if available).
    Chat {
        /// Session name (persists workspace, history, memory, and background browsers).
        #[arg(short, long, default_value = "default")]
        session: String,
        /// Send a single prompt and print the reply. Use '-' to read stdin.
        #[arg(short, long)]
        prompt: Option<String>,
        /// Attach one or more image files to the prompt.
        #[arg(short, long)]
        image: Vec<PathBuf>,
        /// Print full JSON output (for scripts).
        #[arg(long)]
        json: bool,
    },
    /// Interactive 60-second setup wizard (provider, Telegram, browser, background service).
    Setup,
    /// Manage the always-on background service (launchd / systemd / Windows Task Scheduler).
    Service {
        /// Action: install, uninstall, start, stop, status, logs.
        action: String,
    },
    /// Run 1-second health diagnostics across provider, daemon, Telegram, Chrome CDP, and tools.
    Doctor,
    /// Check for or install the latest Yohaku release for this OS/arch.
    Upgrade {
        /// Only check if a newer release is available without installing.
        #[arg(long)]
        check: bool,
    },
    /// Run the daemon (loopback TCP + built-in Telegram poller when TELEGRAM_BOT_TOKEN is set).
    Serve {
        /// Local TCP port to bind (0 = ephemeral port recorded in daemon.json).
        #[arg(long, default_value_t = 0)]
        port: u16,
        /// Disable built-in Telegram polling even if TELEGRAM_BOT_TOKEN is set.
        #[arg(long)]
        no_telegram: bool,
    },
    /// Launch (or reuse) Yohaku's persistent signed-in Chrome profile with CDP enabled.
    Browser {
        #[arg(long, default_value_t = 9222)]
        port: u16,
        #[arg(long)]
        headless: bool,
        /// Optional URL to open.
        url: Option<String>,
    },
    /// Guided 1-command onboarding for browser, gmail, linkedin, or 1password.
    Connect {
        /// Service to connect: browser, gmail, linkedin, 1password.
        service: String,
        #[arg(long, default_value_t = 9222)]
        port: u16,
    },
    /// Manage blind secrets (Keychain / DPAPI / 1Password op:// / chmod 600 vault; never sent to LLM).
    Secret {
        #[command(subcommand)]
        action: SecretAction,
    },
    /// Start a 1-time phone/web handoff link (secret-drop or live browser).
    Handoff {
        /// Mode: 'secret' or 'browser'.
        mode: String,
        /// Secret name (required when mode is 'secret').
        name: Option<String>,
        #[arg(long)]
        cdp: Option<String>,
        #[arg(long, default_value_t = 300)]
        ttl: u64,
        #[arg(long)]
        local_only: bool,
    },
    /// List saved sessions, newest first.
    Sessions,
    /// List self-learned skill playbooks in <state_dir>/skills.
    Skills,
    /// Reset a session's conversation history and meter (keeps workspace files).
    Reset {
        #[arg(default_value = "default")]
        session: String,
    },
    /// Print token, cache, wall-time, and cost meter for a session.
    Meter {
        #[arg(default_value = "default")]
        session: String,
    },
    /// Show the discovered signed-in Chrome CDP endpoint (if any).
    Cdp,
    /// React to the latest Telegram message in this session with an emoji.
    React {
        /// Emoji to react with (e.g. 👀, 👍, 🔥, ⚡, 🤔, 👨‍💻, 🎉, 🙏, 🫡).
        emoji: String,
        #[arg(short, long, env = "YOHAKU_SESSION", default_value = "telegram")]
        session: String,
    },
    /// Send a brief mid-task progress update to Telegram without ending the current turn.
    Notify {
        text: String,
        #[arg(short, long, env = "YOHAKU_SESSION", default_value = "telegram")]
        session: String,
    },
    /// Manage proactive scheduled tasks and reminders (<state_dir>/schedules.json).
    Schedule {
        #[command(subcommand)]
        action: ScheduleAction,
    },
}

#[derive(Subcommand)]
enum ScheduleAction {
    /// List scheduled jobs.
    List,
    /// Add a one-shot (--in) or recurring (--every) scheduled prompt.
    Add {
        /// Prompt to run when the schedule fires.
        prompt: String,
        /// Optional job ID (auto-generated if omitted).
        #[arg(long)]
        id: Option<String>,
        /// Session to run in (default: telegram).
        #[arg(short, long, env = "YOHAKU_SESSION", default_value = "telegram")]
        session: String,
        /// Delay before first run (e.g. 30s, 15m, 2h, 1d).
        #[arg(long = "in", value_name = "DURATION")]
        in_dur: Option<String>,
        /// Repeat interval (e.g. 1h, 24h, 7d).
        #[arg(long, value_name = "DURATION")]
        every: Option<String>,
    },
    /// Remove a scheduled job by ID.
    Remove { id: String },
}

#[derive(Subcommand)]
enum SecretAction {
    /// Save a blind secret (reads hidden TTY prompt, or stdin with --stdin).
    Set {
        name: String,
        #[arg(long)]
        stdin: bool,
    },
    /// List stored secret env var names (never prints values).
    List,
    /// Delete a stored secret.
    Delete { name: String },
}

fn main() -> Result<()> {
    session::load_config_env();
    let cli = Cli::parse();
    let state_dir = cli.state_dir.unwrap_or_else(session::default_state_dir);
    let options = AgentOptions {
        chrome_cdp: cli.chrome_cdp,
        chrome_data_dir: cli.chrome_data_dir,
        ..AgentOptions::default()
    };

    match cli.command {
        Some(Command::Setup) => setup::run_setup(&state_dir),
        Some(Command::Service { action }) => setup::service_cmd(&state_dir, &action),
        Some(Command::Doctor) => setup::run_doctor(&state_dir),
        Some(Command::Upgrade { check }) => setup::run_upgrade(&state_dir, check),
        Some(Command::Browser { port, headless, url }) => {
            let ep = chrome_cdp::launch_browser(&state_dir, port, headless, url.as_deref())?;
            println!("ws:      {}", ep.ws_url);
            println!("http:    {}", ep.http_url);
            println!("profile: {}", state_dir.join("chrome-profile").display());
            Ok(())
        }
        Some(Command::Connect { service, port }) => connect::run(&state_dir, &service, port),
        Some(Command::Secret { action }) => match action {
            SecretAction::Set { name, stdin } => {
                let value = if stdin {
                    let mut buf = String::new();
                    io::stdin().read_to_string(&mut buf)?;
                    buf
                } else {
                    connect::read_hidden(&format!("Secret value for {name}: "))?
                };
                let norm = secrets::set(&state_dir, &name, &value)?;
                println!("Saved blind secret {}", secrets::env_var_name(&norm));
                Ok(())
            }
            SecretAction::List => {
                let names = secrets::list_names(&state_dir);
                if names.is_empty() {
                    println!("No blind secrets stored.");
                } else {
                    for n in names {
                        println!("{}", secrets::env_var_name(&n));
                    }
                }
                Ok(())
            }
            SecretAction::Delete { name } => {
                if secrets::delete(&state_dir, &name)? {
                    println!("Deleted secret {name}.");
                } else {
                    println!("Secret '{name}' not found.");
                }
                Ok(())
            }
        },
        Some(Command::Handoff {
            mode,
            name,
            cdp,
            ttl,
            local_only,
        }) => {
            let session = handoff::start(
                &state_dir,
                &mode,
                name.as_deref(),
                cdp.as_deref(),
                ttl,
                local_only,
            )?;
            println!(
                "{}",
                json!({
                    "url": session.url,
                    "mode": session.mode,
                    "expires_in_s": session.expires_in_s,
                })
            );
            let _ = io::stdout().flush();
            let outcome = session.wait();
            if outcome == "expired" {
                std::process::exit(124);
            }
            Ok(())
        }
        Some(Command::Sessions) => {
            for name in session::list_sessions(&state_dir)? {
                println!("{name}");
            }
            Ok(())
        }
        Some(Command::Skills) => {
            let skills = session::list_skills(&state_dir);
            if skills.is_empty() {
                println!("No skills learned yet ({})", state_dir.join("skills").display());
            } else {
                for name in skills {
                    println!("{name}");
                }
            }
            Ok(())
        }
        Some(Command::Reset { session }) => {
            if daemon::call(&state_dir, &json!({"action": "reset", "session": session})).is_err() {
                let paths = SessionPaths::from_root(&state_dir, &session);
                paths.ensure_dirs()?;
                paths.reset()?;
            }
            println!("Reset session '{session}'.");
            Ok(())
        }
        Some(Command::Meter { session }) => {
            let paths = SessionPaths::from_root(&state_dir, &session);
            println!("{}: {}", paths.session_id, paths.load_meter().summary_line());
            Ok(())
        }
        Some(Command::Cdp) => {
            match chrome_cdp::discover(
                Some(&state_dir),
                options.chrome_cdp.as_deref(),
                options.chrome_data_dir.as_deref(),
            ) {
                Some(ep) => {
                    println!("ws:   {}", ep.ws_url);
                    println!("http: {}", ep.http_url);
                }
                None => println!("No active Chrome CDP endpoint found."),
            }
            Ok(())
        }
        Some(Command::React { emoji, session }) => {
            let res = daemon::call(
                &state_dir,
                &json!({"action": "react", "session": session, "emoji": emoji}),
            )?;
            println!("{res}");
            Ok(())
        }
        Some(Command::Notify { text, session }) => {
            let res = daemon::call(
                &state_dir,
                &json!({"action": "notify", "session": session, "text": text}),
            )?;
            println!("{res}");
            Ok(())
        }
        Some(Command::Schedule { action }) => match action {
            ScheduleAction::List => {
                let jobs = schedule::load(&state_dir);
                println!("{}", schedule::format_summary(&jobs));
                Ok(())
            }
            ScheduleAction::Add {
                prompt,
                id,
                session,
                in_dur,
                every,
            } => {
                let in_s = in_dur.as_deref().map(schedule::parse_duration_s).transpose()?;
                let every_s = every.as_deref().map(schedule::parse_duration_s).transpose()?;
                let job = schedule::add(&state_dir, id.as_deref(), &session, &prompt, in_s, every_s)?;
                println!("{}", serde_json::to_string_pretty(&job)?);
                Ok(())
            }
            ScheduleAction::Remove { id } => {
                if schedule::remove(&state_dir, &id)? {
                    println!("Removed schedule '{id}'.");
                } else {
                    println!("Schedule '{id}' not found.");
                }
                Ok(())
            }
        },
        Some(Command::Serve { port, no_telegram }) => {
            let provider = ProviderConfig::from_env()?;
            daemon::serve(state_dir, port, provider, options, !no_telegram)
        }
        Some(Command::Chat {
            session,
            prompt,
            image,
            json,
        }) => run_chat(&state_dir, &session, prompt, &image, json, &options),
        None => {
            // Auto-launch 60-second setup wizard on first run if no provider or daemon is configured.
            if daemon::call(&state_dir, &json!({"action": "ping"})).is_err()
                && ProviderConfig::from_env().is_err()
            {
                setup::run_setup(&state_dir)?;
                session::load_config_env();
            }
            run_chat(&state_dir, "default", None, &[], false, &options)
        }
    }
}

fn run_chat(
    state_dir: &Path,
    session_name: &str,
    prompt: Option<String>,
    images: &[PathBuf],
    as_json: bool,
    options: &AgentOptions,
) -> Result<()> {
    let image_urls: Vec<String> = images
        .iter()
        .map(|p| encode_image_data_url(p))
        .collect::<Result<_>>()?;

    let daemon_info = daemon::call(state_dir, &json!({"action": "ping"})).ok();
    let local_model = if daemon_info.is_none() {
        let provider = ProviderConfig::from_env()?;
        Some((provider.model.clone(), ModelClient::new(provider)?))
    } else {
        None
    };
    let paths = SessionPaths::from_root(state_dir, session_name);
    paths.ensure_dirs()?;
    let cancel = Arc::new(AtomicBool::new(false));

    let send_turn = |text: &str, imgs: Vec<String>| -> Result<serde_json::Value> {
        if daemon_info.is_some() {
            daemon::call(
                state_dir,
                &json!({"action": "say", "session": paths.session_id, "text": text, "images": imgs}),
            )
        } else {
            let (_, model) = local_model.as_ref().unwrap();
            let out = agent::run_turn(model, &paths, options, text, imgs, &cancel, |status| {
                eprint!("\r\x1b[2K[{status}]");
                let _ = io::stderr().flush();
            })?;
            eprint!("\r\x1b[2K");
            Ok(serde_json::to_value(out)?)
        }
    };

    if let Some(raw_prompt) = prompt {
        let text = if raw_prompt == "-" {
            let mut buf = String::new();
            io::stdin().read_to_string(&mut buf)?;
            buf
        } else {
            raw_prompt
        };
        let out = send_turn(&text, image_urls)?;
        if as_json {
            println!("{}", serde_json::to_string_pretty(&out)?);
        } else {
            println!("{}", out["reply"].as_str().unwrap_or(""));
            for file in out["files"].as_array().into_iter().flatten() {
                if let Some(f) = file.as_str() {
                    eprintln!("[outbox] {f}");
                }
            }
        }
        return Ok(());
    }

    let model_label = daemon_info
        .as_ref()
        .and_then(|d| d["model"].as_str())
        .or_else(|| local_model.as_ref().map(|(m, _)| m.as_str()))
        .unwrap_or("unknown");
    let mode = if daemon_info.is_some() { "daemon" } else { "local" };
    eprintln!(
        "Yohaku ({model_label}, {mode}, session '{}') — workspace: {}",
        paths.session_id,
        paths.workspace.display()
    );
    eprintln!("Commands: /reset, /meter, /quit");

    let stdin = io::stdin();
    let mut stdout = io::stdout();
    let mut pending_images = image_urls;
    for line in stdin.lock().lines() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        match trimmed {
            "/quit" | "/exit" => break,
            "/reset" => {
                if daemon_info.is_some() {
                    let _ = daemon::call(state_dir, &json!({"action": "reset", "session": paths.session_id}));
                } else {
                    paths.reset()?;
                }
                eprintln!("Session '{}' reset.", paths.session_id);
                continue;
            }
            "/meter" => {
                eprintln!("{}", paths.load_meter().summary_line());
                continue;
            }
            _ => {}
        }
        let imgs = std::mem::take(&mut pending_images);
        let out = send_turn(trimmed, imgs)?;
        writeln!(stdout, "\n{}\n", out["reply"].as_str().unwrap_or(""))?;
        for file in out["files"].as_array().into_iter().flatten() {
            if let Some(f) = file.as_str() {
                eprintln!("[outbox] {f}");
            }
        }
        stdout.flush()?;
    }
    Ok(())
}

fn encode_image_data_url(path: &Path) -> Result<String> {
    let bytes = fs::read(path).with_context(|| format!("read image {}", path.display()))?;
    let mime = match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        _ => bail!("unsupported image format: {}", path.display()),
    };
    let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
    Ok(format!("data:{mime};base64,{b64}"))
}
