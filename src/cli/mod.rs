//! Compact interactive CLI chat REPL and one-shot runner obeying the Non-Caging Invariant.

pub mod term;

use crate::{
    agent::{self, AgentOptions}, chrome_cdp,
    commands::{self, Cmd, ParsedInput, Surface}, control,
    daemon::{self, turns::TurnRegistry}, handoff, memory,
    model::{self, ModelClient, ProviderConfig}, schedule, secrets,
    session::{self, SessionPaths}, setup, telegram,
};
use anyhow::{bail, Context, Result};
use clap::Args;
use serde_json::{json, Value};
use std::{fs, io::{self, BufRead, IsTerminal, Read, Write}, path::{Path, PathBuf}, time::{Duration, SystemTime}};
use term::{actionable_error_hint, clip_width, compose_in_editor, format_banner, indent_block, maybe_first_reply_hint, render_reply, InputEvent, ProgressPainter, Reader, TerminalCaps, TurnInterrupt};

pub fn abs_path(p: PathBuf) -> Result<PathBuf> { Ok(if p.is_absolute() { p } else { std::env::current_dir()?.join(p) }) }
pub fn read_stdin_all() -> Result<String> { let mut b = String::new(); io::stdin().read_to_string(&mut b)?; Ok(b) }

fn encode_images(images: &[PathBuf]) -> Result<Vec<String>> {
    images.iter().map(|p| {
        let b = fs::read(p).with_context(|| format!("read {}", p.display()))?;
        model::encode_image_bytes(&b, &p.to_string_lossy(), "").with_context(|| format!("unsupported image: {}", p.display()))
    }).collect()
}

#[derive(Clone, Debug, Default, Args)]
pub struct ChatArgs {
    #[arg(short, long)] pub session: Option<String>,
    #[arg(short, long)] pub prompt: Option<String>,
    #[arg(short, long)] pub image: Vec<PathBuf>,
    #[arg(long)] pub fresh: bool,
    #[arg(long)] pub model: Option<String>,
    #[arg(long)] pub max_rounds: Option<usize>,
    #[arg(short = 'w', long)] pub workspace: Option<PathBuf>,
    #[arg(long)] pub detach: bool,
    #[arg(long)] pub json: bool,
    #[arg(long, value_name = "fast,frontier")] pub route: Option<String>,
    #[arg(long, value_name = "off|shadow|auto")] pub route_mode: Option<String>,
}

struct ChatSession {
    state_dir: PathBuf, providers_dir: PathBuf, paths: SessionPaths,
    base_provider: Option<ProviderConfig>, active_model: Option<String>, active_profile: Option<String>,
    local_client: Option<ModelClient>, local_opts: AgentOptions, daemon_info: Option<Value>,
    parent_session: Option<String>, max_rounds: Option<usize>, detach: bool,
    eff_route: Option<String>, eff_route_mode: Option<&'static str>,
    pending_fresh: bool, pending_images: Vec<String>, hint_done: bool, used_model: bool, used_help: bool,
    listed_sessions: Vec<String>, turns_sent: usize, caps: TerminalCaps,
}

impl ChatSession {
    fn daemon_model(&self) -> Option<&str> { self.daemon_info.as_ref().and_then(|d| d["model"].as_str()) }
    fn supports_progress(&self) -> bool { self.daemon_info.as_ref().and_then(|d| d["capabilities"].as_array()).is_some_and(|a| a.iter().any(|c| c.as_str() == Some("turn_progress_v1"))) }
    fn display_workspace(&self) -> Option<&Path> { (!self.paths.workspace.starts_with(&self.paths.session_dir)).then_some(self.paths.workspace.as_path()) }

    fn display_model_label(&self) -> String {
        if let Some(ref lc) = self.local_client { return lc.model_name().to_owned(); }
        if let Some(ref spec) = self.active_model {
            if let Some(c) = self.base_provider.as_ref().and_then(|b| b.resolve_override(spec).ok()).or_else(|| ProviderConfig::from_env_with_override(Some(spec)).ok()) { return c.model; }
            return spec.clone();
        }
        self.daemon_model().unwrap_or("unknown").to_owned()
    }

    fn commit_session(&mut self, paths: SessionPaths) {
        self.paths = paths;
        self.pending_fresh = false;
        self.pending_images.clear();
    }

