use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use serde_json::json;
use std::{
    fs,
    io::{self, BufRead, IsTerminal, Read, Write},
    path::{Path, PathBuf},
    sync::{atomic::{AtomicBool, Ordering}, Arc},
    thread,
    time::Duration,
};
use yohaku::{
    agent::{self, AgentOptions},
    chrome_cdp, daemon, handoff, memory,
    model::{self, ModelClient, ProviderConfig},
    schedule, secrets,
    session::{self, SessionPaths},
    setup,
};

#[derive(Parser)]
#[command(version, about = "Yohaku — autonomous host agent")]
struct Cli {
    #[arg(long, env = "YOHAKU_STATE_DIR", global = true)] state_dir: Option<PathBuf>,
    #[arg(long, env = "YOHAKU_CHROME_CDP_URL", global = true)] chrome_cdp: Option<String>,
    #[arg(long, env = "YOHAKU_CHROME_DATA_DIR", global = true)] chrome_data_dir: Option<PathBuf>,
    #[command(subcommand)] command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    Chat {
        #[arg(short, long, default_value = "default")] session: String,
        #[arg(short, long)] prompt: Option<String>,
        #[arg(short, long)] image: Vec<PathBuf>,
        #[arg(long)] fresh: bool,
        #[arg(long)] model: Option<String>,
        #[arg(long)] max_rounds: Option<usize>,
        #[arg(long)] json: bool,
    },
    Setup,
    Service { action: String },
    Doctor,
    Serve { #[arg(long, default_value_t = 0)] port: u16, #[arg(long)] no_telegram: bool },
    Browser {
        #[arg(long, default_value_t = 9222)] port: u16,
        #[arg(long)] profile: Option<String>,
        #[arg(long)] headless: bool,
        #[arg(long)] json: bool,
        url: Option<String>,
    },
    Secret { #[command(subcommand)] action: SecretAction },
    Handoff {
        /// "browser" or "secret"
        mode: String,
        /// Secret name (secret mode) or tab URL/title/ID filter (browser mode)
        name: Option<String>,
        #[arg(short, long, env = "YOHAKU_SESSION")] session: Option<String>,
        #[arg(long)] cdp: Option<String>,
        #[arg(long, default_value_t = 300)] ttl: u64,
        #[arg(long)] local_only: bool,
    },
    Sessions,
    Skills,
    Memory { #[command(subcommand)] action: Option<MemoryAction> },
    Reset { #[arg(default_value = "default")] session: String },
    Stop { session: Option<String>, #[arg(long)] all: bool },
    Meter { #[arg(default_value = "default")] session: String },
    Cdp,
    React { emoji: String, #[arg(short, long, env = "YOHAKU_SESSION", default_value = "telegram")] session: String },
    Notify { text: Option<String>, #[arg(short = 'f', long = "file")] files: Vec<PathBuf>, #[arg(short, long, env = "YOHAKU_SESSION", default_value = "telegram")] session: String },
    Schedule { #[command(subcommand)] action: ScheduleAction },
}

#[derive(Subcommand)]
enum ScheduleAction {
    List,
    Add {
        prompt: String,
        #[arg(long)] id: Option<String>,
        #[arg(short, long, env = "YOHAKU_SESSION", default_value = "telegram")] session: String,
        #[arg(long = "in", value_name = "DURATION")] in_dur: Option<String>,
        #[arg(long, value_name = "DURATION")] every: Option<String>,
    },
    Remove { id: String },
}

#[derive(Subcommand)]
enum SecretAction { Set { name: String, #[arg(long)] stdin: bool }, List, Delete { name: String } }

#[derive(Subcommand)]
enum MemoryAction { Show { #[arg(short, long, default_value = "default")] session: String }, Consolidate { #[arg(short, long)] session: Option<String> } }

fn main() -> Result<()> {
    session::load_config_env();
    let cli = Cli::parse();
    let state_dir = cli.state_dir.unwrap_or_else(session::default_state_dir);
    let options = AgentOptions { chrome_cdp: cli.chrome_cdp, chrome_data_dir: cli.chrome_data_dir, ..AgentOptions::default() };

    match cli.command {
        Some(Command::Setup) => setup::run_setup(&state_dir),
        Some(Command::Service { action }) => setup::service_cmd(&state_dir, &action),
        Some(Command::Doctor) => setup::run_doctor(&state_dir),
        Some(Command::Browser { port, profile, headless, json: as_json, url }) => {
            let l = chrome_cdp::launch_browser_with_profile(&state_dir, profile.as_deref(), port, headless, url.as_deref())?;
            if as_json { println!("{}", serde_json::to_string_pretty(&json!({"ws_url": l.endpoints.ws_url, "http_url": l.endpoints.http_url, "profile": l.profile_dir, "pid": l.pid}))?); }
            else { println!("ws:      {}\nhttp:    {}\nprofile: {}", l.endpoints.ws_url, l.endpoints.http_url, l.profile_dir.display()); }
            Ok(())
        }
        Some(Command::Secret { action }) => match action {
            SecretAction::Set { name, stdin } => {
                let val = if stdin { let mut b = String::new(); io::stdin().read_to_string(&mut b)?; b } else { setup::read_hidden(&format!("Secret value for {name}: "))? };
                println!("Saved blind secret {}", secrets::env_var_name(&secrets::set(&state_dir, &name, &val)?));
                Ok(())
            }
            SecretAction::List => {
                let names = secrets::list_names(&state_dir);
                if names.is_empty() { println!("No blind secrets stored."); } else { for n in names { println!("{}", secrets::env_var_name(&n)); } }
                Ok(())
            }
            SecretAction::Delete { name } => { println!("{}", if secrets::delete(&state_dir, &name)? { format!("Deleted secret {name}.") } else { format!("Secret '{name}' not found.") }); Ok(()) }
        },
        Some(Command::Handoff { mode, name, session, cdp, ttl, local_only }) => {
            if !local_only {
                if let Ok(res) = daemon::call(&state_dir, &json!({"action": "handoff", "mode": mode, "name": name, "session": session, "cdp": cdp, "ttl": ttl})) {
                    if res["ready"].as_bool() == Some(true) {
                        println!("{}", json!({"url": res["url"], "mode": res["mode"], "expires_in_s": res["expires_in_s"]}));
                        return Ok(());
                    }
                }
            }
            let s = handoff::start(&state_dir, &mode, name.as_deref(), cdp.as_deref(), ttl, local_only)?;
            println!("{}", json!({"url": s.url, "mode": s.mode, "expires_in_s": s.expires_in_s}));
            let _ = io::stdout().flush();
            if s.wait() == "expired" { std::process::exit(124); }
            Ok(())
        }
        Some(Command::Sessions) => { for n in session::list_sessions(&state_dir)? { println!("{n}"); } Ok(()) }
        Some(Command::Skills) => { for n in session::list_skills(&state_dir) { println!("{n}"); } Ok(()) }
        Some(Command::Memory { action }) => match action.unwrap_or(MemoryAction::Show { session: "default".into() }) {
            MemoryAction::Show { session } => { println!("{}", memory::format_memory_overview(&state_dir, &session)); Ok(()) }
            MemoryAction::Consolidate { session } => {
                let out = daemon::call(&state_dir, &json!({"action": "consolidate", "session": session}))
                    .map(|r| r["summary"].as_str().unwrap_or("Done.").to_owned())
                    .or_else(|_| memory::consolidate(&state_dir, &ProviderConfig::from_env()?, &options, session.as_deref(), &[], "manual", None))?;
                println!("{out}");
                Ok(())
            }
        },
        Some(Command::Reset { session }) => {
            if daemon::call(&state_dir, &json!({"action": "reset", "session": session})).is_err() {
                let p = SessionPaths::from_root(&state_dir, &session);
                p.ensure_dirs()?; p.reset()?;
            }
            println!("Reset session '{session}'.");
            Ok(())
        }
        Some(Command::Stop { session, all }) => {
            let res = daemon::call(&state_dir, &json!({"action": "stop", "session": session.unwrap_or_else(|| "default".into()), "all": all}))?;
            let list = session::str_array(&res["cancelled"]);
            println!("{}", if list.is_empty() { "Nothing is running.".into() } else { format!("Stopped: {}", list.join(", ")) });
            Ok(())
        }
        Some(Command::Meter { session }) => { let p = SessionPaths::from_root(&state_dir, &session); println!("{}: {}", p.session_id, p.load_meter().summary_line()); Ok(()) }
        Some(Command::Cdp) => {
            println!("{}", chrome_cdp::discover(Some(&state_dir), options.chrome_cdp.as_deref(), options.chrome_data_dir.as_deref()).map_or_else(|| "No active Chrome CDP endpoint found.".into(), |ep| format!("ws:   {}\nhttp: {}", ep.ws_url, ep.http_url)));
            Ok(())
        }
        Some(Command::React { emoji, session }) => { println!("{}", daemon::call(&state_dir, &json!({"action": "react", "session": session, "emoji": emoji}))?); Ok(()) }
        Some(Command::Notify { text, files, session }) => {
            let (text, cwd) = (text.unwrap_or_default(), std::env::current_dir()?);
            anyhow::ensure!(!text.trim().is_empty() || !files.is_empty(), "provide a message or at least one --file");
            let resolved: Vec<String> = files.into_iter().map(|p| {
                let f = cwd.join(p);
                anyhow::ensure!(f.is_file() && std::fs::File::open(&f).is_ok(), "not a readable file: {}", f.display());
                Ok(f.to_str().context("non-UTF-8 file path")?.to_owned())
            }).collect::<Result<_>>()?;
            println!("{}", daemon::call(&state_dir, &json!({"action": "notify", "session": session, "text": text, "files": resolved}))?);
            Ok(())
        }
        Some(Command::Schedule { action }) => match action {
            ScheduleAction::List => { println!("{}", schedule::format_summary(&schedule::load(&state_dir))); Ok(()) }
            ScheduleAction::Add { prompt, id, session, in_dur, every } => {
                println!("{}", serde_json::to_string_pretty(&schedule::add(&state_dir, id.as_deref(), &session, &prompt, in_dur.as_deref().map(schedule::parse_duration_s).transpose()?, every.as_deref().map(schedule::parse_duration_s).transpose()?)?)?);
                Ok(())
            }
            ScheduleAction::Remove { id } => { println!("{}", if schedule::remove(&state_dir, &id)? { format!("Removed schedule '{id}'.") } else { format!("Schedule '{id}' not found.") }); Ok(()) }
        },
        Some(Command::Serve { port, no_telegram }) => daemon::serve(state_dir, port, ProviderConfig::from_env()?, options, !no_telegram),
        Some(Command::Chat { session, prompt, image, fresh, model, max_rounds, json }) => run_chat(&state_dir, &session, prompt, &image, fresh, model.as_deref(), max_rounds, json, &options),
        None => {
            if daemon::call(&state_dir, &json!({"action": "ping"})).is_err() && ProviderConfig::from_env().is_err() {
                setup::run_setup(&state_dir)?;
                session::load_config_env();
            }
            run_chat(&state_dir, "default", None, &[], false, None, None, false, &options)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_chat(state_dir: &Path, session_name: &str, prompt: Option<String>, images: &[PathBuf], fresh: bool, model_ov: Option<&str>, max_rounds: Option<usize>, as_json: bool, options: &AgentOptions) -> Result<()> {
    let image_urls: Vec<String> = images.iter().map(|p| {
        let b = fs::read(p).with_context(|| format!("read {}", p.display()))?;
        model::encode_image_bytes(&b, &p.to_string_lossy(), "").with_context(|| format!("unsupported image: {}", p.display()))
    }).collect::<Result<_>>()?;
    let daemon_info = daemon::call(state_dir, &json!({"action": "ping"})).ok();
    let local_model = if daemon_info.is_none() {
        let p = ProviderConfig::from_env_with_override(model_ov)?;
        let client = ModelClient::new(p.clone())?;
        Some((p, client))
    } else { None };
    let mut local_opts = options.clone();
    if let Some(cap) = max_rounds { local_opts.max_rounds = cap.clamp(1, 1000); }
    let paths = SessionPaths::from_root(state_dir, session_name);
    paths.ensure_dirs()?;
    let parent_session = session::env_str("YOHAKU_SESSION").map(|s| session::sanitize_session_id(&s)).filter(|p| p != &paths.session_id);
    let (cancel, mut pending_fresh, is_tty) = (Arc::new(AtomicBool::new(false)), fresh, io::stderr().is_terminal() && !as_json);

    let mut send_turn = |text: &str, imgs: Vec<String>| -> Result<serde_json::Value> {
        let do_fresh = std::mem::take(&mut pending_fresh);
        if daemon_info.is_some() {
            let done = Arc::new(AtomicBool::new(false));
            let spin = is_tty.then(|| {
                let d = done.clone();
                thread::spawn(move || {
                    for i in 0usize.. {
                        if d.load(Ordering::Relaxed) { break; }
                        eprint!("\r\x1b[2K[thinking{}]", [".", "..", "..."][i % 3]);
                        let _ = io::stderr().flush();
                        thread::sleep(Duration::from_millis(350));
                    }
                    eprint!("\r\x1b[2K");
                    let _ = io::stderr().flush();
                })
            });
            let res = daemon::call(state_dir, &json!({"action": "say", "session": paths.session_id, "text": text, "images": imgs, "parent_session": parent_session, "model": model_ov, "max_rounds": max_rounds, "fresh": do_fresh}));
            done.store(true, Ordering::Relaxed);
            if let Some(h) = spin { let _ = h.join(); }
            res
        } else {
            if do_fresh { paths.reset()?; }
            let out = agent::run_turn(&local_model.as_ref().unwrap().1, &paths, &local_opts, text, &imgs, &cancel, |s| {
                if is_tty { eprint!("\r\x1b[2K[{s}]"); let _ = io::stderr().flush(); }
            })?;
            if is_tty { eprint!("\r\x1b[2K"); let _ = io::stderr().flush(); }
            Ok(serde_json::to_value(out)?)
        }
    };

    if let Some(raw) = prompt {
        let text = if raw == "-" { let mut b = String::new(); io::stdin().read_to_string(&mut b)?; b } else { raw };
        let out = send_turn(&text, image_urls)?;
        if as_json { println!("{}", serde_json::to_string_pretty(&out)?); } else {
            println!("{}", out["reply"].as_str().unwrap_or(""));
            for f in session::str_array(&out["files"]) { eprintln!("[outbox] {f}"); }
        }
        return Ok(());
    }

    let label = model_ov.or_else(|| daemon_info.as_ref().and_then(|d| d["model"].as_str())).or_else(|| local_model.as_ref().map(|(p, _)| p.model.as_str())).unwrap_or("unknown");
    eprintln!("Yohaku ({label}, {}, session '{}') — {}\nCommands: /reset, /memory, /consolidate, /meter, /sessions, /skills, /cdp, /quit", if daemon_info.is_some() { "daemon" } else { "local" }, paths.session_id, paths.workspace.display());
    let (stdin, mut stdout, prompt_tty) = (io::stdin(), io::stdout(), io::stdin().is_terminal() && io::stdout().is_terminal());
    let (mut pending_images, mut line) = (image_urls, String::new());
    loop {
        if prompt_tty { print!("> "); stdout.flush()?; }
        line.clear();
        if stdin.lock().read_line(&mut line)? == 0 { break; }
        let trimmed = line.trim();
        if trimmed.is_empty() { continue; }
        match trimmed {
            "/quit" | "/exit" => break,
            "/reset" => { if daemon_info.is_some() { let _ = daemon::call(state_dir, &json!({"action": "reset", "session": paths.session_id})); } else { paths.reset()?; } eprintln!("Session '{}' reset.", paths.session_id); continue; }
            "/meter" => { eprintln!("{}", paths.load_meter().summary_line()); continue; }
            "/memory" => { eprintln!("{}", memory::format_memory_overview(state_dir, &paths.session_id)); continue; }
            "/consolidate" => {
                let msg = if daemon_info.is_some() {
                    daemon::call(state_dir, &json!({"action": "consolidate", "session": paths.session_id})).map(|v| v["summary"].as_str().unwrap_or("Done.").to_owned())
                } else {
                    local_model.as_ref().map(|(p, _)| p).context("missing local provider")
                        .and_then(|cfg| memory::consolidate(state_dir, cfg, &local_opts, Some(&paths.session_id), &[], "manual", None))
                }.unwrap_or_else(|e| format!("Consolidate error: {e:#}"));
                eprintln!("{msg}");
                continue;
            }
            "/sessions" => { eprintln!("{}", session::list_sessions(state_dir)?.join(", ")); continue; }
            "/skills" => { eprintln!("{}", session::list_skills(state_dir).join(", ")); continue; }
            "/cdp" => { eprintln!("{}", chrome_cdp::discover(Some(state_dir), options.chrome_cdp.as_deref(), options.chrome_data_dir.as_deref()).map_or_else(|| "No active Chrome CDP endpoint.".into(), |e| format!("CDP: {}", e.ws_url))); continue; }
            _ => {}
        }
        let out = send_turn(trimmed, std::mem::take(&mut pending_images))?;
        writeln!(stdout, "\n{}\n", out["reply"].as_str().unwrap_or(""))?;
        for f in session::str_array(&out["files"]) { eprintln!("[outbox] {f}"); }
        stdout.flush()?;
    }
    Ok(())
}
