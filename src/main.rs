use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use serde_json::json;
use std::{
    fs,
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
    time::Duration,
};
use yohaku::{
    agent::{self, AgentOptions},
    chrome_cdp,
    cli::{self as chat_cli, abs_path, read_stdin_all, ChatArgs},
    config, control, daemon,
    events::{self, Event, Origin},
    handoff, memory,
    model::ProviderConfig,
    schedule, secrets,
    session::{self, SessionPaths},
    setup, telegram,
};

#[derive(Parser)]
#[command(version, about = "Yohaku — autonomous host agent")]
struct Cli {
    #[arg(long, env = "YOHAKU_STATE_DIR", global = true, help_heading = "Global Options")] state_dir: Option<PathBuf>,
    #[arg(long, env = "YOHAKU_CHROME_CDP_URL", global = true, help_heading = "Global Options")] chrome_cdp: Option<String>,
    #[arg(long, env = "YOHAKU_CHROME_DATA_DIR", global = true, help_heading = "Global Options")] chrome_data_dir: Option<PathBuf>,
    #[arg(short = 'w', long, value_name = "DIR", help_heading = "Chat Options")] workspace: Option<PathBuf>,
    #[command(subcommand)] command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    Chat(ChatArgs),
    #[command(about = "List and resume a recent session interactively")]
    Resume { #[arg(help = "Optional session name or keyword filter")] query: Option<String> },
    #[command(about = "Configure provider, Telegram, browser, or background service")]
    Setup {
        #[arg(long, value_name = "model|telegram|browser|service", help = "Run only specific setup section(s)")] only: Option<String>,
        #[arg(long, help = "Show advanced options such as reasoning effort and permission flags")] advanced: bool,
    },
    #[command(about = "Connect, pair, inspect, or unpair your Telegram bot")]
    Telegram { #[arg(help = "Optional action: status, unpair")] action: Option<String> },
    Service { action: String },
    Doctor { #[arg(long, help = "Run explicit zero-token live model & Telegram checks")] live: bool },
    #[command(about = "Show or manage saved model provider profiles")] Model { #[command(subcommand)] action: Option<ModelAction> },
    Serve { #[arg(long, default_value_t = 0)] port: u16, #[arg(long)] no_telegram: bool },
    Browser {
        #[arg(long, default_value_t = 9222)] port: u16, #[arg(long)] profile: Option<String>, #[arg(long)] headless: bool,
        #[arg(long)] all: bool, #[arg(long)] json: bool, target: Option<String>, extra: Option<String>,
    },
    Secret { #[command(subcommand)] action: SecretAction },
    Handoff {
        mode: String, name: Option<String>, #[arg(long = "opt")] opts: Vec<String>,
        #[arg(short, long, env = "YOHAKU_SESSION")] session: Option<String>, #[arg(long)] cdp: Option<String>,
        #[arg(long)] ttl: Option<u64>, #[arg(long)] local_only: bool,
    },
    See { files: Vec<PathBuf>, #[arg(short, long)] note: Option<String>, #[arg(short, long, env = "YOHAKU_SESSION", default_value = "default")] session: String },
    Emit { text: Option<String>, #[arg(short, long, env = "YOHAKU_SESSION", default_value = "default")] session: String, #[arg(long, default_value = "shell")] from: String, #[arg(short = 'f', long = "file")] files: Vec<PathBuf> },
    Status { #[arg(short, long)] session: Option<String>, #[arg(long)] json: bool },
    Tail { #[arg(short, long)] session: Option<String>, #[arg(short = 'n', long, default_value_t = 30)] limit: usize },
    Sessions { #[arg(help = "Optional name or keyword filter")] query: Option<String> },
    Skills, Cdp,
    Memory { #[command(subcommand)] action: Option<MemoryAction> },
    Reset { #[arg(default_value = "default")] session: String },
    Stop { session: Option<String>, #[arg(long)] all: bool },
    Meter { #[arg(default_value = "default")] session: String },
    React { emoji: String, #[arg(short, long, env = "YOHAKU_SESSION", default_value = "telegram")] session: String },
    Notify { text: Option<String>, #[arg(short = 'f', long = "file")] files: Vec<PathBuf>, #[arg(short, long, env = "YOHAKU_SESSION", default_value = "telegram")] session: String },
    Schedule { #[command(subcommand)] action: ScheduleAction },
}

#[derive(Subcommand)]
enum ScheduleAction {
    List,
    Add {
        prompt: String, #[arg(long)] id: Option<String>, #[arg(short, long, env = "YOHAKU_SESSION", default_value = "telegram")] session: String,
        #[arg(long = "in", value_name = "DURATION")] in_dur: Option<String>, #[arg(long, value_name = "DURATION")] every: Option<String>,
        #[arg(long, value_name = "CMD")] when: Option<String>, #[arg(long)] workspace: Option<PathBuf>,
    },
    Remove { id: String },
}

#[derive(Subcommand)]
enum SecretAction { Set { name: String, #[arg(long)] stdin: bool }, List, Delete { name: String } }
#[derive(Subcommand)]
enum ModelAction {
    #[command(visible_alias = "ls", about = "Show active model and saved provider profiles")] List,
    #[command(about = "Save or update a provider profile (interactive without --protocol)")] Add {
        #[arg(help = "Profile name (defaults to protocol name)")] name: Option<String>,
        #[arg(long, help = "Protocol: openai, anthropic, gemini, openrouter, openai_compat, ollama, codex, agy")] protocol: Option<String>,
        #[arg(long, help = "Default model name for this profile")] model: Option<String>,
        #[arg(long, help = "API base URL (http:// or https://)")] url: Option<String>,
        #[arg(long, help = "Reasoning effort: none, minimal, low, medium, high, xhigh, max, default")] effort: Option<String>,
        #[arg(long, help = "Read API key from stdin")] api_key_stdin: bool,
        #[arg(long, help = "Opt into `agy --dangerously-skip-permissions` for unattended daemon/Telegram use")] agy_skip_permissions: bool,
    },
    #[command(about = "Promote a saved profile to the persistent default in config.env")]
    Default { #[arg(help = "Profile name to set as default")] name: String },
    #[command(visible_aliases = ["remove", "delete"], about = "Remove a saved provider profile")] Rm { #[arg(help = "Profile name to remove")] name: String },
    #[command(about = "Show or reset provider credit/quota cooldowns")] Health {
        #[arg(long, help = "Clear cooldowns after topping up credits")] reset: bool,
        #[arg(help = "Optional provider name to reset (omitting resets all)")] name: Option<String>,
    },
}
#[derive(Subcommand)]
enum MemoryAction { Show { #[arg(short, long, default_value = "default")] session: String }, Consolidate { #[arg(short, long)] session: Option<String> } }

fn resolve_readable_files(files: Vec<PathBuf>) -> Result<Vec<String>> {
    files.into_iter().map(|p| {
        let f = abs_path(p)?;
        anyhow::ensure!(f.is_file() && fs::File::open(&f).is_ok(), "not a readable file: {}", f.display());
        Ok(f.to_str().context("non-UTF-8 file path")?.to_owned())
    }).collect()
}

fn main() -> Result<()> {
    config::reload_config_env();
    let cli = Cli::parse();
    anyhow::ensure!(cli.workspace.is_none() || cli.command.is_none(), "-w/--workspace is only valid with bare `yohaku` or `yohaku chat -w <dir>`");
    let state_dir = cli.state_dir.unwrap_or_else(session::default_state_dir);
    let (chrome_cdp_arg, chrome_data_arg) = (cli.chrome_cdp, cli.chrome_data_dir);
    let make_opts = move || AgentOptions { chrome_cdp: chrome_cdp_arg, chrome_data_dir: chrome_data_arg, ..AgentOptions::default() };

    match cli.command {
        Some(Command::Setup { only, advanced }) => setup::run_setup_with_options(&state_dir, only.as_deref(), advanced),
        Some(Command::Telegram { action }) => telegram::pairing::run_cli_telegram(&state_dir, action.as_deref()),
        Some(Command::Service { action }) => setup::service_cmd(&state_dir, &action),
        Some(Command::Doctor { live }) => setup::run_doctor_with_options(&state_dir, live),
        Some(Command::Model { action }) => match action.unwrap_or(ModelAction::List) {
            ModelAction::List => { let dm = daemon::ping(&state_dir, 300); println!("{}", setup::format_model_overview_with_health(&state_dir, ProviderConfig::from_env().ok().as_ref(), dm.as_ref().and_then(|v| v["model"].as_str()))); Ok(()) }
            ModelAction::Add { name, protocol, model, url, effort, api_key_stdin, agy_skip_permissions } => setup::run_model_add(name.as_deref(), protocol.as_deref(), model.as_deref(), url.as_deref(), effort.as_deref(), api_key_stdin, agy_skip_permissions),
            ModelAction::Default { name } => setup::run_model_default(&name),
            ModelAction::Rm { name } => setup::run_model_remove(&name),
            ModelAction::Health { reset, name } => {
                if reset { println!("Cleared {} provider cooldown(s).", control::clear_provider_health(&state_dir, name.as_deref())?); }
                else {
                    let (health, filt) = (control::load_provider_health_strict(&state_dir)?, name.as_deref().map(str::trim).filter(|s| !s.is_empty()));
                    let items: Vec<_> = health.iter().filter(|(k, _)| filt.is_none_or(|f| { let fk = control::format_health_key(k); fk == f || control::profile_base_name(fk) == f })).collect();
                    if items.is_empty() { println!("All matching providers healthy (no active credit/quota cooldowns)."); }
                    else { let now = session::now_ms(); items.iter().for_each(|(k, c)| println!("{}: {} ({}s left, fails={})", control::format_health_key(k), c.reason, c.until_ms.saturating_sub(now) / 1000, c.fails)); }
                }
                Ok(())
            }
        },
        Some(Command::Browser { port, profile, headless, all, json: as_json, target, extra }) => run_browser(&state_dir, port, profile, headless, all, as_json, target, extra),
        Some(Command::Secret { action }) => match action {
            SecretAction::Set { name, stdin } => {
                let val = if stdin { read_stdin_all()? } else { setup::read_hidden(&format!("Secret value for {name}: "))? };
                println!("Saved blind secret {}", secrets::env_var_name(&secrets::set(&state_dir, &name, &val)?)); Ok(())
            }
            SecretAction::List => { let n = secrets::list_names(&state_dir); if n.is_empty() { println!("No blind secrets stored."); } else { n.iter().for_each(|s| println!("{}", secrets::env_var_name(s))); } Ok(()) }
            SecretAction::Delete { name } => { println!("{}", if secrets::delete(&state_dir, &name)? { format!("Deleted secret {name}.") } else { format!("Secret '{name}' not found.") }); Ok(()) }
        },
        Some(Command::Handoff { mode, name, opts, session, cdp, ttl, local_only }) => run_handoff(&state_dir, &mode, name, opts, session, cdp, ttl, local_only),
        Some(Command::See { files, note, session }) => {
            let resolved: Vec<PathBuf> = files.into_iter().map(abs_path).collect::<Result<_>>()?;
            println!("{}", agent::record_observation(&SessionPaths::from_root(&state_dir, &session), &resolved, note.as_deref(), session::env_str("YOHAKU_RUN_DIR").map(PathBuf::from).as_deref())?); Ok(())
        }
        Some(Command::Emit { text, session, from, files }) => {
            let (text, resolved) = (text.unwrap_or_default(), resolve_readable_files(files)?);
            anyhow::ensure!(!text.trim().is_empty() || !resolved.is_empty(), "provide event text or at least one --file");
            if let Ok(res) = daemon::call_with_timeout(&state_dir, &json!({"action": "emit", "session": session, "source": from, "text": text, "files": resolved}), Some(Duration::from_secs(3))) {
                println!("{res}");
            } else {
                let ev = Event::new(Origin::External, from, text, resolved);
                println!("{}", json!({"spooled": true, "session": session, "event_id": ev.id, "path": events::enqueue(&state_dir, &session, &ev)?}));
            }
            Ok(())
        }
        Some(Command::Status { session, json: as_json }) => {
            let res = daemon::call_with_timeout(&state_dir, &json!({"action": "status", "session": session}), Some(Duration::from_secs(2)))
                .unwrap_or_else(|_| daemon::status_snapshot(&state_dir, session.as_deref(), &[], None));
            if as_json { println!("{}", serde_json::to_string_pretty(&res)?); }
            else if let Some(sid) = res["session"].as_str() { println!("{sid}: {}", if res["running"].as_bool() == Some(true) { "running" } else { res["turn_state"]["state"].as_str().unwrap_or("idle") }); }
            else { let act = session::str_array(&res["active"]); println!("active: {}", if act.is_empty() { "none".into() } else { act.join(", ") }); }
            Ok(())
        }
        Some(Command::Tail { session, limit }) => { daemon::call_with_timeout(&state_dir, &json!({"action": "tail", "session": session, "limit": limit}), Some(Duration::from_secs(2)))?["events"].as_array().into_iter().flatten().for_each(|e| println!("[{}] {}: {}", e["ts_ms"], e["session"].as_str().unwrap_or(""), e["message"].as_str().unwrap_or(""))); Ok(()) }
        Some(Command::Resume { query }) => chat_cli::run_resume(query, &state_dir, &make_opts()),
        Some(Command::Sessions { query }) => {
            if io::stdout().is_terminal() { chat_cli::run_sessions_tty(&state_dir, query.as_deref()) }
            else {
                let mut out = io::BufWriter::new(io::stdout().lock());
                for n in session::list_sessions_filtered(&state_dir, query.as_deref())? { writeln!(out, "{n}")?; }
                Ok(())
            }
        }
        Some(Command::Skills) => { for n in session::list_skills(&state_dir) { println!("{n}"); } Ok(()) }
        Some(Command::Memory { action }) => match action.unwrap_or(MemoryAction::Show { session: "default".into() }) {
            MemoryAction::Show { session } => { println!("{}", memory::format_memory_overview(&state_dir, &session)); Ok(()) }
            MemoryAction::Consolidate { session } => {
                let out = if daemon::ping(&state_dir, 300).is_some() {
                    daemon::call(&state_dir, &json!({"action": "consolidate", "session": session}))?["summary"].as_str().unwrap_or("Done.").to_owned()
                } else {
                    memory::consolidate(&state_dir, &ProviderConfig::from_env()?, &make_opts(), session.as_deref(), &[], "manual", None)?
                };
                println!("{out}"); Ok(())
            }
        },
        Some(Command::Reset { session }) => {
            if daemon::ping(&state_dir, 300).is_some() {
                daemon::call_with_timeout(&state_dir, &json!({"action": "reset", "session": session}), Some(Duration::from_secs(5)))?;
            } else {
                let p = SessionPaths::from_root(&state_dir, &session); p.ensure_dirs()?; p.reset()?;
            }
            println!("Reset session '{session}'."); Ok(())
        }
        Some(Command::Stop { session, all }) => {
            let list = session::str_array(&daemon::call_with_timeout(&state_dir, &json!({"action": "stop", "session": session.unwrap_or_else(|| "default".into()), "all": all}), Some(Duration::from_secs(2)))?["cancelled"]);
            println!("{}", if list.is_empty() { "Nothing is running.".into() } else { format!("Stopped: {}", list.join(", ")) }); Ok(())
        }
        Some(Command::Meter { session }) => { let p = SessionPaths::from_root(&state_dir, &session); println!("{}: {}", p.session_id, p.load_meter().summary_line()); Ok(()) }
        Some(Command::Cdp) => { let opts = make_opts(); println!("{}", chrome_cdp::discover(Some(&state_dir), opts.chrome_cdp.as_deref(), opts.chrome_data_dir.as_deref()).map_or_else(|| "No active Chrome CDP endpoint found.".into(), |ep| format!("ws:   {}\nhttp: {}", ep.ws_url, ep.http_url))); Ok(()) }
        Some(Command::React { emoji, session }) => { println!("{}", daemon::call_with_timeout(&state_dir, &json!({"action": "react", "session": session, "emoji": emoji}), Some(Duration::from_secs(5)))?); Ok(()) }
        Some(Command::Notify { text, files, session }) => {
            let text = text.unwrap_or_default();
            anyhow::ensure!(!text.trim().is_empty() || !files.is_empty(), "provide a message or at least one --file");
            println!("{}", daemon::call_with_timeout(&state_dir, &json!({"action": "notify", "session": session, "text": text, "files": resolve_readable_files(files)?}), Some(Duration::from_secs(15)))?); Ok(())
        }
        Some(Command::Schedule { action }) => match action {
            ScheduleAction::List => { println!("{}", schedule::format_summary(&schedule::load_checked(&state_dir)?)); Ok(()) }
            ScheduleAction::Add { prompt, id, session, in_dur, every, when, workspace } => {
                let (in_s, every_s) = (in_dur.as_deref().map(schedule::parse_duration_s).transpose()?, every.as_deref().map(schedule::parse_duration_s).transpose()?);
                let ws = workspace.or_else(|| session::env_str("YOHAKU_WORKSPACE").map(PathBuf::from)).map(abs_path).transpose()?.map(|p| p.display().to_string());
                let out = daemon::call_with_timeout(&state_dir, &json!({"action": "schedule_add", "session": session, "prompt": prompt, "id": id, "in_s": in_s, "every_s": every_s, "when": when, "workspace": ws}), Some(Duration::from_secs(3)))
                    .or_else(|_| serde_json::to_value(schedule::add(&state_dir, id.as_deref(), &session, &prompt, in_s, every_s, when.as_deref(), ws.as_deref())?).map_err(anyhow::Error::from))?;
                println!("{}", serde_json::to_string_pretty(&out)?); Ok(())
            }
            ScheduleAction::Remove { id } => {
                let removed = match daemon::call_with_timeout(&state_dir, &json!({"action": "schedule_remove", "id": id}), Some(Duration::from_secs(3))) {
                    Ok(v) => v["removed"].as_bool().unwrap_or(false),
                    Err(_) => schedule::remove(&state_dir, &id)?,
                };
                println!("{}", if removed { format!("Removed schedule '{id}'.") } else { format!("Schedule '{id}' not found.") }); Ok(())
            }
        },
        Some(Command::Serve { port, no_telegram }) => daemon::serve(state_dir, port, ProviderConfig::from_env()?, make_opts(), !no_telegram),
        Some(Command::Chat(args)) => chat_cli::run_chat(args, &state_dir, &make_opts(), None),
        None => {
            let dm = daemon::ping(&state_dir, 300);
            if dm.is_none() {
                if let Err(err) = ProviderConfig::from_env() {
                    if !io::stdin().is_terminal() {
                        anyhow::bail!("Yohaku is not configured yet ({err:#}). Run `yohaku setup` interactively or set provider environment variables.");
                    }
                    if config::default_config_path().is_file() { eprintln!("  Config note: {err:#}"); }
                    setup::run_first_run_onboarding(&state_dir)?;
                }
            }
            chat_cli::run_chat(ChatArgs { workspace: cli.workspace, ..ChatArgs::default() }, &state_dir, &make_opts(), Some(dm))
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_browser(state_dir: &Path, port: u16, profile: Option<String>, headless: bool, all: bool, as_json: bool, target: Option<String>, extra: Option<String>) -> Result<()> {
    match target.as_deref() {
        Some("ls") => {
            let list = chrome_cdp::list_managed_browsers(state_dir);
            if as_json { println!("{}", serde_json::to_string_pretty(&list)?); }
            else if list.is_empty() { println!("No managed browsers running."); }
            else { list.iter().for_each(|b| println!("{}\t{}\t{}", b.profile, b.http_url, b.profile_dir.display())); }
        }
        Some("tabs") => {
            let tabs = chrome_cdp::list_tabs(state_dir, profile.or(extra).as_deref())?;
            if as_json { println!("{}", serde_json::to_string_pretty(&tabs)?); }
            else if tabs.is_empty() { println!("No open tabs."); }
            else { tabs.iter().for_each(|t| println!("{}\t{}\t{}", t["id"].as_str().unwrap_or(""), t["title"].as_str().unwrap_or(""), t["url"].as_str().unwrap_or(""))); }
        }
        Some("stop") => {
            let prof = profile.or(extra);
            anyhow::ensure!(all || prof.is_some(), "specify --profile <name>, <profile>, or --all");
            let stopped = chrome_cdp::stop_managed_browsers(state_dir, prof.as_deref(), all)?;
            if as_json { println!("{}", json!({"stopped": stopped})); }
            else { println!("{}", if stopped.is_empty() { "No matching managed browsers stopped.".into() } else { format!("Stopped browser(s): {}", stopped.join(", ")) }); }
        }
        url => {
            let l = chrome_cdp::launch_browser_with_profile(state_dir, profile.as_deref(), port, headless, url)?;
            if as_json { println!("{}", serde_json::to_string_pretty(&json!({"ws_url": l.endpoints.ws_url, "http_url": l.endpoints.http_url, "profile": l.profile_dir, "pid": l.pid}))?); }
            else { println!("ws:      {}\nhttp:    {}\nprofile: {}", l.endpoints.ws_url, l.endpoints.http_url, l.profile_dir.display()); }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_handoff(state_dir: &Path, mode: &str, name: Option<String>, opts: Vec<String>, session: Option<String>, cdp: Option<String>, ttl: Option<u64>, local_only: bool) -> Result<()> {
    let try_daemon = |req: serde_json::Value| (!local_only).then(|| daemon::call_with_timeout(state_dir, &req, Some(Duration::from_secs(5))).ok()).flatten();
    let wait_local = |s: handoff::HandoffSession, print_choice: bool| -> Result<()> {
        println!("{}", json!({"url": s.url, "mode": s.mode, "expires_in_s": s.expires_in_s}));
        let _ = io::stdout().flush();
        let out = s.wait();
        if out == "expired" { std::process::exit(124); }
        if print_choice { println!("{}", json!({"choice": out})); }
        Ok(())
    };
    if mode == "ask" {
        let (question, options) = (name.context("ask mode requires a question string")?, if opts.is_empty() { vec!["Approve".into(), "Reject".into()] } else { opts });
        if let Some(r) = try_daemon(json!({"action": "ask", "session": session.as_deref().unwrap_or("telegram"), "question": question, "options": options, "ttl": ttl})).filter(|r| r["status"].as_str() == Some("pending")) {
            println!("{r}"); return Ok(());
        }
        return wait_local(handoff::start_ask(state_dir, &question, options, ttl.unwrap_or(300), local_only)?, true);
    }
    if let Some(r) = try_daemon(json!({"action": "handoff", "mode": mode, "name": name, "session": session, "cdp": cdp, "ttl": ttl})).filter(|r| r["ready"].as_bool() == Some(true)) {
        println!("{}", json!({"url": r["url"], "mode": r["mode"], "expires_in_s": r["expires_in_s"]})); return Ok(());
    }
    wait_local(handoff::start(state_dir, mode, name.as_deref(), cdp.as_deref(), ttl.unwrap_or(300), local_only)?, false)
}