    fn say_payload(&mut self, rid: &str, text: &str, detach: bool) -> Value {
        let (do_fresh, imgs) = (std::mem::take(&mut self.pending_fresh), std::mem::take(&mut self.pending_images));
        let ws = abs_path(self.paths.workspace.clone()).ok().map(|p| p.display().to_string());
        json!({"action": "say", "request_id": rid, "session": self.paths.session_id, "text": text, "images": imgs, "parent_session": self.parent_session, "model": self.active_model.as_deref(), "max_rounds": self.max_rounds, "fresh": do_fresh, "workspace": ws, "detach": detach, "route": self.eff_route, "route_mode": self.eff_route_mode})
    }

    /// Submits one turn preserving `pending_fresh`/`pending_images` across pre-admission/connect/route failures (D15).
    fn send_turn(&mut self, text: &str) -> Result<Option<Value>> {
        if self.daemon_info.is_some() {
            if let Some(p) = setup::missing_profile(&self.providers_dir, self.active_profile.as_deref()) {
                bail!("profile '{p}' was removed (run /model default or switch with /model <profile>)");
            }
            let rid = TurnRegistry::gen_rid();
            if self.detach {
                let sd = self.state_dir.clone();
                return Ok(Some(daemon::call_after_connect(&sd, || self.say_payload(&rid, text, true), None)?));
            }
            let intr = TurnInterrupt::attach();
            let poll = self.supports_progress().then(|| (self.state_dir.clone(), rid.clone()));
            let _painter = ProgressPainter::start(self.caps, intr.flag(), poll);
            let sd = self.state_dir.clone();
            return daemon::call_cancellable_after_connect(&sd, || self.say_payload(&rid, text, false), intr.flag(), Duration::from_secs(2));
        }

        let client = self.local_client.as_ref().context("missing local provider")?;
        let _session_lock = control::acquire_session_lock(&self.paths, 2_000)?;
        self.paths.check_workspace()?;
        let mut turn_opts = self.local_opts.clone();
        // Resolve fallible route BEFORE consuming pending_fresh/images or resetting session (D15).
        let routed = if self.active_model.is_none() && self.parent_session.is_none() && !text.starts_with("[Scheduled task:") && turn_opts.route_policy.is_active() {
            let (provider, _) = turn_opts.apply_selected_route(client.config(), &self.paths, &self.providers_dir)?;
            Some(ModelClient::new(provider)?)
        } else { None };
        let active_client = routed.as_ref().unwrap_or(client);
        let (do_fresh, imgs) = (std::mem::take(&mut self.pending_fresh), std::mem::take(&mut self.pending_images));
        if do_fresh { self.paths.reset()?; }

        let intr = TurnInterrupt::attach();
        let painter = ProgressPainter::start(self.caps, intr.flag(), None);
        let res = agent::run_turn(active_client, &self.paths, &turn_opts, text, &imgs, intr.flag(), |s| painter.push(s));
        drop(painter);
        let val = serde_json::to_value(res?)?;
        let _ = session::write_json(&self.paths.last_turn_path(), &val, true);
        Ok(Some(val))
    }
}

