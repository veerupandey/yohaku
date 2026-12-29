use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use serde_json::json;
use std::{fs, io::{self, BufRead, IsTerminal, Read, Write}, path::{Path, PathBuf}, sync::{atomic::{AtomicBool, Ordering}, Arc}, thread, time::Duration};
use yohaku::{agent::{self, AgentOptions}, chrome_cdp, control, daemon, epuc, events::{self, Event, Origin}, handoff, memory, model::{self, ModelClient, Protocol, ProviderConfig}, schedule, secrets, session::{self, SessionPaths}, setup};

#[derive(Parser)]
#[command(version, about = "Yohaku — autonomous host agent")]
struct Cli {
    #[arg(long, env = "YOHAKU_STATE_DIR", global = true, help_heading = "Global Options")] state_dir: Option<PathBuf>,
    #[arg(long, env = "YOHAKU_CHROME_CDP_URL", global = true, help_heading = "Global Options")] chrome_cdp: Option<String>,
    #[arg(long, env = "YOHAKU_CHROME_DATA_DIR", global = true, help_heading = "Global Options")] chrome_data_dir: Option<PathBuf>,
    #[command(subcommand)] command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    Chat {
        #[arg(short, long, default_value = "default")] session: String, #[arg(short, long)] prompt: Option<String>,
        #[arg(short, long)] image: Vec<PathBuf>, #[arg(long)] fresh: bool, #[arg(long)] model: Option<String>,
        #[arg(long)] max_rounds: Option<usize>, #[arg(long)] workspace: Option<PathBuf>, #[arg(long)] detach: bool, #[arg(long)] json: bool,
        #[arg(long, value_name = "off|advise")] control: Option<String>,
        #[arg(long, value_name = "fast,frontier")] route: Option<String>,
        #[arg(long, value_name = "off|shadow|auto")] route_mode: Option<String>,
    },
    Setup, Service { action: String }, Doctor,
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
        #[arg(long, default_value_t = 300)] ttl: u64, #[arg(long)] local_only: bool,
    },
    See { files: Vec<PathBuf>, #[arg(short, long)] note: Option<String>, #[arg(short, long, env = "YOHAKU_SESSION", default_value = "default")] session: String },
    Emit { text: Option<String>, #[arg(short, long, env = "YOHAKU_SESSION", default_value = "default")] session: String, #[arg(long, default_value = "shell")] from: String, #[arg(short = 'f', long = "file")] files: Vec<PathBuf> },
    Status { #[arg(short, long)] session: Option<String>, #[arg(long)] json: bool },
    Tail { #[arg(short, long)] session: Option<String>, #[arg(short = 'n', long, default_value_t = 30)] limit: usize },
    Sessions, Skills, Cdp,
    Memory { #[command(subcommand)] action: Option<MemoryAction> },
    Reset { #[arg(default_value = "default")] session: String },
    Stop { session: Option<String>, #[arg(long)] all: bool },
    Meter { #[arg(default_value = "default")] session: String },
    #[command(about = "Run EPUC O(T) Monge CHT counterfactual KV-waste & provenance audit")]
    Audit { #[arg(short, long, default_value = "default")] session: String, #[arg(long)] json: bool },
    #[command(about = "Inspect or apply a CDTC epistemic-only rewind with learned nogood & World-Reality Axiom")]
    Rewind {
        #[arg(short, long, default_value = "default")] session: String,
        #[arg(long, value_name = "MSG_IDX")] to: Option<usize>,
        #[arg(long)] nogood: Option<String>,
        #[arg(long, help = "Apply epistemic rewind to history.json (default is --dry-run)")] apply: bool,
        #[arg(long)] json: bool,
    },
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
        #[arg(long, help = "Protocol: openai, anthropic, gemini, openrouter, openai_compat, ollama, codex")] protocol: Option<String>,
        #[arg(long, help = "Default model name for this profile")] model: Option<String>,
        #[arg(long, help = "API base URL (http:// or https://)")] url: Option<String>,
        #[arg(long, help = "Reasoning effort: none, minimal, low, medium, high, xhigh, max, default")] effort: Option<String>,
        #[arg(long, help = "Read API key from stdin")] api_key_stdin: bool,
    },
    #[command(visible_aliases = ["remove", "delete"], about = "Remove a saved provider profile")] Rm { #[arg(help = "Profile name to remove")] name: String },
    #[command(about = "Show or reset provider credit/quota cooldowns")] Health {
        #[arg(long, help = "Clear cooldowns after topping up credits")] reset: bool,
        #[arg(help = "Optional provider name to reset (omitting resets all)")] name: Option<String>,
    },
}
#[derive(Subcommand)]
enum MemoryAction { Show { #[arg(short, long, default_value = "default")] session: String }, Consolidate { #[arg(short, long)] session: Option<String> } }

fn abs_path(p: PathBuf) -> Result<PathBuf> { Ok(if p.is_absolute() { p } else { std::env::current_dir()?.join(p) }) }
fn read_stdin() -> Result<String> { let mut b = String::new(); io::stdin().read_to_string(&mut b)?; Ok(b) }
fn daemon_ping(state_dir: &Path) -> Option<serde_json::Value> { daemon::call(state_dir, &json!({"action": "ping"})).ok() }

fn resolve_readable_files(files: Vec<PathBuf>) -> Result<Vec<String>> {
    files.into_iter().map(|p| {
        let f = abs_path(p)?;
        anyhow::ensure!(f.is_file() && fs::File::open(&f).is_ok(), "not a readable file: {}", f.display());
        Ok(f.to_str().context("non-UTF-8 file path")?.to_owned())
    }).collect()
}

fn main() -> Result<()> {
    session::load_config_env();
    let cli = Cli::parse();
    let state_dir = cli.state_dir.unwrap_or_else(session::default_state_dir);
    let options = AgentOptions { chrome_cdp: cli.chrome_cdp, chrome_data_dir: cli.chrome_data_dir, ..AgentOptions::default() };

    match cli.command {
        Some(Command::Setup) => setup::run_setup(&state_dir),
        Some(Command::Service { action }) => setup::service_cmd(&state_dir, &action),
        Some(Command::Doctor) => setup::run_doctor(&state_dir),
        Some(Command::Model { action }) => match action.unwrap_or(ModelAction::List) {
            ModelAction::List => { let dm = daemon_ping(&state_dir); println!("{}", setup::format_model_overview_with_health(&state_dir, ProviderConfig::from_env().ok().as_ref(), dm.as_ref().and_then(|v| v["model"].as_str()))); Ok(()) }
            ModelAction::Add { name, protocol, model, url, effort, api_key_stdin } => setup::run_model_add(name.as_deref(), protocol.as_deref(), model.as_deref(), url.as_deref(), effort.as_deref(), api_key_stdin),
            ModelAction::Rm { name } => setup::run_model_remove(&name),
            ModelAction::Health { reset, name } => {
                if reset {
                    let n = control::clear_provider_health(&state_dir, name.as_deref())?;
                    println!("Cleared {n} provider cooldown(s).");
                } else {
                    let health = control::load_provider_health(&state_dir);
                    let filt = name.as_deref().map(str::trim).filter(|s| !s.is_empty());
                    let items: Vec<_> = health.iter().filter(|(k, _)| filt.is_none_or(|f| { let fk = control::format_health_key(k); fk == f || control::profile_base_name(fk) == f })).collect();
                    if items.is_empty() { println!("All matching providers healthy (no active credit/quota cooldowns)."); }
                    else {
                        let now = session::now_ms();
                        for (k, c) in items {
                            let rem_s = c.until_ms.saturating_sub(now) / 1000;
                            println!("{}: {} ({}s left, fails={})", control::format_health_key(k), c.reason, rem_s, c.fails);
                        }
                    }
                }
                Ok(())
            }
        },
        Some(Command::Browser { port, profile, headless, all, json: as_json, target, extra }) => run_browser(&state_dir, port, profile, headless, all, as_json, target, extra),
        Some(Command::Secret { action }) => match action {
            SecretAction::Set { name, stdin } => {
                let val = if stdin { read_stdin()? } else { setup::read_hidden(&format!("Secret value for {name}: "))? };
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
            if let Ok(res) = daemon::call(&state_dir, &json!({"action": "emit", "session": session, "source": from, "text": text, "files": resolved})) {
                println!("{res}");
            } else {
                let ev = Event::new(Origin::External, from, text, resolved);
                println!("{}", json!({"spooled": true, "session": session, "event_id": ev.id, "path": events::enqueue(&state_dir, &session, &ev)?}));
            }
            Ok(())
        }
        Some(Command::Status { session, json: as_json }) => {
            let res = daemon::call(&state_dir, &json!({"action": "status", "session": session}))
                .unwrap_or_else(|_| daemon::status_snapshot(&state_dir, session.as_deref(), &[], None));
            if as_json { println!("{}", serde_json::to_string_pretty(&res)?); }
            else if let Some(sid) = res["session"].as_str() { println!("{sid}: {}", if res["running"].as_bool() == Some(true) { "running" } else { res["turn_state"]["state"].as_str().unwrap_or("idle") }); }
            else { let act = session::str_array(&res["active"]); println!("active: {}", if act.is_empty() { "none".into() } else { act.join(", ") }); }
            Ok(())
        }
        Some(Command::Tail { session, limit }) => { daemon::call(&state_dir, &json!({"action": "tail", "session": session, "limit": limit}))?["events"].as_array().into_iter().flatten().for_each(|e| println!("[{}] {}: {}", e["ts_ms"], e["session"].as_str().unwrap_or(""), e["message"].as_str().unwrap_or(""))); Ok(()) }
        Some(Command::Sessions) => { for n in session::list_sessions(&state_dir)? { println!("{n}"); } Ok(()) }
        Some(Command::Skills) => { for n in session::list_skills(&state_dir) { println!("{n}"); } Ok(()) }
        Some(Command::Memory { action }) => match action.unwrap_or(MemoryAction::Show { session: "default".into() }) {
            MemoryAction::Show { session } => { println!("{}", memory::format_memory_overview(&state_dir, &session)); Ok(()) }
            MemoryAction::Consolidate { session } => {
                let out = if daemon_ping(&state_dir).is_some() {
                    daemon::call(&state_dir, &json!({"action": "consolidate", "session": session}))?["summary"].as_str().unwrap_or("Done.").to_owned()
                } else {
                    memory::consolidate(&state_dir, &ProviderConfig::from_env()?, &options, session.as_deref(), &[], "manual", None)?
                };
                println!("{out}"); Ok(())
            }
        },
        Some(Command::Reset { session }) => {
            if daemon::call(&state_dir, &json!({"action": "reset", "session": session})).is_err() { let p = SessionPaths::from_root(&state_dir, &session); p.ensure_dirs()?; p.reset()?; }
            println!("Reset session '{session}'."); Ok(())
        }
        Some(Command::Stop { session, all }) => {
            let list = session::str_array(&daemon::call(&state_dir, &json!({"action": "stop", "session": session.unwrap_or_else(|| "default".into()), "all": all}))?["cancelled"]);
            println!("{}", if list.is_empty() { "Nothing is running.".into() } else { format!("Stopped: {}", list.join(", ")) }); Ok(())
        }
        Some(Command::Meter { session }) => { let p = SessionPaths::from_root(&state_dir, &session); println!("{}: {}", p.session_id, p.load_meter().summary_line()); Ok(()) }
        Some(Command::Audit { session, json: as_json }) => {
            let p = SessionPaths::from_root(&state_dir, &session);
            let cfg = ProviderConfig::from_env().ok();
            let pricing = cfg.as_ref().map(|c| c.pricing.clone()).unwrap_or_else(session::Pricing::from_env);
            let is_ant = cfg.as_ref().is_some_and(|c| c.protocol == Protocol::Anthropic)
                || matches!(session::env_str("YOHAKU_MODEL_PROTOCOL").as_deref(), Some("anthropic" | "anthropic_compat"));
            let report = epuc::audit_session(&p, &pricing, is_ant)?;
            if as_json { println!("{}", serde_json::to_string_pretty(&report)?); }
            else {
                println!(
                    "EPUC Audit ({}) — msgs={} rounds={} alpha={:.1} no_prune_excess={} monge_cht_opt={} potential_savings={:.1}% drawup_u={} cut_idx={} prov_records={} prov_valid={}",
                    report["session"].as_str().unwrap_or(""),
                    report["messages"].as_u64().unwrap_or(0),
                    report["rounds"].as_u64().unwrap_or(0),
                    report["alpha"].as_f64().unwrap_or(10.0),
                    report["no_prune_excess_cached_tok_rounds"].as_f64().unwrap_or(0.0),
                    report["monge_cht_opt_excess_d2"].as_f64().unwrap_or(0.0),
                    report["potential_excess_savings_pct"].as_f64().unwrap_or(0.0),
                    report["ultrametric_drawup_u"].as_f64().unwrap_or(0.0),
                    report["ultrametric_optimal_cut_idx"].as_u64().map_or_else(|| "none".into(), |i| i.to_string()),
                    report["provenance_records"].as_u64().unwrap_or(0),
                    report["provenance_valid"].as_bool().unwrap_or(false),
                );
            }
            Ok(())
        }
        Some(Command::Rewind { session, to, nogood, apply, json: as_json }) => {
            let out = if daemon_ping(&state_dir).is_some() {
                daemon::call(&state_dir, &json!({"action": "rewind", "session": session, "to": to, "nogood": nogood, "apply": apply}))?
            } else {
                control::rewind_session(&SessionPaths::from_root(&state_dir, &session), to, nogood.as_deref(), apply)?
            };
            if as_json { println!("{}", serde_json::to_string_pretty(&out)?); }
            else if apply {
                println!("Rewound session '{}' to msg #{} (dropped {} msgs, residual_taint={}).", out["session"].as_str().unwrap_or(""), out["cut_msg"].as_u64().unwrap_or(0), out["dropped_msgs"].as_u64().unwrap_or(0), out["residual_taint"].as_str().unwrap_or("clean"));
            } else {
                println!("Dry-run rewind for '{}': proposed cut msg #{} (would drop {} msgs, owner_floor={}, residual_taint={}). Pass --apply to commit epistemic rewind.", out["session"].as_str().unwrap_or(""), out["cut_msg"].as_u64().unwrap_or(0), out["would_drop_msgs"].as_u64().unwrap_or(0), out["owner_floor"].as_u64().unwrap_or(0), out["residual_taint"].as_str().unwrap_or("clean"));
            }
            Ok(())
        }
        Some(Command::Cdp) => { println!("{}", chrome_cdp::discover(Some(&state_dir), options.chrome_cdp.as_deref(), options.chrome_data_dir.as_deref()).map_or_else(|| "No active Chrome CDP endpoint found.".into(), |ep| format!("ws:   {}\nhttp: {}", ep.ws_url, ep.http_url))); Ok(()) }
        Some(Command::React { emoji, session }) => { println!("{}", daemon::call(&state_dir, &json!({"action": "react", "session": session, "emoji": emoji}))?); Ok(()) }
        Some(Command::Notify { text, files, session }) => {
            let text = text.unwrap_or_default();
            anyhow::ensure!(!text.trim().is_empty() || !files.is_empty(), "provide a message or at least one --file");
            println!("{}", daemon::call(&state_dir, &json!({"action": "notify", "session": session, "text": text, "files": resolve_readable_files(files)?}))?); Ok(())
        }
        Some(Command::Schedule { action }) => match action {
            ScheduleAction::List => { println!("{}", schedule::format_summary(&schedule::load_checked(&state_dir)?)); Ok(()) }
            ScheduleAction::Add { prompt, id, session, in_dur, every, when, workspace } => {
                let (in_s, every_s) = (in_dur.as_deref().map(schedule::parse_duration_s).transpose()?, every.as_deref().map(schedule::parse_duration_s).transpose()?);
                let ws = workspace.map(abs_path).transpose()?.map(|p| p.display().to_string()).or_else(|| session::env_str("YOHAKU_WORKSPACE"));
                let out = daemon::call(&state_dir, &json!({"action": "schedule_add", "session": session, "prompt": prompt, "id": id, "in_s": in_s, "every_s": every_s, "when": when, "workspace": ws}))
                    .or_else(|_| serde_json::to_value(schedule::add(&state_dir, id.as_deref(), &session, &prompt, in_s, every_s, when.as_deref(), ws.as_deref())?).map_err(anyhow::Error::from))?;
                println!("{}", serde_json::to_string_pretty(&out)?); Ok(())
            }
            ScheduleAction::Remove { id } => {
                let removed = match daemon::call(&state_dir, &json!({"action": "schedule_remove", "id": id})) {
                    Ok(v) => v["removed"].as_bool().unwrap_or(false),
                    Err(_) => schedule::remove(&state_dir, &id)?,
                };
                println!("{}", if removed { format!("Removed schedule '{id}'.") } else { format!("Schedule '{id}' not found.") }); Ok(())
            }
        },
        Some(Command::Serve { port, no_telegram }) => daemon::serve(state_dir, port, ProviderConfig::from_env()?, options, !no_telegram),
        Some(Command::Chat { session, prompt, image, fresh, model, max_rounds, workspace, detach, json, control: ctrl_arg, route, route_mode }) => run_chat(&state_dir, &session, prompt, &image, fresh, model.as_deref(), max_rounds, workspace, detach, json, ctrl_arg.as_deref(), route.as_deref(), route_mode.as_deref(), &options),
        None => {
            if daemon_ping(&state_dir).is_none() && ProviderConfig::from_env().is_err() { setup::run_setup(&state_dir)?; session::load_config_env(); }
            run_chat(&state_dir, "default", None, &[], false, None, None, None, false, false, None, None, None, &options)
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
            else if stopped.is_empty() { println!("No matching managed browsers stopped."); }
            else { println!("Stopped browser(s): {}", stopped.join(", ")); }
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
fn run_handoff(state_dir: &Path, mode: &str, name: Option<String>, opts: Vec<String>, session: Option<String>, cdp: Option<String>, ttl: u64, local_only: bool) -> Result<()> {
    let wait_local = |s: handoff::HandoffSession, print_choice: bool| -> Result<()> {
        println!("{}", json!({"url": s.url, "mode": s.mode, "expires_in_s": s.expires_in_s}));
        let _ = io::stdout().flush();
        let out = s.wait();
        if out == "expired" { std::process::exit(124); }
        if print_choice { println!("{}", json!({"choice": out})); }
        Ok(())
    };
    if mode == "ask" {
        let question = name.context("ask mode requires a question string")?;
        let options = if opts.is_empty() { vec!["Approve".into(), "Reject".into()] } else { opts };
        if let Some(r) = (!local_only).then(|| daemon::call(state_dir, &json!({"action": "ask", "session": session.as_deref().unwrap_or("telegram"), "question": question, "options": options, "ttl": ttl})).ok()).flatten().filter(|r| r["status"].as_str() == Some("pending")) {
            println!("{r}"); return Ok(());
        }
        return wait_local(handoff::start_ask(state_dir, &question, options, ttl, local_only)?, true);
    }
    if let Some(r) = (!local_only).then(|| daemon::call(state_dir, &json!({"action": "handoff", "mode": mode, "name": name, "session": session, "cdp": cdp, "ttl": ttl})).ok()).flatten().filter(|r| r["ready"].as_bool() == Some(true)) {
        println!("{}", json!({"url": r["url"], "mode": r["mode"], "expires_in_s": r["expires_in_s"]})); return Ok(());
    }
    wait_local(handoff::start(state_dir, mode, name.as_deref(), cdp.as_deref(), ttl, local_only)?, false)
}

#[allow(clippy::too_many_arguments)]
fn run_chat(
    state_dir: &Path, session_name: &str, prompt: Option<String>, images: &[PathBuf], fresh: bool,
    model_ov: Option<&str>, max_rounds: Option<usize>, workspace: Option<PathBuf>, detach: bool, as_json: bool,
    ctrl_arg: Option<&str>, route_arg: Option<&str>, route_mode_arg: Option<&str>, options: &AgentOptions,
) -> Result<()> {
    let image_urls: Vec<String> = images.iter().map(|p| {
        let b = fs::read(p).with_context(|| format!("read {}", p.display()))?;
        model::encode_image_bytes(&b, &p.to_string_lossy(), "").with_context(|| format!("unsupported image: {}", p.display()))
    }).collect::<Result<_>>()?;
    let daemon_info = daemon_ping(state_dir);
    anyhow::ensure!(!detach || (daemon_info.is_some() && prompt.is_some()), "--detach requires a running daemon and -p/--prompt");
    let (base_provider, mut active_model, mut active_profile) = (ProviderConfig::from_env().ok(), model_ov.map(str::to_owned), model::active_profile_in(&model::providers_dir(), model_ov));
    let mut local_client = daemon_info.is_none().then(|| -> Result<_> { ModelClient::new(ProviderConfig::from_env_with_override(active_model.as_deref())?) }).transpose()?;
    let mut local_opts = options.clone();
    if let Some(cap) = max_rounds { local_opts.max_rounds = cap.clamp(1, agent::MAX_ALLOWED_ROUNDS); }
    let eff_ctrl = ctrl_arg.map(str::to_owned).or_else(|| session::env_str("YOHAKU_CONTROL"));
    let has_client_route = route_arg.is_some() || route_mode_arg.is_some()
        || session::env_str("YOHAKU_ROUTE").is_some() || session::env_str("YOHAKU_ROUTE_FAST").is_some()
        || session::env_str("YOHAKU_ROUTE_FRONTIER").is_some() || session::env_str("YOHAKU_ROUTE_MODE").is_some();
    if eff_ctrl.is_some() { local_opts.control_mode = control::parse_control_mode(eff_ctrl.as_deref()); }
    if has_client_route { local_opts.route_policy = control::RoutePolicy::from_args(route_arg, route_mode_arg); }
    let eff_route = has_client_route.then(|| local_opts.route_policy.to_wire_route()).flatten();
    let eff_route_mode = has_client_route.then_some(match local_opts.route_policy.mode {
        control::RouteMode::Auto => "auto",
        control::RouteMode::Shadow => "shadow",
        control::RouteMode::Off => "off",
    });
    let ws_override = workspace.map(abs_path).transpose()?.or_else(|| session::env_str("YOHAKU_WORKSPACE").map(PathBuf::from));
    let ws_str = ws_override.as_ref().map(|p| p.display().to_string());
    let paths = SessionPaths::from_root_with_workspace(state_dir, session_name, ws_override);
    paths.ensure_dirs()?;
    let parent_session = session::env_str("YOHAKU_SESSION").map(|s| session::sanitize_session_id(&s)).filter(|p| p != &paths.session_id);
    let (cancel, mut pending_fresh, is_tty) = (Arc::new(AtomicBool::new(false)), fresh, io::stderr().is_terminal() && !as_json && !detach);

    let mut send_turn = |text: &str, imgs: Vec<String>, model_spec: Option<&str>, prof: Option<&str>, client: Option<&ModelClient>| -> Result<serde_json::Value> {
        let do_fresh = std::mem::take(&mut pending_fresh);
        if daemon_info.is_some() {
            if let Some(p) = prof.filter(|p| !model::has_saved_profile(&model::providers_dir(), p)) { anyhow::bail!("profile '{p}' was removed (run /model default or switch with /model <profile>)"); }
            let done = Arc::new(AtomicBool::new(false));
            let spin = is_tty.then(|| {
                let d = done.clone();
                thread::spawn(move || {
                    for dots in [".", "..", "..."].iter().cycle() {
                        if d.load(Ordering::Relaxed) { break; }
                        eprint!("\r\x1b[2K[thinking{dots}]"); let _ = io::stderr().flush();
                        thread::sleep(Duration::from_millis(350));
                    }
                    eprint!("\r\x1b[2K"); let _ = io::stderr().flush();
                })
            });
            let res = daemon::call(state_dir, &json!({"action": "say", "session": paths.session_id, "text": text, "images": imgs, "parent_session": parent_session, "model": model_spec, "max_rounds": max_rounds, "fresh": do_fresh, "workspace": ws_str, "detach": detach, "control": eff_ctrl, "route": eff_route, "route_mode": eff_route_mode}));
            done.store(true, Ordering::Relaxed);
            if let Some(h) = spin { let _ = h.join(); }
            res
        } else {
            let _session_lock = control::acquire_session_lock(&paths, 2_000)?;
            if do_fresh { paths.reset()?; }
            let mut turn_opts = local_opts.clone();
            let routed_client;
            let active_client = if model_spec.is_none() && parent_session.is_none() && !text.starts_with("[Scheduled task:") && turn_opts.route_policy.is_active() {
                let base_cfg = client.context("missing local provider")?.config();
                let sel = control::select_turn_provider(base_cfg, &paths, &model::providers_dir(), None, &turn_opts.route_policy, turn_opts.max_rounds);
                if let Some(reason) = sel.unavailable_reason { anyhow::bail!("{reason}"); }
                turn_opts.active_tier = sel.active_tier;
                turn_opts.active_spec = sel.active_spec;
                turn_opts.profile_key = sel.profile_key;
                turn_opts.failover_specs = sel.failover_specs;
                turn_opts.admission_gen = sel.admission_gen;
                turn_opts.providers_dir = Some(model::providers_dir());
                turn_opts.provider_epoch_suffix = sel.provider_epoch_suffix;
                routed_client = ModelClient::new(sel.provider)?;
                &routed_client
            } else { client.context("missing local provider")? };
            let res = agent::run_turn(active_client, &paths, &turn_opts, text, &imgs, &cancel, |s| {
                if is_tty { eprint!("\r\x1b[2K[{s}]"); let _ = io::stderr().flush(); }
            });
            if is_tty { eprint!("\r\x1b[2K"); let _ = io::stderr().flush(); }
            let val = serde_json::to_value(res?)?;
            let _ = session::write_json(&paths.last_turn_path(), &val, true);
            Ok(val)
        }
    };

    if let Some(raw) = prompt {
        let text = if raw == "-" { read_stdin()? } else { raw };
        let out = send_turn(&text, image_urls, active_model.as_deref(), active_profile.as_deref(), local_client.as_ref())?;
        if as_json || detach { println!("{}", serde_json::to_string_pretty(&out)?); }
        else { println!("{}", out["reply"].as_str().unwrap_or("")); for f in session::str_array(&out["files"]) { eprintln!("[outbox] {f}"); } }
        return Ok(());
    }

    let daemon_model = daemon_info.as_ref().and_then(|d| d["model"].as_str());
    let resolved_banner = if local_client.is_some() { None } else { active_model.as_deref().and_then(|s| base_provider.as_ref().and_then(|b| b.resolve_override(s).ok()).or_else(|| ProviderConfig::from_env_with_override(Some(s)).ok())) };
    let label = local_client.as_ref().map(ModelClient::model_name).or_else(|| resolved_banner.as_ref().map(|c| c.model.as_str())).or(active_model.as_deref()).or(daemon_model).unwrap_or("unknown");
    eprintln!("Yohaku ({label}, {}, session '{}') — {}\nCommands: /model, /reset, /memory, /consolidate, /meter, /sessions, /skills, /cdp, /quit", if daemon_info.is_some() { "daemon" } else { "local" }, paths.session_id, paths.workspace.display());
    let (stdin, mut stdout, prompt_tty) = (io::stdin(), io::stdout(), io::stdin().is_terminal() && io::stdout().is_terminal());
    let (mut pending_images, mut line) = (image_urls, String::new());
    loop {
        if prompt_tty { print!("> "); stdout.flush()?; }
        line.clear(); if stdin.lock().read_line(&mut line)? == 0 { break; }
        let trimmed = line.trim();
        if trimmed.is_empty() { continue; }
        if let Some(rest) = trimmed.strip_prefix("/model").filter(|r| r.is_empty() || r.starts_with(char::is_whitespace)) { setup::handle_repl_model_cmd_tracked(&model::providers_dir(), rest.trim(), base_provider.as_ref(), daemon_model, &mut active_model, &mut active_profile, &mut local_client); continue; }
        match trimmed {
            "/quit" | "/exit" => break,
            "/reset" => { if daemon_info.is_some() { let _ = daemon::call(state_dir, &json!({"action": "reset", "session": paths.session_id})); } else { paths.reset()?; } eprintln!("Session '{}' reset.", paths.session_id); continue; }
            "/meter" => { eprintln!("{}", paths.load_meter().summary_line()); continue; }
            "/memory" => { eprintln!("{}", memory::format_memory_overview(state_dir, &paths.session_id)); continue; }
            "/consolidate" => {
                let msg = if daemon_info.is_some() { daemon::call(state_dir, &json!({"action": "consolidate", "session": paths.session_id})).map(|v| v["summary"].as_str().unwrap_or("Done.").to_owned()) }
                    else { local_client.as_ref().map(ModelClient::config).context("missing local provider").and_then(|cfg| memory::consolidate(state_dir, cfg, &local_opts, Some(&paths.session_id), &[], "manual", None)) }.unwrap_or_else(|e| format!("Consolidate error: {e:#}"));
                eprintln!("{msg}"); continue;
            }
            "/sessions" => { eprintln!("{}", session::list_sessions(state_dir)?.join(", ")); continue; }
            "/skills" => { eprintln!("{}", session::list_skills(state_dir).join(", ")); continue; }
            "/cdp" => { eprintln!("{}", chrome_cdp::discover(Some(state_dir), options.chrome_cdp.as_deref(), options.chrome_data_dir.as_deref()).map_or_else(|| "No active Chrome CDP endpoint.".into(), |e| format!("CDP: {}", e.ws_url))); continue; }
            _ => {}
        }
        let out = match send_turn(trimmed, std::mem::take(&mut pending_images), active_model.as_deref(), active_profile.as_deref(), local_client.as_ref()) { Ok(v) => v, Err(e) => { eprintln!("Error: {e:#}\n"); continue; } };
        writeln!(stdout, "\n{}\n", out["reply"].as_str().unwrap_or(""))?;
        for f in session::str_array(&out["files"]) { eprintln!("[outbox] {f}"); }
        stdout.flush()?;
    }
    Ok(())
}