pub fn run_chat(args: ChatArgs, state_dir: &Path, options: &AgentOptions, probed_daemon: Option<Option<Value>>) -> Result<()> {
    let image_urls = encode_images(&args.image)?;
    let daemon_info = probed_daemon.unwrap_or_else(|| daemon::ping(state_dir, 300));
    anyhow::ensure!(!args.detach || (daemon_info.is_some() && args.prompt.is_some()), "--detach requires a running daemon and -p/--prompt");

    let (providers_dir, base_provider, active_model) = (model::providers_dir(), ProviderConfig::from_env().ok(), args.model);
    let active_profile = model::active_profile_in(&providers_dir, active_model.as_deref());
    let local_client = daemon_info.is_none().then(|| -> Result<_> {
        let cfg = match (&base_provider, active_model.as_deref()) {
            (Some(b), None) => b.clone(),
            (Some(b), Some(ov)) => b.resolve_override_in(ov, &providers_dir, session::env_str)?,
            (None, ov) => ProviderConfig::from_env_with_override(ov)?,
        };
        ModelClient::new(cfg)
    }).transpose()?;
    let mut local_opts = options.clone();
    if let Some(cap) = args.max_rounds { local_opts.max_rounds = cap.clamp(1, agent::MAX_ALLOWED_ROUNDS); }
    let has_route = args.route.is_some() || args.route_mode.is_some()
        || ["YOHAKU_ROUTE", "YOHAKU_ROUTE_FAST", "YOHAKU_ROUTE_FRONTIER", "YOHAKU_ROUTE_MODE"].iter().any(|k| session::env_str(k).is_some());
    if has_route { local_opts.route_policy = control::RoutePolicy::from_args(args.route.as_deref(), args.route_mode.as_deref()); }
    let (eff_route, eff_route_mode) = (has_route.then(|| local_opts.route_policy.to_wire_route()).flatten(), has_route.then_some(local_opts.route_policy.mode.as_str()));

    let paths = open_initial_session(state_dir, args.workspace, args.session)?;
    let raw_parent = session::env_str("YOHAKU_SESSION").map(|s| session::sanitize_session_id(&s));
    if args.prompt.is_some() && raw_parent.as_deref() == Some(paths.session_id.as_str()) {
        bail!("cannot run `yohaku chat -p` recursively into active session '{}'; pass a distinct `-s <worker>`", paths.session_id);
    }
    let parent_session = raw_parent.filter(|p| p != &paths.session_id);
    let caps = TerminalCaps::detect(args.json, args.detach);

    let mut chat = ChatSession {
        state_dir: state_dir.to_path_buf(), providers_dir, paths, base_provider, active_model, active_profile,
        local_client, local_opts, daemon_info, parent_session, max_rounds: args.max_rounds, detach: args.detach,
        eff_route, eff_route_mode, pending_fresh: args.fresh, pending_images: image_urls, hint_done: false, used_model: false, used_help: false,
        listed_sessions: Vec::new(), turns_sent: 0, caps,
    };

    if let Some(raw) = args.prompt {
        let text = if raw == "-" { read_stdin_all()? } else { raw };
        let Some(out) = chat.send_turn(&text)? else { bail!("turn cancelled by signal"); };
        if args.json || args.detach { println!("{}", serde_json::to_string_pretty(&out)?); }
        else { println!("{}", out["reply"].as_str().unwrap_or("")); for f in session::str_array(&out["files"]) { eprintln!("[outbox] {f}"); } }
        if out["cancelled"].as_bool() == Some(true) { bail!("turn cancelled by signal"); }
        return Ok(());
    }

    let mut reader = Reader::new(caps.interactive, caps.color, &chat.state_dir, &chat.providers_dir);
    if caps.interactive {
        let mode = if chat.daemon_info.is_some() { "daemon" } else { "local" };
        eprintln!("\n{}\n", format_banner(&caps, &chat.display_model_label(), mode, &chat.paths.session_id, chat.display_workspace()));
        if !chat.pending_fresh || reader.has_editor() {
            let peek = session::peek_history(&chat.paths.history);
            if !chat.pending_fresh { print_resume_recap_peek(&peek, &caps); }
            reader.seed_from_peek(&peek);
        }
    }
    let (mut stdout, mut ctrl_c_count, prompt_str) = (io::stdout(), 0u8, if caps.interactive { "› " } else { "" });

    loop {
        let (raw_text, is_literal) = match reader.read(prompt_str)? {
            InputEvent::Eof => break,
            InputEvent::Interrupted => { ctrl_c_count += 1; if ctrl_c_count >= 2 { break; } else if caps.interactive { eprintln!("{}", caps.dim("  (Ctrl-C again or /quit to exit)")); } continue; }
            InputEvent::Submitted { text, literal } => { ctrl_c_count = 0; (text, literal) }
        };
        let prompt = if is_literal {
            if raw_text.trim().is_empty() { continue; }
            raw_text
        } else {
            match commands::classify(&raw_text, Surface::Cli) {
                ParsedInput::Empty | ParsedInput::ForeignBot => continue,
                ParsedInput::Prompt(p) | ParsedInput::Literal(p) => p.to_owned(),
                ParsedInput::Usage(s) => { eprintln!("  Usage: {}", s.usage); continue; }
                ParsedInput::Suggest { original, spec } => { eprintln!("  Unknown command `{original}`. Did you mean `/{}`? {}", spec.name, caps.dim("(Prefix with // to send as text.)")); continue; }
                ParsedInput::Command { id, args } => match run_cli_cmd(&mut chat, &mut reader, id, args) { Flow::Continue => continue, Flow::Exit => break, Flow::Send(s) => s },
            }
        };
        match chat.send_turn(&prompt) {
            Ok(Some(out)) => {
                chat.turns_sent += 1;
                let raw_reply = out["reply"].as_str().unwrap_or("");
                let cancelled = out["cancelled"].as_bool() == Some(true);
                if cancelled && caps.interactive && (raw_reply.trim().is_empty() || raw_reply.trim() == "Stopped.") {
                    eprintln!("\n{}\n", caps.dim("  Stopped."));
                } else {
                    writeln!(stdout, "\n{}\n", render_reply(raw_reply, &caps))?;
                    if cancelled && caps.interactive { eprintln!("{}\n", caps.dim("  Stopped.")); }
                }
                for f in session::str_array(&out["files"]) { eprintln!("{}", caps.dim(&format!("  [outbox] {f}"))); }
                stdout.flush()?;
                if !chat.hint_done && !cancelled {
                    chat.hint_done = true;
                    let (sd, has_d) = (&chat.state_dir, chat.daemon_info.is_some());
                    if let Some(h) = maybe_first_reply_hint(sd, &caps, chat.used_model, chat.used_help, || has_d && daemon::call_with_timeout(sd, &json!({"action": "telegram_status"}), Some(Duration::from_millis(200))).ok().and_then(|v| v["paired"].as_bool()).unwrap_or(false)) {
                        eprintln!("{h}\n");
                    }
                }
            }
            Ok(None) => eprintln!("{}\n", caps.yellow("  Still stopping in background; your next message will wait for it to finish.")),
            Err(e) => {
                let s = format!("{e:#}");
                eprintln!("Error: {s}");
                if let Some(h) = actionable_error_hint(&s) { eprintln!("  {}", caps.dim(h)); }
                eprintln!();
            }
        }
    }
    if caps.interactive && chat.turns_sent > 0 {
        eprintln!("{}", caps.dim(&format!("  Resume: yohaku resume {}", chat.paths.session_id)));
    }
    Ok(())
}

enum Flow { Continue, Exit, Send(String) }

fn run_cli_cmd(chat: &mut ChatSession, reader: &mut Reader, cmd: Cmd, arg: &str) -> Flow {
    let call2 = |sd: &Path, req: Value| daemon::call_with_timeout(sd, &req, Some(Duration::from_secs(3)));
    match cmd {
        Cmd::Quit => return Flow::Exit,
        Cmd::Help | Cmd::Start => { chat.used_help = true; eprintln!("\n{}\n", commands::help(Surface::Cli)); }
        Cmd::Model => {
            chat.used_model = true;
            let dm = chat.daemon_model().map(str::to_owned);
            setup::handle_repl_model_cmd_tracked(Some(&chat.state_dir), &chat.providers_dir, arg, chat.base_provider.as_ref(), dm.as_deref(), &mut chat.active_model, &mut chat.active_profile, &mut chat.local_client);
            reader.refresh(&chat.state_dir, &chat.providers_dir);
        }
        Cmd::New => {
            let name = if arg.is_empty() { session::next_session_name(&chat.state_dir, chat.display_workspace()) } else { arg.to_owned() };
            let exists = chat.state_dir.join("sessions").join(session::sanitize_session_id(&name)).exists();
            let (verb, ws, persist) = if !exists { ("Started", chat.display_workspace().map(Path::to_path_buf), true) } else { ("Switched to", None, false) };
            activate_opened(chat, reader, SessionPaths::open(&chat.state_dir, &name, ws, persist), verb, exists);
        }
        Cmd::Use => {
            let clean = session::sanitize_session_id(arg);
            if !chat.state_dir.join("sessions").join(&clean).is_dir() { eprintln!("  No session '{arg}'. Use /new {arg} to create it."); }
            else { activate_opened(chat, reader, SessionPaths::open(&chat.state_dir, &clean, None, false), "Switched to", true); }
        }
        Cmd::Resume => if arg.is_empty() {
            show_session_list(chat, None);
        } else if let Some(id) = arg.parse::<usize>().ok().filter(|&n| (1..=chat.listed_sessions.len()).contains(&n)).map(|n| chat.listed_sessions[n - 1].clone()) {
            activate_opened(chat, reader, SessionPaths::open(&chat.state_dir, &id, None, false), "Switched to", true);
        } else if let Some(id) = exact_session_match(&chat.state_dir, arg) {
            activate_opened(chat, reader, SessionPaths::open(&chat.state_dir, &id, None, false), "Switched to", true);
        } else {
            match session::find_sessions(&chat.state_dir, Some(arg), 15) {
                Ok((items, _)) if items.is_empty() => eprintln!("  No session matching '{arg}'."),
                Ok((items, _)) if items.len() == 1 || items[0].id.eq_ignore_ascii_case(arg) => activate_opened(chat, reader, SessionPaths::open(&chat.state_dir, &items[0].id, None, false), "Switched to", true),
                Ok((items, more)) => render_and_cache_sessions(chat, &items, more),
                Err(e) => eprintln!("  Resume error: {e:#}"),
            }
        },
        Cmd::Workspace => if arg.is_empty() {
            eprintln!("  Workspace: {}", setup::compact_path(&chat.paths.workspace));
        } else {
            let opened = session::resolve_workspace(PathBuf::from(arg.trim().trim_matches(['"', '\'']))).and_then(|ws| SessionPaths::open_project(&chat.state_dir, ws));
            activate_opened(chat, reader, opened, "Workspace", false);
        },
        Cmd::Sessions => show_session_list(chat, (!arg.is_empty()).then_some(arg)),
        Cmd::Status => {
            let t = (!arg.is_empty()).then_some(arg).or(Some(chat.paths.session_id.as_str()));
            let r = call2(&chat.state_dir, json!({"action": "status", "session": t})).unwrap_or_else(|_| daemon::status_snapshot(&chat.state_dir, t, &[], None));
            if let Some(sid) = r["session"].as_str() {
                let st = if r["running"].as_bool() == Some(true) { "running".into() } else {
                    match r["turn_state"]["state"].as_str() {
                        Some("idle") | None => "idle".into(),
                        Some(last) => format!("idle · last turn {last}"),
                    }
                };
                eprintln!("  {sid}: {st}");
            }
            else { let act = session::str_array(&r["active"]); eprintln!("  active: {}", if act.is_empty() { "none".into() } else { act.join(", ") }); }
        }
        Cmd::Reset => match if chat.daemon_info.is_some() { call2(&chat.state_dir, json!({"action": "reset", "session": chat.paths.session_id})).map(|_| ()) } else { chat.paths.reset() } {
            Ok(()) => eprintln!("  Session '{}' reset.", chat.paths.session_id),
            Err(e) => eprintln!("  Reset error: {e:#}"),
        },
        Cmd::Stop => {
            let (s, all) = if arg.eq_ignore_ascii_case("all") { (String::new(), true) } else if !arg.is_empty() { (arg.to_owned(), false) } else { (chat.paths.session_id.clone(), false) };
            match call2(&chat.state_dir, json!({"action": "stop", "session": s, "all": all})) {
                Ok(v) => { let l = session::str_array(&v["cancelled"]); eprintln!("  {}", if l.is_empty() { "Nothing is running.".into() } else { format!("Stopped: {}", l.join(", ")) }); }
                Err(e) => eprintln!("  Stop error: {e:#}"),
            }
        }
        Cmd::Meter => {
            let m = chat.paths.load_meter();
            if chat.caps.interactive { eprintln!("{}", format_meter_human(&m)); }
            else { eprintln!("  {}", m.summary_line()); }
        }
        Cmd::Memory => eprintln!("{}", indent_block(&memory::format_memory_overview(&chat.state_dir, &chat.paths.session_id))),
        Cmd::Consolidate => {
            let t = if arg.eq_ignore_ascii_case("all") { None } else if !arg.is_empty() { Some(arg.to_owned()) } else { Some(chat.paths.session_id.clone()) };
            let msg = if chat.daemon_info.is_some() { daemon::call(&chat.state_dir, &json!({"action": "consolidate", "session": t})).map(|v| v["summary"].as_str().unwrap_or("Done.").to_owned()) }
                else { chat.local_client.as_ref().map(ModelClient::config).context("missing local provider").and_then(|c| memory::consolidate(&chat.state_dir, c, &chat.local_opts, t.as_deref(), &[], "manual", None)) }
                .unwrap_or_else(|e| format!("Consolidate error: {e:#}"));
            eprintln!("  {msg}");
        }
        Cmd::Skills => { let s = session::list_skills(&chat.state_dir); eprintln!("  {}", if s.is_empty() { "No skills learned yet.".into() } else { s.join(", ") }); }
        Cmd::Schedules => eprintln!("{}", indent_block(&schedule::format_summary(&schedule::load(&chat.state_dir)))),
        Cmd::Secrets => { let l = secrets::list_names(&chat.state_dir); if l.is_empty() { eprintln!("  No blind secrets stored."); } else { l.iter().for_each(|n| eprintln!("  {}", secrets::env_var_name(n))); } }
        Cmd::Handoff => {
            let mut p = arg.split_whitespace();
            let (mode, target) = (p.next().unwrap_or(""), p.next());
            if mode != "browser" && !(mode == "secret" && target.is_some()) { eprintln!("  Usage: /handoff <secret NAME | browser>"); }
            else if chat.daemon_info.is_some() {
                match call2(&chat.state_dir, json!({"action": "handoff", "mode": mode, "name": target, "session": chat.paths.session_id, "ttl": 300})) {
                    Ok(r) if r["ready"].as_bool() == Some(true) => eprintln!("  One-time handoff ({}s): {}", r["expires_in_s"], r["url"].as_str().unwrap_or("")),
                    Ok(_) => eprintln!("  Handoff hub unavailable; run `yohaku handoff {mode}` directly."),
                    Err(e) => eprintln!("  Handoff error: {e:#}"),
                }
            } else {
                match handoff::start(&chat.state_dir, mode, target, None, 300, false) {
                    Ok(s) => { eprintln!("  One-time handoff ({}s): {}", s.expires_in_s, s.url); let _ = s.wait(); }
                    Err(e) => eprintln!("  Handoff error: {e:#}"),
                }
            }
        }
        Cmd::Telegram => {
            if let Err(e) = telegram::pairing::run_cli_telegram(&chat.state_dir, (!arg.is_empty()).then_some(arg)) { eprintln!("  Error: {e:#}"); }
            if chat.daemon_info.is_none() { chat.daemon_info = daemon::ping(&chat.state_dir, 300); }
        }
        Cmd::Doctor => if let Err(e) = setup::run_doctor(&chat.state_dir) { eprintln!("  Doctor error: {e:#}"); },
        Cmd::Image => match encode_images(&[PathBuf::from(arg.trim().trim_matches(['"', '\'']))]) {
            Ok(mut u) => { chat.pending_images.append(&mut u); eprintln!("  Attached image ({} queued).", chat.pending_images.len()); }
            Err(e) => eprintln!("  Image error: {e:#}"),
        },
        Cmd::Compose => match compose_in_editor() {
            Ok(Some(t)) => return Flow::Send(t),
            Ok(None) => eprintln!("  Empty draft discarded."),
            Err(e) => eprintln!("  Compose error: {e:#}"),
        },
        Cmd::Cdp => eprintln!("  {}", chrome_cdp::discover(Some(&chat.state_dir), chat.local_opts.chrome_cdp.as_deref(), chat.local_opts.chrome_data_dir.as_deref()).map_or_else(|| "No active Chrome CDP (`yohaku browser`).".into(), |e| format!("CDP: {}", e.ws_url))),
    }
    Flow::Continue
}

fn fmt_commas(n: u64) -> String {
    let s = n.to_string();
    s.chars().enumerate().fold(String::with_capacity(s.len() + s.len() / 3), |mut out, (i, ch)| {
        if i > 0 && (s.len() - i).is_multiple_of(3) { out.push(','); }
        out.push(ch); out
    })
}

fn format_meter_human(m: &session::Meter) -> String {
    let pl = |n: u64, w: &str| format!("{n} {w}{}", if n == 1 { "" } else { "s" });
    let cost = if m.pricing_configured { format!(" · est ${:.4}", m.estimated_cost_usd) } else { String::new() };
    format!("  {} · {} · {} · {:.1}s{cost}\n  Tokens: {} in · {} out · {} cached · ctx {}", pl(m.turns, "turn"), pl(m.model_calls, "call"), pl(m.tool_calls, "tool"), m.elapsed_ms as f64 / 1000.0, fmt_commas(m.input_tokens), fmt_commas(m.output_tokens), fmt_commas(m.cached_tokens), fmt_commas(m.last_context_tokens))
}

fn format_ago(t: SystemTime) -> String {
    match SystemTime::now().duration_since(t).unwrap_or_default().as_secs() {
        0..=59 => "just now".into(),
        s @ 60..=3599 => format!("{}m ago", s / 60),
        s @ 3600..=86_399 => format!("{}h ago", s / 3600),
        s @ 86_400..=1_209_599 => format!("{}d ago", s / 86_400),
        s => format!("{}w ago", s / 604_800),
    }
}

fn open_initial_session(state_dir: &Path, workspace: Option<PathBuf>, session_arg: Option<String>) -> Result<SessionPaths> {
    if let Some(w) = workspace {
        let ws = session::resolve_workspace(w)?;
        return match session_arg {
            Some(sid) => SessionPaths::open(state_dir, &sid, Some(ws), true),
            None => SessionPaths::open_project(state_dir, ws),
        };
    }
    if let Some(sid) = session_arg {
        let clean = session::sanitize_session_id(&sid);
        let has_bound = state_dir.join("sessions").join(&clean).join("workspace.txt").is_file();
        let inherited = (!has_bound).then(|| session::env_str("YOHAKU_WORKSPACE")).flatten().map(|w| session::resolve_workspace(PathBuf::from(w))).transpose()?;
        return SessionPaths::open(state_dir, &clean, inherited, false);
    }
    if let Some(env_ws) = session::env_str("YOHAKU_WORKSPACE") {
        return SessionPaths::open(state_dir, "default", Some(session::resolve_workspace(PathBuf::from(env_ws))?), false);
    }
    let home = session::env_str("HOME").or_else(|| session::env_str("USERPROFILE")).map(PathBuf::from);
    match std::env::current_dir().ok().and_then(|c| session::infer_project(&c, home.as_deref(), state_dir)) {
        Some(ws) => SessionPaths::open_project(state_dir, ws),
        None => SessionPaths::open(state_dir, "default", None, false),
    }
}

fn exact_session_match(state_dir: &Path, query: &str) -> Option<String> {
    let q = query.trim();
    if q.is_empty() { return None; }
    let clean = session::sanitize_session_id(q);
    (clean == q && state_dir.join("sessions").join(&clean).is_dir()).then_some(clean)
}

fn format_session_list(items: &[session::SessionSummary], more: bool, active: Option<&str>, caps: &TerminalCaps, in_chat: bool) -> String {
    if items.is_empty() { return "  No recent sessions found.".into(); }
    let (max_w, mut out) = (caps.columns.saturating_sub(6).clamp(32, 92), Vec::new());
    for (i, s) in items.iter().enumerate() {
        let mut meta = vec![format_ago(s.modified)];
        if s.turns > 0 { meta.push(format!("{} {}", s.turns, if s.turns == 1 { "turn" } else { "turns" })); }
        if let Some(ref ws) = s.workspace { meta.push(setup::compact_path(ws)); }
        let id_disp = clip_width(&format!("{}{}", s.id, if active == Some(s.id.as_str()) { " (active)" } else { "" }), 24);
        out.push(format!("  {:>2}  {}{} {}", i + 1, caps.bold(&id_disp), " ".repeat(24usize.saturating_sub(id_disp.chars().count())), caps.dim(&meta.join(" · "))));
        if let Some(ref prev) = s.preview { out.push(format!("      {}", clip_width(prev, max_w))); }
    }
    let hint = if in_chat { "/resume <n|text> · /sessions <text> to filter" } else { "yohaku resume [query]" };
    let count = if more { format!("{}+", items.len()) } else { items.len().to_string() };
    out.push(caps.dim(&format!("  Showing {count} · {hint}")));
    out.join("\n")
}

fn print_resume_recap_peek(peek: &session::HistoryPeek, caps: &TerminalCaps) {
    if !caps.interactive || peek.head_fallback { return; }
    let Some(last_u) = peek.prompts.first() else { return; };
    let max_w = caps.columns.saturating_sub(12).clamp(28, 86);
    eprintln!("{}\n{}\n", caps.dim(&format!("  you:    {}", clip_width(last_u, max_w))), caps.dim(&format!("  yohaku: {}", clip_width(peek.reply.as_deref().unwrap_or("(no reply yet)"), max_w))));
}

fn activate_opened(chat: &mut ChatSession, reader: &mut Reader, opened: Result<SessionPaths>, verb: &str, recap: bool) {
    match opened {
        Ok(paths) => {
            chat.commit_session(paths);
            reader.refresh(&chat.state_dir, &chat.providers_dir);
            if verb == "Workspace" {
                eprintln!("  Workspace: {} (session '{}').", setup::compact_path(&chat.paths.workspace), chat.paths.session_id);
            } else {
                let ws_note = chat.display_workspace().map_or_else(String::new, |w| format!(" ({})", setup::compact_path(w)));
                eprintln!("  {verb} session '{}'{ws_note}.", chat.paths.session_id);
            }
            if chat.caps.interactive && (recap || reader.has_editor()) {
                let peek = session::peek_history(&chat.paths.history);
                reader.seed_from_peek(&peek);
                if recap { print_resume_recap_peek(&peek, &chat.caps); }
            }
        }
        Err(e) => eprintln!("  {} error: {e:#}", if verb == "Workspace" { "Workspace" } else { "Session" }),
    }
}

fn render_and_cache_sessions(chat: &mut ChatSession, items: &[session::SessionSummary], more: bool) {
    chat.listed_sessions = items.iter().map(|s| s.id.clone()).collect();
    eprintln!("{}", format_session_list(items, more, Some(&chat.paths.session_id), &chat.caps, true));
}

fn show_session_list(chat: &mut ChatSession, filter: Option<&str>) {
    match session::find_sessions(&chat.state_dir, filter, 15) {
        Ok((items, more)) => render_and_cache_sessions(chat, &items, more),
        Err(e) => eprintln!("  Sessions error: {e:#}"),
    }
}

pub fn run_sessions_tty(state_dir: &Path, query: Option<&str>) -> Result<()> {
    let (items, more) = session::find_sessions(state_dir, query, 15)?;
    println!("{}", format_session_list(&items, more, None, &TerminalCaps::detect(false, false), false));
    Ok(())
}

fn resolve_unique_query(state_dir: &Path, q: &str) -> Result<String> {
    if let Some(id) = exact_session_match(state_dir, q) { return Ok(id); }
    let (m, _) = session::find_sessions(state_dir, Some(q), 5)?;
    anyhow::ensure!(!m.is_empty(), "no session matching '{q}'");
    anyhow::ensure!(m.len() == 1 || m[0].id.eq_ignore_ascii_case(q.trim()), "multiple sessions match '{q}': {}; enter a more specific name or number", m.iter().map(|x| x.id.as_str()).collect::<Vec<_>>().join(", "));
    Ok(m[0].id.clone())
}

pub fn run_resume(query: Option<String>, state_dir: &Path, options: &AgentOptions) -> Result<()> {
    if let Some(id) = query.as_deref().and_then(|q| exact_session_match(state_dir, q)) {
        return run_chat(ChatArgs { session: Some(id), ..ChatArgs::default() }, state_dir, options, None);
    }
    let (items, more) = session::find_sessions(state_dir, query.as_deref(), 15)?;
    anyhow::ensure!(!items.is_empty(), "{}", query.as_deref().map_or_else(|| "no recent sessions found".into(), |q| format!("no session matching '{q}'")));
    let chosen = if query.as_deref().is_some_and(|q| items.len() == 1 || items[0].id.eq_ignore_ascii_case(q.trim())) {
        items[0].id.clone()
    } else {
        anyhow::ensure!(io::stdin().is_terminal() && io::stdout().is_terminal(), "multiple sessions match; pass a specific session name (run `yohaku sessions` to list)");
        eprintln!("\n{}\n", format_session_list(&items, more, None, &TerminalCaps::detect(false, false), false));
        print!("  Resume [1-{}, name, or Enter for 1]: ", items.len()); io::stdout().flush()?;
        let mut line = String::new();
        if io::stdin().lock().read_line(&mut line)? == 0 { return Ok(()); }
        match line.trim() {
            "" => items[0].id.clone(),
            s => if let Ok(n) = s.parse::<usize>() {
                anyhow::ensure!((1..=items.len()).contains(&n), "choose a number between 1 and {}", items.len());
                items[n - 1].id.clone()
            } else {
                resolve_unique_query(state_dir, s)?
            },
        }
    };
    run_chat(ChatArgs { session: Some(chosen), ..ChatArgs::default() }, state_dir, options, None)
}
