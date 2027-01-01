use crate::{
    chrome_cdp, config, daemon,
    model::{self, ProviderConfig},
    secrets,
    session::{self, env_str, http_fast},
    telegram,
};
use anyhow::{anyhow, bail, ensure, Context, Result};
use serde_json::Value;
use std::{
    fmt::Write as _,
    fs,
    io::{self, BufRead, IsTerminal, Read, Write},
    net::{SocketAddr, TcpStream},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

pub fn missing_profile<'a>(dir: &Path, prof: Option<&'a str>) -> Option<&'a str> { prof.filter(|p| !model::has_saved_profile(dir, p)) }

fn classify_provider(c: &ProviderConfig) -> (&'static str, &'static str) {
    match c.protocol {
        model::Protocol::OpenAiResponses if c.url.contains("/backend-api/codex") => ("OpenAI Codex", "codex"),
        model::Protocol::OpenAiResponses => ("OpenAI", "openai"),
        model::Protocol::Anthropic => ("Anthropic", "anthropic"),
        model::Protocol::Agy => ("Antigravity CLI", "agy"),
        model::Protocol::OpenAiCompat if c.url.contains("generativelanguage.googleapis.com") => ("Google Gemini", "gemini"),
        model::Protocol::OpenAiCompat if c.url.contains("openrouter.ai") => ("OpenRouter", "openai_compat"),
        model::Protocol::OpenAiCompat if is_loopback_url(&c.url) && c.url.contains(":11434") => ("Ollama", "openai_compat"),
        model::Protocol::OpenAiCompat => ("OpenAI-compatible", "openai_compat"),
    }
}

pub fn friendly_protocol(c: &ProviderConfig) -> &'static str { classify_provider(c).0 }

fn fmt_provider(c: &ProviderConfig) -> String { format!("{} ({}, effort: {})", c.model, friendly_protocol(c), c.effort.as_deref().unwrap_or("default")) }

fn is_loopback_url(url: &str) -> bool {
    let rest = url.strip_prefix("http://").or_else(|| url.strip_prefix("https://")).unwrap_or(url);
    let host = rest.split(['/', '?']).next().unwrap_or("");
    host.starts_with("localhost") || host.starts_with("127.0.0.1") || host.starts_with("[::1]")
}

pub(crate) fn compact_path(p: &Path) -> String {
    let s = if let Some(home) = env_str("HOME") {
        let hp = PathBuf::from(&home);
        p.strip_prefix(&hp).map_or_else(|_| p.display().to_string(), |rel| format!("~/{}", rel.display()))
    } else { p.display().to_string() };
    if s.len() <= 54 { return s; }
    let mut parts = p.components().rev().take(2).map(|c| c.as_os_str().to_string_lossy().into_owned()).collect::<Vec<_>>();
    parts.reverse();
    if parts.is_empty() { s } else { format!("…/{}", parts.join("/")) }
}

fn known_provider_preset(name: &str) -> Option<(&'static str, &'static str)> {
    match name.trim().to_ascii_lowercase().as_str() {
        "groq" => Some(("Groq", "https://api.groq.com/openai/v1")),
        "together" => Some(("Together AI", "https://api.together.xyz/v1")),
        "fireworks" => Some(("Fireworks AI", "https://api.fireworks.ai/inference/v1")),
        "deepseek" => Some(("DeepSeek", "https://api.deepseek.com/v1")),
        "mistral" => Some(("Mistral", "https://api.mistral.ai/v1")),
        "xai" | "grok" => Some(("xAI", "https://api.x.ai/v1")),
        _ => None,
    }
}

fn ensure_private_dir(dir: &Path) -> Result<()> { fs::create_dir_all(dir)?; #[cfg(unix)] { use std::os::unix::fs::PermissionsExt; let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700)); } Ok(()) }

/// Pure in-process `$PATH` executable lookup (zero `which`/`where` subprocess forks).
fn on_path(bin: &str) -> bool {
    let Some(paths) = std::env::var_os("PATH") else { return false; };
    #[cfg(windows)]
    let exts: Vec<String> = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into()).split(';').map(str::to_owned).collect();
    for dir in std::env::split_paths(&paths) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let cand = dir.join(bin);
            if fs::metadata(&cand).is_ok_and(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0)) { return true; }
        }
        #[cfg(windows)]
        {
            if dir.join(bin).is_file() || exts.iter().any(|e| dir.join(format!("{bin}{e}")).is_file()) { return true; }
        }
    }
    false
}

// ---- Local provider discovery & zero-token live model hints (never hardcoded) ----

struct Candidate { proto: &'static str, label: &'static str, evidence: String, model_hint: Option<String>, base_url: Option<String> }

fn codex_config_model() -> Option<String> {
    let path = env_str("CODEX_HOME").map(PathBuf::from).or_else(|| env_str("HOME").map(|h| PathBuf::from(h).join(".codex")))?.join("config.toml");
    parse_codex_model(&fs::read_to_string(path).ok()?)
}

fn parse_codex_model(raw: &str) -> Option<String> {
    raw.lines().map(str::trim).take_while(|t| !t.starts_with('[')).find_map(|t| {
        let (k, v) = (!t.is_empty() && !t.starts_with('#')).then(|| t.split_once('='))??;
        (k.trim() == "model").then(|| v.split('#').next().unwrap_or("").trim().trim_matches(['"', '\'']).trim())
            .filter(|val| !val.is_empty()).map(str::to_owned)
    })
}

/// Raw loopback HTTP/1.0 probe for Ollama (zero TLS/reqwest client setup when absent).
fn probe_ollama_local(budget: Duration) -> Option<(usize, String)> {
    let mut s = TcpStream::connect_timeout(&SocketAddr::from(([127, 0, 0, 1], 11434)), budget.min(Duration::from_millis(120))).ok()?;
    let _ = s.set_read_timeout(Some(budget.min(Duration::from_millis(180))));
    let _ = s.set_write_timeout(Some(Duration::from_millis(100)));
    s.write_all(b"GET /api/tags HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n").ok()?;
    let mut raw = Vec::with_capacity(2048);
    let _ = s.take(128 * 1024).read_to_end(&mut raw);
    let body = raw.windows(4).position(|w| w == b"\r\n\r\n").map(|i| &raw[i + 4..])?;
    let v: Value = serde_json::from_slice(body).ok()?;
    let mut iter = v["models"].as_array()?.iter().filter_map(|m| m["name"].as_str());
    let first = iter.next()?.to_owned();
    Some((1 + iter.count(), first))
}

fn discover_candidates(budget: Duration) -> Vec<Candidate> {
    let mut out = Vec::new();
    let snap = config::process_env_snapshot();
    let has = |k: &str| snap.get(k).is_some_and(|v| !v.trim().is_empty());
    if has("OPENAI_API_KEY") { out.push(Candidate { proto: "openai", label: "OpenAI", evidence: "OPENAI_API_KEY in env".into(), model_hint: env_str("OPENAI_MODEL"), base_url: None }); }
    if has("ANTHROPIC_API_KEY") { out.push(Candidate { proto: "anthropic", label: "Anthropic", evidence: "ANTHROPIC_API_KEY in env".into(), model_hint: env_str("ANTHROPIC_MODEL"), base_url: None }); }
    if has("GEMINI_API_KEY") || has("GOOGLE_API_KEY") {
        let var = if has("GEMINI_API_KEY") { "GEMINI_API_KEY" } else { "GOOGLE_API_KEY" };
        out.push(Candidate { proto: "gemini", label: "Google Gemini", evidence: format!("{var} in env"), model_hint: env_str("GEMINI_MODEL"), base_url: None });
    }
    if model::codex_auth_path().is_file() { out.push(Candidate { proto: "codex", label: "OpenAI Codex", evidence: "~/.codex/auth.json".into(), model_hint: codex_config_model(), base_url: None }); }
    if on_path("agy") { out.push(Candidate { proto: "agy", label: "Antigravity CLI", evidence: "`agy` on PATH".into(), model_hint: env_str("AGY_MODEL"), base_url: None }); }
    if let Some((n, first)) = probe_ollama_local(budget) {
        out.push(Candidate { proto: "openai_compat", label: "Ollama (local)", evidence: format!("Ollama at {} ({n} models)", model::OLLAMA_URL), model_hint: Some(first), base_url: Some(model::OLLAMA_URL.into()) });
    }
    out
}

fn fetch_live_models(proto: &str, api_key: Option<&str>, base_url: Option<&str>) -> Result<(bool, Vec<String>)> {
    let p = proto.trim().to_ascii_lowercase();
    if matches!(p.as_str(), "codex" | "agy") { return Ok((false, Vec::new())); }
    let key = api_key.map(str::trim).filter(|s| !s.is_empty());
    let (url, auth_kind, is_gem) = match p.as_str() {
        "openai" | "openai_responses" => (format!("{}/models", base_url.unwrap_or("https://api.openai.com/v1").trim_end_matches('/')), "bearer", false),
        "anthropic" | "anthropic_compat" => (format!("{}/models", base_url.unwrap_or("https://api.anthropic.com/v1").trim_end_matches('/')), "anthropic", false),
        "gemini" => ("https://generativelanguage.googleapis.com/v1beta/models".into(), "gemini", true),
        "openrouter" => ("https://openrouter.ai/api/v1/models".into(), "public", false),
        "openai_compat" | "ollama" => (format!("{}/models", base_url.unwrap_or(model::OLLAMA_URL).trim_end_matches('/')), "bearer_opt", false),
        _ => return Ok((false, Vec::new())),
    };
    if matches!(auth_kind, "bearer" | "anthropic" | "gemini") && key.is_none() { return Ok((false, Vec::new())); }
    if auth_kind == "bearer_opt" && key.is_none() && !is_loopback_url(&url) { return Ok((false, Vec::new())); }
    let mut req = http_fast().get(&url);
    match (auth_kind, key) {
        ("bearer" | "bearer_opt" | "public", Some(k)) => req = req.header("Authorization", format!("Bearer {k}")),
        ("anthropic", Some(k)) => req = req.header("x-api-key", k).header("anthropic-version", "2023-06-01"),
        ("gemini", Some(k)) => req = req.header("x-goog-api-key", k),
        _ => {}
    }
    let resp = req.send().map_err(|e| anyhow!("model probe failed: {}", e.without_url()))?;
    if !resp.status().is_success() { bail!("HTTP {}", resp.status().as_u16()); }
    let data: Value = resp.json().map_err(|e| anyhow!("decode models: {}", e.without_url()))?;
    let mut items: Vec<(u64, &str)> = if is_gem {
        data["models"].as_array().into_iter().flatten().filter_map(|m| m["name"].as_str().map(|s| (0, s.strip_prefix("models/").unwrap_or(s)))).collect()
    } else {
        data["data"].as_array().into_iter().flatten().filter_map(|m| m["id"].as_str().map(|s| (m["created"].as_u64().unwrap_or(0), s))).collect()
    };
    // Sort newest first when `created` timestamps exist, then alphabetically, deduplicating borrowed IDs.
    items.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(b.1)));
    let (mut models, mut seen) = (Vec::with_capacity(items.len()), std::collections::HashSet::with_capacity(items.len()));
    for (_, id) in items { if seen.insert(id) { models.push(id.to_owned()); } }
    Ok((key.is_some() && auth_kind != "public", models))
}

// ---- Provider prompts, first-run onboarding, and setup wizard ----

fn prompt_model_with_live_hints(proto: &str, api_key: Option<&str>, base_url: Option<&str>, hint: Option<&str>, req_m: bool) -> Result<Option<String>> {
    let mut live_list = Vec::new();
    if io::stdin().is_terminal() {
        if let Ok((verified, models)) = fetch_live_models(proto, api_key, base_url) {
            if verified { println!("  Credentials verified (zero-token check)."); }
            live_list = models.into_iter().take(5).collect();
            if !live_list.is_empty() {
                println!("  Available models (showing up to 5):");
                for (i, m) in live_list.iter().enumerate() { println!("    {}) {m}", i + 1); }
            }
        }
    }
    let label = match (req_m, hint, live_list.is_empty()) {
        (true, Some(h), _) => format!("  Model name [Enter for {h}]: "),
        (true, None, false) => "  Model name (or number 1-5): ".into(),
        (true, None, true) => "  Model name: ".into(),
        (false, Some(h), _) => format!("  Default model name [Enter for {h}]: "),
        (false, None, false) => "  Default model name (number 1-5, name, or Enter to skip): ".into(),
        (false, None, true) => "  Default model name (Enter to skip): ".into(),
    };
    let pick = |raw: &str| raw.parse::<usize>().ok().filter(|n| (1..=live_list.len()).contains(n)).map_or_else(|| raw.to_owned(), |n| live_list[n - 1].clone());
    loop {
        let val = prompt_line(&label)?;
        if !val.is_empty() { return Ok(Some(pick(&val))); }
        if hint.is_some() || !req_m { return Ok(hint.map(str::to_owned)); }
    }
}

fn vendor_env_key(proto: &str) -> (Option<&'static str>, Option<String>) {
    match proto {
        "openai" => (Some("OPENAI_API_KEY"), env_str("OPENAI_API_KEY")),
        "anthropic" => (Some("ANTHROPIC_API_KEY"), env_str("ANTHROPIC_API_KEY")),
        "gemini" => (Some("GEMINI_API_KEY"), env_str("GEMINI_API_KEY").or_else(|| env_str("GOOGLE_API_KEY"))),
        _ => (None, None),
    }
}

#[allow(clippy::too_many_arguments)]
fn finalize_provider_lines(proto: &str, key_to_write: Option<&str>, probe_key: Option<&str>, url: Option<&str>, hint: Option<&str>, req_m: bool, ask_effort: bool, agy_skip: bool) -> Result<Vec<String>> {
    let m = prompt_model_with_live_hints(proto, probe_key, url, hint, req_m)?;
    let eff = if ask_effort { prompt_line("  Reasoning effort [none/minimal/low/medium/high/xhigh/max] (Enter for default): ")? } else { String::new() };
    let mut lines = model::build_profile_env_lines(proto, m.as_deref(), key_to_write, url, Some(&eff))?;
    if agy_skip { lines.push("YOHAKU_AGY_PERMISSIONS=skip".into()); }
    Ok(lines)
}

fn confirm_hidden_key_note(key: &str, env_fallback: bool, needs_key: bool) -> bool {
    let missing = key.trim().is_empty() && needs_key && !env_fallback;
    if io::stdin().is_terminal() {
        if !key.trim().is_empty() { println!("  API key received."); }
        else if missing { println!("  Note: no API key set — add one before sending requests."); }
    }
    missing
}

fn prompt_provider_env_opts(req_m: bool, ask_effort: bool, preset_name: Option<&str>) -> Result<(Vec<String>, &'static str, bool)> {
    if let Some((pname, (label, preset_url))) = preset_name.and_then(|n| known_provider_preset(n).map(|p| (n, p))) {
        println!("  Add provider profile '{pname}' — {label} ({preset_url})");
        let k = read_hidden("  API key (Enter to skip): ")?;
        let missing = confirm_hidden_key_note(&k, false, !is_loopback_url(preset_url));
        let lines = finalize_provider_lines("openai_compat", Some(&k), (!k.trim().is_empty()).then_some(k.as_str()), Some(preset_url), None, req_m, ask_effort, false)?;
        return Ok((lines, "openai_compat", missing));
    }
    println!("  1) OpenAI (Responses API)\n  2) Anthropic (Claude)\n  3) Google Gemini\n  4) OpenAI-compatible (Ollama, Groq, vLLM, LiteLLM, custom URL)\n  5) OpenAI Codex (uses `codex login`)\n  6) OpenRouter\n  7) Antigravity CLI (uses `agy login`)");
    let kh = if req_m { "" } else { " (Enter to reuse env)" };
    let Some(choice) = prompt_raw("  Choose [1-7] (default 1): ")? else { bail!("interactive setup aborted (EOF); pass --protocol for non-interactive use"); };
    let (mut agy_skip, mut missing_key) = (false, false);
    let (proto, sug, url, mut key, env_key, key_var, model_hint) = match choice.as_str() {
        "" | "1" | "2" | "3" | "6" => {
            let (p, lbl) = match choice.as_str() { "2" => ("anthropic", "Anthropic"), "3" => ("gemini", "Gemini"), "6" => ("openrouter", "OpenRouter"), _ => ("openai", "OpenAI") };
            let (kv, ek) = vendor_env_key(p);
            let k = read_hidden(&format!("  {lbl} API key{kh}: "))?;
            missing_key = confirm_hidden_key_note(&k, ek.is_some(), true);
            (p, p, None, Some(k), ek, kv, None)
        }
        "4" => {
            let u = Some(prompt_line(&format!("  Base URL (Enter for Ollama {}): ", model::OLLAMA_URL))?).filter(|s| !s.is_empty()).unwrap_or_else(|| model::OLLAMA_URL.into());
            model::validate_base_url(&u)?;
            let k = read_hidden("  API key (Enter to skip): ")?;
            missing_key = confirm_hidden_key_note(&k, false, !is_loopback_url(&u));
            ("openai_compat", if u == model::OLLAMA_URL { "ollama" } else { "local" }, Some(u), Some(k), None, None, None)
        }
        "5" => {
            if !model::codex_auth_path().is_file() { println!("  Note: {} not found — run `codex login` before chatting.", model::codex_auth_path().display()); }
            ("codex", "codex", None, None, None, None, codex_config_model())
        }
        "7" => {
            if !on_path("agy") { println!("  Note: `agy` not found on PATH — install Antigravity CLI and run `agy login` before chatting."); }
            agy_skip = confirm("  Skip agy permission prompts for unattended Telegram/daemon use? [y/N]: ", false)?;
            ("agy", "agy", None, None, None, None, env_str("AGY_MODEL"))
        }
        other => bail!("invalid provider choice '{other}' (enter 1-7)"),
    };
    if req_m && key.as_deref().is_none_or(|s| s.trim().is_empty()) {
        if let (Some(kv), Some(ref saved)) = (key_var, &env_key) {
            if config::process_env_snapshot().get(kv).is_none_or(|v| v.trim().is_empty()) { key = Some(saved.clone()); missing_key = false; }
        }
    }
    let probe_key = key.as_deref().filter(|s| !s.trim().is_empty()).or(env_key.as_deref());
    Ok((finalize_provider_lines(proto, key.as_deref(), probe_key, url.as_deref(), model_hint.as_deref(), req_m, ask_effort, agy_skip)?, sug, missing_key))
}

fn configure_candidate(c: &Candidate) -> Result<Vec<String>> {
    let key = vendor_env_key(c.proto).1;
    finalize_provider_lines(c.proto, None, key.as_deref(), c.base_url.as_deref(), c.model_hint.as_deref(), true, false, false)
}

fn choose_provider(advanced: bool, single_confirm: bool) -> Result<Vec<String>> {
    let cands = if io::stdin().is_terminal() && !advanced { discover_candidates(Duration::from_millis(300)) } else { Vec::new() };
    match cands.as_slice() {
        [only] if single_confirm => {
            println!("  Found: {} ({})", only.label, only.evidence);
            if confirm("  Use this provider? [Y/n, or 'other']: ", true)? { return configure_candidate(only); }
        }
        many if !many.is_empty() => {
            println!("  Detected providers:");
            for (i, c) in many.iter().enumerate() {
                let h = c.model_hint.as_deref().map_or_else(String::new, |m| format!(" · {m}"));
                println!("    {}) {} — {}{h}", i + 1, c.label, c.evidence);
            }
            println!("    {}) Choose another provider", many.len() + 1);
            let raw = prompt_line(&format!("  Choose [1-{}] (default 1): ", many.len() + 1))?;
            let idx = if raw.is_empty() { 1 } else { raw.parse::<usize>().unwrap_or(many.len() + 1) };
            if (1..=many.len()).contains(&idx) { return configure_candidate(&many[idx - 1]); }
        }
        _ => {}
    }
    Ok(prompt_provider_env_opts(true, advanced, None)?.0)
}

fn save_base_model_lines(env_lines: &[String]) -> Result<PathBuf> {
    let cfg = config::default_config_path();
    config::replace_model_config(&cfg, env_lines)?;
    config::reload_config_env();
    Ok(cfg)
}

pub fn run_first_run_onboarding(state_dir: &Path) -> Result<()> {
    fs::create_dir_all(state_dir)?;
    ensure_private_dir(&session::default_config_dir())?;
    println!("\n  yohaku — quick setup\n");
    let cfg = save_base_model_lines(&choose_provider(false, true)?)?;
    println!("  Saved to {}. Ready.", compact_path(&cfg));
    Ok(())
}

pub fn run_setup(state_dir: &Path) -> Result<()> { run_setup_with_options(state_dir, None, false) }

pub fn run_setup_with_options(state_dir: &Path, only: Option<&str>, advanced: bool) -> Result<()> {
    ensure_private_dir(&session::default_config_dir())?;
    fs::create_dir_all(state_dir)?;
    let sections: Vec<String> = only.map(|s| s.split(',').map(|p| p.trim().to_ascii_lowercase()).filter(|p| !p.is_empty()).collect()).unwrap_or_default();
    for s in &sections { ensure!(matches!(s.as_str(), "model" | "telegram" | "browser" | "service"), "unknown --only section '{s}' (use: model, telegram, browser, service)"); }
    let want = |name: &str| sections.is_empty() || sections.iter().any(|s| s == name);
    let ask_or_only = |q: &str| -> Result<bool> { Ok(!sections.is_empty() || confirm(q, false)?) };

    if sections.is_empty() { println!("=== Yohaku Setup ==="); }
    if want("model") {
        let cfg = save_base_model_lines(&choose_provider(advanced, false)?)?;
        println!("  Saved model config to {}", cfg.display());
    }
    if want("telegram") && ask_or_only("\nConnect Telegram bot now? [y/N]: ")? {
        if let Err(e) = telegram::pairing::run_cli_telegram(state_dir, None) { eprintln!("  Telegram setup note: {e:#}"); }
    }
    if want("browser") && ask_or_only("Open Yohaku's signed-in Chrome now? [y/N]: ")? {
        if let Err(e) = chrome_cdp::launch_browser_with_profile(state_dir, None, 9222, false, None) { eprintln!("  Browser launch skipped: {e:#}"); }
    }
    if want("service") && ask_or_only("Install & start background service? [y/N]: ")? {
        maybe_offer_env_key_copy()?;
        service_cmd(state_dir, "install")?;
    }
    if sections.is_empty() { println!("Done! Run `yohaku` to chat, or `yohaku doctor` to verify."); }
    Ok(())
}

pub fn maybe_offer_env_key_copy() -> Result<()> {
    if !io::stdin().is_terminal() { return Ok(()); }
    let cfg = config::default_config_path();
    let raw = fs::read_to_string(&cfg).unwrap_or_default();
    let snap = config::process_env_snapshot();
    for k in ["OPENAI_API_KEY", "ANTHROPIC_API_KEY", "GEMINI_API_KEY", "GOOGLE_API_KEY"] {
        if let Some(val) = snap.get(k).filter(|s| !s.trim().is_empty()).filter(|_| config::get_key(&raw, k).is_none()) {
            let ask = format!("  {k} is set in your shell but not in config.env (background services don't inherit shell exports).\n  Save {k} into config.env (0600)? [Y/n]: ");
            if confirm(&ask, true)? { config::config_set(&cfg, k, Some(val))?; }
            break;
        }
    }
    Ok(())
}

pub fn run_model_default(name: &str) -> Result<()> {
    let clean = model::validate_profile_name(name)?;
    let prof_path = model::providers_dir().join(format!("{clean}.env"));
    ensure!(prof_path.is_file(), "profile '{clean}' not found in {}", model::providers_dir().display());
    let raw = fs::read_to_string(&prof_path).with_context(|| format!("read {}", prof_path.display()))?;
    let lines: Vec<String> = session::parse_env_file(&raw).map(|(k, v)| format!("{k}={v}")).collect();
    ensure!(!lines.is_empty(), "profile '{clean}' is empty");
    let cfg = save_base_model_lines(&lines)?;
    println!("Set default provider to profile '{clean}' in {}.", cfg.display());
    Ok(())
}

fn append_cooldowns(out: &mut String, state_dir: &Path, heading: &str) {
    let health = crate::control::load_provider_health(state_dir);
    if health.is_empty() { return; }
    let now = session::now_ms();
    let _ = write!(out, "\n{heading}:");
    for (k, c) in health {
        let rem_s = c.until_ms.saturating_sub(now) / 1000;
        let rem = if rem_s >= 60 { format!("{}m", rem_s.div_ceil(60)) } else { format!("{rem_s}s") };
        let fk = crate::control::format_health_key(&k);
        let _ = write!(out, "\n  - {fk}: {} ({rem} left; run `yohaku model health --reset {fk}`)", c.reason);
    }
}

#[cfg(test)]
pub fn format_model_overview(active: Option<&ProviderConfig>, fallback: Option<&str>) -> String { format_model_overview_in(&model::providers_dir(), active, fallback) }
pub fn format_model_overview_with_health(state_dir: &Path, active: Option<&ProviderConfig>, fallback: Option<&str>) -> String {
    let mut out = format_model_overview_in(&model::providers_dir(), active, fallback);
    append_cooldowns(&mut out, state_dir, "Cooldowns (auto-failover)");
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
pub fn run_model_add_in(dir: &Path, name: Option<&str>, protocol: Option<&str>, model_name: Option<&str>, base_url: Option<&str>, effort: Option<&str>, api_key_stdin: bool, agy_skip_permissions: bool) -> Result<String> {
    Ok(run_model_add_impl(dir, name, protocol, model_name, base_url, effort, api_key_stdin, agy_skip_permissions, false)?.0)
}
#[allow(clippy::too_many_arguments)]
fn run_model_add_impl(dir: &Path, name: Option<&str>, protocol: Option<&str>, model_name: Option<&str>, base_url: Option<&str>, effort: Option<&str>, api_key_stdin: bool, agy_skip_permissions: bool, auto_switch: bool) -> Result<(String, bool)> {
    let explicit_name = name.map(|n| model::validate_profile_name(n).map(str::to_owned)).transpose()?;
    let (env_lines, sug, interactive, missing_key) = if let Some(proto) = protocol {
        let key = api_key_stdin.then(|| -> Result<String> { let mut b = String::new(); io::stdin().read_to_string(&mut b)?; let t = b.trim(); ensure!(!t.is_empty(), "--api-key-stdin received empty input"); Ok(t.to_owned()) }).transpose()?;
        let p_low = proto.trim().to_ascii_lowercase();
        ensure!(!agy_skip_permissions || p_low == "agy", "--agy-skip-permissions is only valid with --protocol agy");
        let def = match p_low.as_str() { "openai_responses" => "openai", "anthropic_compat" => "anthropic", "openai_compat" | "compat" => "local", other => other }.to_owned();
        let mut lines = model::build_profile_env_lines(proto, model_name, key.as_deref(), base_url, effort)?;
        if agy_skip_permissions { lines.push("YOHAKU_AGY_PERMISSIONS=skip".into()); }
        (lines, def, false, false)
    } else {
        ensure!(model_name.is_none() && base_url.is_none() && effort.is_none() && !api_key_stdin && !agy_skip_permissions,
            "--model, --url, --effort, --api-key-stdin, and --agy-skip-permissions require --protocol");
        if explicit_name.as_deref().and_then(known_provider_preset).is_none() { println!("  Add provider profile"); }
        let (l, s, mk) = prompt_provider_env_opts(false, true, explicit_name.as_deref())?;
        (l, s.to_owned(), true, mk)
    };
    let chosen = match explicit_name {
        Some(n) => n,
        None if !interactive => sug,
        None => Some(prompt_line(&format!("  Profile name (default {sug}): "))?).filter(|s| !s.is_empty()).unwrap_or(sug),
    };
    let clean = model::validate_profile_name(&chosen)?.to_owned();
    let existed = dir.join(format!("{clean}.env")).is_file();
    let path = model::save_provider_profile(dir, &clean, &env_lines)?;
    let verb = if existed { "Updated" } else { "Saved" };
    if auto_switch && !missing_key { println!("  {verb} profile '{clean}' ({}).", compact_path(&path)); }
    else if auto_switch { println!("  {verb} profile '{clean}' ({}) — staying on current model until an API key is added.", compact_path(&path)); }
    else { println!("  {verb} profile '{clean}' to {}\n  Switch with: /model {clean}  or  yohaku chat --model {clean}", compact_path(&path)); }
    Ok((clean, missing_key))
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
pub fn handle_repl_model_cmd_in(dir: &Path, arg: &str, base: Option<&ProviderConfig>, daemon_model: Option<&str>, active: &mut Option<String>, local: &mut Option<model::ModelClient>) { let mut p = model::active_profile_in(dir, active.as_deref()); handle_repl_model_cmd_tracked(None, dir, arg, base, daemon_model, active, &mut p, local); }

#[allow(clippy::too_many_arguments)]
pub fn handle_repl_model_cmd_tracked(state_dir: Option<&Path>, dir: &Path, arg: &str, base: Option<&ProviderConfig>, daemon_model: Option<&str>, active: &mut Option<String>, active_profile: &mut Option<String>, local: &mut Option<model::ModelClient>) {
    let a = arg.trim();
    let (sub, rest) = a.split_once(char::is_whitespace).map_or((a, ""), |(l, r)| (l, r.trim()));
    match sub.to_ascii_lowercase().as_str() {
        "" | "list" | "ls" => {
            let missing = missing_profile(dir, active_profile.as_deref()).map(|p| format!("profile '{p}' (profile removed — run /model default or /model <profile>)"));
            let resolved = if local.is_some() || missing.is_some() { None } else { active.as_deref().and_then(|s| base.and_then(|b| b.resolve_override_in(s, dir, env_str).ok()).or_else(|| ProviderConfig::from_lookup_with_override(env_str, dir, Some(s)).ok())) };
            let cur = if missing.is_some() { None } else { resolved.as_ref().or_else(|| local.as_ref().map(model::ModelClient::config)).or(base) };
            let mut out = format_model_overview_in(dir, cur, missing.as_deref().or(active.as_deref()).or(daemon_model));
            if let (Some(p), Some(_)) = (active_profile.as_deref(), cur) { out = out.replacen("Active: ", &format!("Active: {p} · "), 1); }
            if let Some(sd) = state_dir { append_cooldowns(&mut out, sd, "Cooldowns"); }
            out.push_str("\nSwitch: /model <profile|model> [effort] · /model @<effort> · /model default\nManage: /model add [name] · /model rm <name>");
            eprintln!("{}", crate::cli::term::indent_block(&out));
        }
        "add" => match run_model_add_impl(dir, (!rest.is_empty()).then_some(rest), None, None, None, None, false, false, state_dir.is_some()) {
            Ok((saved, false)) if state_dir.is_some() => handle_repl_model_cmd_tracked(state_dir, dir, &saved, base, daemon_model, active, active_profile, local),
            Ok(_) => {}
            Err(e) => eprintln!("  Model add error: {e:#}"),
        },
        "rm" | "remove" | "delete" => if rest.is_empty() { eprintln!("  Usage: /model rm <name>"); } else if let Err(e) = run_model_remove_in(dir, rest).map(|()| if active.as_deref().is_some_and(|s| s.split([':', '@']).next() == Some(rest)) {
            *active = None; *active_profile = None;
            match (base, local) {
                (Some(b), Some(lc)) => { if let Ok(c) = model::ModelClient::new(b.clone()) { *lc = c; } eprintln!("  Reset active model to {}.", b.model); }
                (Some(b), None) => eprintln!("  Reset active model to {}.", b.model),
                (None, Some(lc)) => eprintln!("  Active profile removed; staying on {} until you switch with /model <profile>.", lc.model_name()),
                (None, None) => eprintln!("  Reset active model to {}.", daemon_model.unwrap_or("default")),
            }
        }) { eprintln!("  Model remove error: {e:#}"); },
        _ => {
            let res: Result<String> = (|| {
                if a.starts_with('@') { if let Some(p) = missing_profile(dir, active_profile.as_deref()) { bail!("profile '{p}' was removed (run /model default or switch with /model <profile>)"); } }
                if let Some(b) = base {
                    let opt = model::switch_model_override(b, active, a, dir, env_str)?;
                    let (verb, cfg) = opt.as_ref().map_or(("Reset model", b), |c| ("Switched", c));
                    if let Some(lc) = local { *lc = model::ModelClient::new(cfg.clone())?; }
                    *active_profile = model::active_profile_in(dir, active.as_deref());
                    if a.starts_with('@') { return Ok(format!("Reasoning effort set to {}.", cfg.effort.as_deref().unwrap_or("default"))); }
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
                        Ok(c) if a.starts_with('@') => format!("Reasoning effort set to {}.", c.effort.as_deref().unwrap_or("default")),
                        Ok(c) => format!("Switched to {}.", fmt_provider(&c)),
                        Err(_) => match (spec.strip_prefix('@'), daemon_model) { (Some(eff), Some(_)) => format!("Reasoning effort set to {eff}."), _ => format!("Switched model override to '{spec}'.") },
                    }
                };
                *active = Some(spec); *active_profile = model::active_profile_in(dir, active.as_deref());
                Ok(msg)
            })();
            match res { Ok(m) => eprintln!("  {m}"), Err(e) => eprintln!("  Model error: {e:#}") }
        }
    }
}

pub fn run_doctor(state_dir: &Path) -> Result<()> { run_doctor_with_options(state_dir, false) }

pub fn run_doctor_with_options(state_dir: &Path, live: bool) -> Result<()> {
    let color = io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();
    if color { println!("  \x1b[1myohaku doctor\x1b[0m   \x1b[2mv{}\x1b[0m\n", env!("CARGO_PKG_VERSION")); }
    else { println!("  yohaku doctor   v{}\n", env!("CARGO_PKG_VERSION")); }
    let cfg = session::default_config_dir().join("config.env");
    let prov = ProviderConfig::from_env();
    let profiles = model::summarize_provider_profiles(&model::providers_dir());
    let tg_tok = telegram::read_configured_token();

    // Run independent slow probes concurrently (Python import, daemon ping, Chrome CDP, optional --live HTTP).
    let (pw, dm, cdp, live_model, tg_status) = thread::scope(|s| {
        let h_pw = s.spawn(|| {
            let cmds: &[&[&str]] = if cfg!(windows) { &[&["py", "-3", "-c", "import playwright"], &["python", "-c", "import playwright"], &["python3", "-c", "import playwright"]] }
                else { &[&["python3", "-c", "import playwright"], &["python", "-c", "import playwright"]] };
            cmds.iter().any(|c| run_quiet(c[0], &c[1..]))
        });
        let h_dm = s.spawn(|| daemon::ping(state_dir, 500));
        let h_cdp = s.spawn(|| chrome_cdp::discover(Some(state_dir), None, None));
        let h_live = s.spawn(|| {
            if !live { return None; }
            let Ok(p) = &prov else { return None; };
            let proto = classify_provider(p).1;
            if matches!(proto, "codex" | "agy") { return Some((true, format!("skipped ({proto} uses CLI auth)"))); }
            let base = p.url.trim_end_matches("/chat/completions").trim_end_matches("/responses").trim_end_matches("/messages");
            Some(match fetch_live_models(proto, Some(&p.api_key), Some(base)) {
                Ok((verified, ms)) => {
                    let detail = if ms.is_empty() { format!("reachable (auth_verified={verified})") }
                        else if ms.iter().any(|id| id == &p.model) { format!("reachable, '{}' found among {} models", p.model, ms.len()) }
                        else { format!("reachable ({} models listed; '{}' not in list)", ms.len(), p.model) };
                    (true, detail)
                }
                Err(e) => (false, format!("{e:#}")),
            })
        });
        let h_tg = s.spawn(|| {
            let Some(t) = tg_tok.as_deref() else { return (false, "not configured (`yohaku telegram` or `/telegram`)".into()); };
            let (bid, buname) = if live {
                match telegram::verify_telegram_token_at(&telegram::telegram_api_base(), t.trim()) {
                    Ok(id) => (Some(id.id), Some(id.username)),
                    Err(e) => return (false, format!("error ({e})")),
                }
            } else { (telegram::pairing::bot_id_from_token(t), None) };
            match telegram::pairing::load_and_reconcile(state_dir, bid, buname.as_deref(), env_str("TELEGRAM_OWNER_ID").as_deref(), None) {
                Ok((st, _)) => {
                    let name = buname.as_deref().or(st.bot_username.as_deref()).map_or_else(|| "configured".into(), |u| format!("@{u}"));
                    match st.owner {
                        Some(o) if live => (true, format!("{name} (paired, owner {})", o.user_id)),
                        Some(o) => (true, format!("{name} (paired, owner {}; pass --live to verify token)", o.user_id)),
                        None => (false, format!("{name} (unpaired — run `yohaku telegram`)")),
                    }
                }
                Err(e) => (false, format!("state error ({e:#})")),
            }
        });
        (h_pw.join().unwrap_or(false), h_dm.join().unwrap_or(None), h_cdp.join().unwrap_or(None), h_live.join().unwrap_or(None), h_tg.join().unwrap_or((false, "check failed".into())))
    });

    let sl = |ok: bool, label: &str, detail: &str| status_line(color, ok, label, detail);
    sl(cfg.is_file(), "Config file", &compact_path(&cfg));
    match &prov {
        Ok(p) => sl(true, "Model provider", &format!("{} ({})", p.model, friendly_protocol(p))),
        Err(e) => sl(false, "Model provider", &format!("{e:#}")),
    }
    if let Some((ok, detail)) = live_model { sl(ok, "Live check", &detail); }
    let pnames: Vec<String> = profiles.iter().map(|(n, _)| n.clone()).collect();
    let bad: Vec<&str> = profiles.iter().filter(|(_, d)| d.contains("error:")).map(|(n, _)| n.as_str()).collect();
    let fmt_list = |v: &[String]| if v.is_empty() { "none".into() } else { format!("{} ({})", v.len(), v.join(", ")) };
    if bad.is_empty() { sl(true, "Model profiles", &fmt_list(&pnames)); }
    else { sl(false, "Model profiles", &format!("{} ({}; invalid: {})", pnames.len(), pnames.join(", "), bad.join(", "))); }
    match &dm {
        Some(v) => sl(true, "Background daemon", &format!("running ({})", v["model"].as_str().unwrap_or("?"))),
        None => sl(false, "Background daemon", "stopped (`yohaku serve` or `yohaku service install`)"),
    }
    let tg_msg = if tg_tok.is_none() && dm.is_none() { "not configured (start daemon, then run `/telegram`)".into() } else { tg_status.1 };
    sl(tg_status.0, "Telegram bot", &tg_msg);
    match cdp {
        Some(ep) => sl(true, "Chrome CDP", &format!("connected ({})", ep.ws_url.strip_prefix("ws://").or_else(|| ep.ws_url.strip_prefix("wss://")).and_then(|s| s.split('/').next()).unwrap_or(&ep.ws_url))),
        None => sl(false, "Chrome CDP", "not running (`yohaku browser`)"),
    }
    sl(pw, "Python Playwright", if pw { "installed" } else { "not found" });
    if prov.as_ref().is_ok_and(|p| p.protocol == model::Protocol::Agy) || profiles.iter().any(|(_, d)| d.starts_with("agy")) {
        let ok = on_path("agy");
        sl(ok, "Antigravity CLI", if ok { "agy on PATH" } else { "not found on PATH (install `agy` and run `agy login`)" });
    }
    let (ts, cf) = (on_path("tailscale"), on_path("cloudflared"));
    sl(ts || cf, "Remote handoff", match (ts, cf) { (true, true) => "tailscale + cloudflared", (true, false) => "tailscale", (false, true) => "cloudflared", _ => "localhost only" });
    println!("\n  {} skills · {} blind secrets\n  {}", session::list_skills(state_dir).len(), secrets::list_names(state_dir).len(),
        if prov.is_err() { "Action needed: configure a model with `yohaku setup`." } else if dm.is_some() { "Ready (background daemon running)." } else { "Ready for local chat." });
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ServiceState { Running, InstalledStopped, DifferentStateDir, Absent }

fn same_state_dir(a: &Path, b: &Path) -> bool { match (fs::canonicalize(a), fs::canonicalize(b)) { (Ok(ca), Ok(cb)) => ca == cb, _ => a == b } }
#[cfg(any(target_os = "macos", test))]
fn parse_plist_state_dir(raw: &str) -> Option<PathBuf> {
    let s = raw.split_once("<key>YOHAKU_STATE_DIR</key>")?.1.split_once("<string>")?.1.split_once("</string>")?.0.trim();
    (!s.is_empty()).then(|| PathBuf::from(s.replace("&amp;", "&").replace("&lt;", "<").replace("&gt;", ">")))
}
#[cfg(any(all(unix, not(target_os = "macos")), test))]
fn parse_systemd_state_dir(raw: &str) -> Option<PathBuf> {
    raw.lines().find_map(|l| l.trim().strip_prefix("Environment=\"YOHAKU_STATE_DIR=").and_then(|r| r.strip_suffix('"')).filter(|s| !s.is_empty()).map(PathBuf::from))
}
fn tail_log_lines(path: &Path, max_lines: usize, max_bytes: u64) -> Vec<String> {
    use std::io::{Seek, SeekFrom};
    let Ok(mut f) = fs::File::open(path) else { return Vec::new(); };
    let Ok(len) = f.metadata().map(|m| m.len()) else { return Vec::new(); };
    let _ = f.seek(SeekFrom::Start(len.saturating_sub(max_bytes)));
    let mut buf = Vec::with_capacity(len.min(max_bytes) as usize);
    let _ = f.take(max_bytes).read_to_end(&mut buf);
    let text = String::from_utf8_lossy(&buf);
    let mut lines: Vec<String> = text.lines().rev().take(max_lines).map(str::to_owned).collect();
    lines.reverse();
    lines
}
fn last_log_line(path: &Path) -> Option<String> {
    tail_log_lines(path, 20, 8192).into_iter().rev().map(|s| s.trim().to_owned()).find(|l| !l.is_empty()).map(|s| s.chars().take(140).collect())
}

#[cfg(unix)]
fn unix_service_file(home: &str) -> (PathBuf, fn(&str) -> Option<PathBuf>) {
    #[cfg(target_os = "macos")]
    { (PathBuf::from(home).join("Library/LaunchAgents/com.yohaku.agent.plist"), parse_plist_state_dir) }
    #[cfg(not(target_os = "macos"))]
    { (PathBuf::from(home).join(".config/systemd/user/yohaku.service"), parse_systemd_state_dir) }
}

pub fn service_state(state_dir: &Path) -> ServiceState {
    if daemon::ping(state_dir, 400).is_some() { return ServiceState::Running; }
    #[cfg(unix)]
    if let Ok(h) = std::env::var("HOME") {
        let (file, parse) = unix_service_file(&h);
        if file.is_file() {
            return match fs::read_to_string(&file).ok().and_then(|r| parse(&r)) {
                Some(ref target) if same_state_dir(target, state_dir) => ServiceState::InstalledStopped,
                _ => ServiceState::DifferentStateDir,
            };
        }
    }
    #[cfg(target_os = "windows")]
    if state_dir.join("yohaku-service.ps1").is_file() { return ServiceState::InstalledStopped; }
    ServiceState::Absent
}

pub fn wait_for_daemon(state_dir: &Path, timeout: Duration) -> Result<Value> {
    let dl = Instant::now() + timeout;
    while Instant::now() < dl {
        if let Some(v) = daemon::ping(state_dir, 250) { return Ok(v); }
        thread::sleep(Duration::from_millis(25));
    }
    if let Some(line) = last_log_line(&state_dir.join("yohaku.log")) {
        bail!("background service failed to become ready within {}s: {line}", timeout.as_secs());
    }
    bail!("background service did not become ready within {}s (check `yohaku service logs`)", timeout.as_secs())
}

pub fn ensure_service_started(state_dir: &Path) -> Result<Value> {
    if let Some(v) = daemon::ping(state_dir, 400) { return Ok(v); }
    if io::stdout().is_terminal() { println!("  Starting background service…"); }
    start_service_ready(state_dir, Duration::from_secs(15))
}

fn start_service_ready(state_dir: &Path, timeout: Duration) -> Result<Value> {
    #[cfg(target_os = "macos")]
    {
        ensure!(service_state(state_dir) != ServiceState::DifferentStateDir, "installed LaunchAgent uses a different state directory; run `yohaku serve` here or `yohaku service install` to rebind");
        let home = std::env::var("HOME").context("HOME not set")?;
        let ps = unix_service_file(&home).0.to_string_lossy().into_owned();
        let uid = String::from_utf8_lossy(&Command::new("id").arg("-u").output()?.stdout).trim().to_owned();
        let (domain, label) = (format!("gui/{uid}"), format!("gui/{uid}/com.yohaku.agent"));
        if !run_quiet("launchctl", &["kickstart", "-k", &label]) && !Command::new("launchctl").args(["bootstrap", &domain, &ps]).status()?.success() { bail!("run `yohaku service install` first"); }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        ensure!(service_state(state_dir) != ServiceState::DifferentStateDir, "installed systemd service uses a different state directory; run `yohaku serve` here or `yohaku service install` to rebind");
        ensure!(Command::new("systemctl").args(["--user", "restart", "yohaku.service"]).status()?.success(), "systemctl restart failed; run `yohaku service install` first");
    }
    #[cfg(target_os = "windows")]
    {
        let _ = run_quiet("schtasks", &["/End", "/TN", "Yohaku"]);
        ensure!(Command::new("schtasks").args(["/Run", "/TN", "Yohaku"]).status()?.success(), "schtasks /Run failed; run `yohaku service install` first");
    }
    wait_for_daemon(state_dir, timeout)
}

pub fn service_cmd(state_dir: &Path, action: &str) -> Result<()> {
    if action == "ping" {
        if daemon::ping(state_dir, 300).is_some() { return Ok(()); }
        std::process::exit(1);
    }
    ensure!(matches!(action, "install" | "uninstall" | "start" | "stop" | "status" | "logs"), "Unknown action '{action}'. Use: install, uninstall, start, stop, status, logs, ping");
    if action == "start" {
        let _ = start_service_ready(state_dir, Duration::from_secs(15))?;
        println!("  Background service ready.");
        return Ok(());
    }
    let (exe, log_path) = (std::env::current_exe().context("locate yohaku")?, state_dir.join("yohaku.log"));
    if action == "status" && !cfg!(all(unix, not(target_os = "macos"))) {
        println!("{}", daemon::ping(state_dir, 500).map_or_else(|| "Not running".into(), |v| format!("Running (model: {})", v["model"].as_str().unwrap_or("?"))));
        return Ok(());
    }
    if action == "logs" && !cfg!(all(unix, not(target_os = "macos"))) {
        for l in tail_log_lines(&log_path, 50, 64 * 1024) { println!("{l}"); }
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var("HOME").context("HOME not set")?;
        let plist = unix_service_file(&home).0;
        let uid = String::from_utf8_lossy(&Command::new("id").arg("-u").output()?.stdout).trim().to_owned();
        let (domain, ps) = (format!("gui/{uid}"), plist.to_string_lossy().into_owned());
        match action {
            "install" => {
                fs::create_dir_all(plist.parent().unwrap())?;
                fs::create_dir_all(state_dir)?;
                let xml = |s: String| s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
                let path = xml(format!("{home}/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin:{}", std::env::var("PATH").unwrap_or_default()));
                let (exe_x, st_x, cfg_x, log_x) = (xml(exe.display().to_string()), xml(state_dir.display().to_string()), xml(session::default_config_dir().display().to_string()), xml(log_path.display().to_string()));
                fs::write(&plist, format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\"><dict><key>Label</key><string>com.yohaku.agent</string><key>ProgramArguments</key><array><string>{exe_x}</string><string>serve</string></array><key>EnvironmentVariables</key><dict><key>PATH</key><string>{path}</string><key>YOHAKU_STATE_DIR</key><string>{st_x}</string><key>YOHAKU_CONFIG_DIR</key><string>{cfg_x}</string></dict><key>RunAtLoad</key><true/><key>KeepAlive</key><true/><key>ThrottleInterval</key><integer>1</integer><key>StandardOutPath</key><string>{log_x}</string><key>StandardErrorPath</key><string>{log_x}</string></dict></plist>\n"))?;
                let _ = run_quiet("launchctl", &["bootout", &domain, &ps]);
                // Brief retry because launchctl bootout completes asynchronously on macOS.
                let mut ok = false;
                for _ in 0..5 {
                    if Command::new("launchctl").args(["bootstrap", &domain, &ps]).status()?.success() { ok = true; break; }
                    thread::sleep(Duration::from_millis(120));
                }
                ensure!(ok, "launchctl bootstrap failed");
                println!("Installed & started macOS LaunchAgent: {}", plist.display());
            }
            "uninstall" => { let _ = run_quiet("launchctl", &["bootout", &domain, &ps]); let _ = fs::remove_file(&plist); println!("Uninstalled LaunchAgent."); }
            "stop" => { let _ = run_quiet("launchctl", &["bootout", &domain, &ps]); println!("Stopped Yohaku service."); }
            _ => unreachable!(),
        }
        Ok(())
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let home = std::env::var("HOME").context("HOME not set")?;
        let unit = unix_service_file(&home).0;
        match action {
            "install" => {
                fs::create_dir_all(unit.parent().unwrap())?;
                let cfg_dir = session::default_config_dir();
                fs::write(&unit, format!("[Unit]\nDescription=Yohaku Autonomous Agent\nAfter=network-online.target\n\n[Service]\nExecStart=\"{}\" serve\nEnvironment=\"PATH={home}/.local/bin:/usr/local/bin:/usr/bin:/bin\"\nEnvironment=\"YOHAKU_STATE_DIR={}\"\nEnvironment=\"YOHAKU_CONFIG_DIR={}\"\nRestart=always\nRestartSec=3\n\n[Install]\nWantedBy=default.target\n", exe.display(), state_dir.display(), cfg_dir.display()))?;
                let ok = run_quiet("systemctl", &["--user", "daemon-reload"]) && run_quiet("systemctl", &["--user", "enable", "--now", "yohaku.service"]);
                if ok {
                    println!("Installed & started systemd service: {}", unit.display());
                    let user = env_str("USER").unwrap_or_default();
                    if !user.is_empty() && !run_quiet("loginctl", &["enable-linger", &user]) {
                        println!("  Note: run `sudo loginctl enable-linger {user}` so Yohaku stays running after SSH logout.");
                    }
                } else { println!("Wrote {}; run `yohaku serve` directly.", unit.display()); }
            }
            "uninstall" => { let _ = run_quiet("systemctl", &["--user", "disable", "--now", "yohaku.service"]); let _ = fs::remove_file(&unit); let _ = run_quiet("systemctl", &["--user", "daemon-reload"]); println!("Uninstalled systemd service."); }
            "stop" => { ensure!(Command::new("systemctl").args(["--user", "stop", "yohaku.service"]).status()?.success(), "systemctl stop failed"); println!("Stopped Yohaku service."); }
            "status" => { let _ = Command::new("systemctl").args(["--user", "status", "--no-pager", "yohaku.service"]).status()?; }
            "logs" => { ensure!(Command::new("journalctl").args(["--user", "-u", "yohaku.service", "-n", "50", "--no-pager"]).status()?.success(), "journalctl failed"); }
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
            "stop" => { stop_win(); println!("Stopped Yohaku service."); }
            _ => unreachable!(),
        }
        Ok(())
    }
}

#[cfg(unix)]
static mut SAVED_TERMIOS: Option<libc::termios> = None;
#[cfg(unix)]
extern "C" fn restore_echo_on_sigint(sig: libc::c_int) {
    unsafe {
        if let Some(orig) = SAVED_TERMIOS { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &orig); }
        libc::signal(sig, libc::SIG_DFL);
        libc::raise(sig);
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
        struct EchoGuard(Option<(libc::termios, libc::sighandler_t)>);
        impl Drop for EchoGuard {
            fn drop(&mut self) {
                if let Some((orig, prev)) = self.0 {
                    unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &orig); libc::signal(libc::SIGINT, prev); SAVED_TERMIOS = None; }
                }
            }
        }
        let guard = unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(libc::STDIN_FILENO, &mut t) == 0 {
                let orig = t;
                SAVED_TERMIOS = Some(orig);
                let prev = libc::signal(libc::SIGINT, restore_echo_on_sigint as *const () as libc::sighandler_t);
                t.c_lflag &= !(libc::ECHO | libc::ECHONL);
                let _ = libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &t);
                EchoGuard(Some((orig, prev)))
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
    let cfg_dir = session::default_config_dir();
    format!("$ErrorActionPreference = 'Continue'\r\n$env:PATH = '{};' + $env:PATH\r\n$env:YOHAKU_STATE_DIR = '{}'\r\n$env:YOHAKU_CONFIG_DIR = '{}'\r\nwhile ($true) {{\r\n  & '{}' serve *>> '{}'\r\n  Start-Sleep -Seconds 3\r\n}}\r\n", exe.parent().map(esc).unwrap_or_default(), esc(state_dir), esc(&cfg_dir), esc(exe), esc(log_path))
}

fn prompt_raw(label: &str) -> Result<Option<String>> {
    print!("{label}"); io::stdout().flush()?;
    let mut s = String::new();
    Ok((io::stdin().lock().read_line(&mut s)? > 0).then(|| s.trim().to_owned()))
}
fn prompt_line(label: &str) -> Result<String> { prompt_raw(label)?.context("aborted (EOF)") }

pub fn confirm(prompt: &str, default_yes: bool) -> Result<bool> {
    let Some(s) = prompt_raw(prompt)? else { return Ok(false); };
    Ok(match s.to_ascii_lowercase().as_str() { "" => default_yes, "y" | "yes" => true, "n" | "no" | "o" | "other" => false, _ => default_yes })
}

fn status_line(color: bool, ok: bool, label: &str, detail: &str) {
    let mark = match (ok, color) {
        (true, true) => "\x1b[32m✓\x1b[0m",
        (false, true) => "\x1b[2m○\x1b[0m",
        (true, false) => "[OK]",
        (false, false) => "[--]",
    };
    println!("  {mark} {label:<18} {detail}");
}
fn run_quiet(bin: &str, args: &[&str]) -> bool { Command::new(bin).args(args).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success()) }

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::{mock_provider, spawn_mock_http};

    #[test]
    fn codex_toml_parser_and_zero_token_live_probe() {
        assert_eq!(parse_codex_model("# c\nmodel = \"codex-mini\" # inline\n[profiles.x]\nmodel = \"other\"\n").as_deref(), Some("codex-mini"));
        assert_eq!(parse_codex_model("[profiles.x]\nmodel = \"nested\"\n"), None);
        let url = spawn_mock_http(|_, _| (200, serde_json::json!({"data": [{"id": "m-old", "created": 10}, {"id": "m-new", "created": 20}, {"id": "m-new", "created": 20}]})));
        let base = url.trim_end_matches("/chat/completions");
        let (verified, models) = fetch_live_models("openai_compat", Some("sk-k"), Some(base)).unwrap();
        assert!(verified);
        assert_eq!(models, vec!["m-new", "m-old"]);
    }

    #[test]
    fn generates_escaped_windows_service_script() {
        let s = windows_service_script(Path::new(r"C:\Users\O'Brien\AppData\Local\yohaku\bin\yohaku.exe"), Path::new(r"C:\Users\O'Brien\AppData\Local\yohaku"), Path::new(r"C:\Users\O'Brien\AppData\Local\yohaku\yohaku.log"));
        assert!(s.contains("O''Brien") && s.contains("$env:YOHAKU_STATE_DIR") && s.contains("$env:YOHAKU_CONFIG_DIR") && s.contains("serve *>>") && s.contains("while ($true)"));
    }

    #[test]
    fn format_model_overview_renders_active_and_fallback_states() {
        let mut cfg = mock_provider("http://127.0.0.1:1/v1/chat/completions", "test-model");
        let ov_default = format_model_overview(Some(&cfg), None);
        assert!(ov_default.contains("Active: test-model (OpenAI-compatible, effort: default)") && ov_default.contains("Profiles:"));

        cfg.effort = Some("high".into());
        assert!(format_model_overview(Some(&cfg), Some("ignored-fallback")).contains("Active: test-model (OpenAI-compatible, effort: high)"));
        assert!(format_model_overview(None, Some("daemon-m1")).contains("Active: daemon-m1"));
        assert!(format_model_overview(None, None).contains("Active: not configured"));

        // Service plist/systemd state-dir parsing & presets.
        assert_eq!(parse_plist_state_dir("<key>YOHAKU_STATE_DIR</key><string>/tmp/a&amp;b</string>"), Some(PathBuf::from("/tmp/a&b")));
        assert_eq!(parse_systemd_state_dir("Environment=\"YOHAKU_STATE_DIR=/tmp/st\"\n"), Some(PathBuf::from("/tmp/st")));
        assert_eq!(known_provider_preset("groq"), Some(("Groq", "https://api.groq.com/openai/v1")));
        assert!(compact_path(Path::new("/a/b/c/d/e/f/g/h/i/j/k/l/m/n/o/p/q/config.env")).ends_with("q/config.env"));
    }

    #[test]
    fn repl_model_cmd_switches_resets_and_recovers_in_local_and_daemon_modes() {
        let base = mock_provider("http://127.0.0.1:1/v1/chat/completions", "yh-ut-base-m1");

        let mut active: Option<String> = None;
        let mut local = Some(model::ModelClient::new(base.clone()).unwrap());
        handle_repl_model_cmd("yh-ut-fast-m1 low", Some(&base), None, &mut active, &mut local);
        assert_eq!(active.as_deref(), Some("yh-ut-fast-m1@low"));
        assert_eq!((local.as_ref().unwrap().model_name(), local.as_ref().unwrap().config().effort.as_deref()), ("yh-ut-fast-m1", Some("low")));

        handle_repl_model_cmd("@high", Some(&base), None, &mut active, &mut local);
        assert_eq!(active.as_deref(), Some("yh-ut-fast-m1@high"));
        assert_eq!((local.as_ref().unwrap().model_name(), local.as_ref().unwrap().config().effort.as_deref()), ("yh-ut-fast-m1", Some("high")));

        handle_repl_model_cmd("default:", Some(&base), None, &mut active, &mut local);
        handle_repl_model_cmd("rm", Some(&base), None, &mut active, &mut local);
        handle_repl_model_cmd("rm ../escape", Some(&base), None, &mut active, &mut local);
        assert_eq!(active.as_deref(), Some("yh-ut-fast-m1@high"));
        assert_eq!(local.as_ref().unwrap().model_name(), "yh-ut-fast-m1");

        for cmd in ["", "list", "ls"] { handle_repl_model_cmd(cmd, Some(&base), None, &mut active, &mut local); }
        assert_eq!(active.as_deref(), Some("yh-ut-fast-m1@high"));

        handle_repl_model_cmd("DEFAULT", Some(&base), None, &mut active, &mut local);
        assert_eq!(active, None);
        assert_eq!((local.as_ref().unwrap().model_name(), local.as_ref().unwrap().config().effort.as_deref()), ("yh-ut-base-m1", None));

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

        for cmd in ["LIST", "LS", "List", "@", "alt@", "alt @"] {
            handle_repl_model_cmd_in(&pdir, cmd, Some(&base), None, &mut active, &mut local);
            assert_eq!(active.as_deref(), Some("alt:alt-m2@max"), "{cmd}");
            assert_eq!(local.as_ref().unwrap().model_name(), "alt-m2");
        }

        assert!(run_model_remove_in(&pdir, "default").is_err());
        assert!(run_model_remove_in(&pdir, "missing").is_err());
        handle_repl_model_cmd_in(&pdir, "RM default", Some(&base), None, &mut active, &mut local);
        handle_repl_model_cmd_in(&pdir, "RM missing", Some(&base), None, &mut active, &mut local);
        assert_eq!(active.as_deref(), Some("alt:alt-m2@max"));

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

        let init_cfg = ProviderConfig::from_lookup_with_override(|_| None, &pdir, Some("prof-a")).unwrap();
        let mut active = Some("prof-a".to_owned());
        let mut local = Some(model::ModelClient::new(init_cfg).unwrap());

        handle_repl_model_cmd_in(&pdir, "prof-b", None, None, &mut active, &mut local);
        assert_eq!(active.as_deref(), Some("prof-b"));
        assert_eq!((local.as_ref().unwrap().model_name(), &local.as_ref().unwrap().config().protocol), ("cmp-m1", &model::Protocol::OpenAiCompat));

        handle_repl_model_cmd_in(&pdir, "prof-a:ant-m2 high", None, None, &mut active, &mut local);
        assert_eq!(active.as_deref(), Some("prof-a:ant-m2@high"));
        assert_eq!((local.as_ref().unwrap().model_name(), &local.as_ref().unwrap().config().protocol, local.as_ref().unwrap().config().effort.as_deref()), ("ant-m2", &model::Protocol::Anthropic, Some("high")));

        for bad in ["broken", "@", "prof-a@", "prof-a @", "default:", "default"] {
            handle_repl_model_cmd_in(&pdir, bad, None, None, &mut active, &mut local);
            assert_eq!(active.as_deref(), Some("prof-a:ant-m2@high"), "profile-only mutated on {bad:?}");
            assert_eq!((local.as_ref().unwrap().model_name(), &local.as_ref().unwrap().config().protocol), ("ant-m2", &model::Protocol::Anthropic));
        }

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

        let mut active: Option<String> = None;
        let mut active_profile: Option<String> = None;
        let mut local = Some(model::ModelClient::new(base.clone()).unwrap());
        handle_repl_model_cmd_tracked(None, &pdir, "alt", Some(&base), None, &mut active, &mut active_profile, &mut local);
        assert_eq!((active.as_deref(), active_profile.as_deref(), local.as_ref().unwrap().model_name()), (Some("alt"), Some("alt"), "alt-m1"));

        fs::remove_file(pdir.join("alt.env")).unwrap();
        handle_repl_model_cmd_tracked(None, &pdir, "@high", Some(&base), None, &mut active, &mut active_profile, &mut local);
        assert_eq!((active.as_deref(), active_profile.as_deref(), local.as_ref().unwrap().model_name()), (Some("alt"), Some("alt"), "alt-m1"));
        handle_repl_model_cmd_tracked(None, &pdir, "list", Some(&base), None, &mut active, &mut active_profile, &mut local);
        assert_eq!((active.as_deref(), active_profile.as_deref()), (Some("alt"), Some("alt")));

        handle_repl_model_cmd_tracked(None, &pdir, "default", Some(&base), None, &mut active, &mut active_profile, &mut local);
        assert_eq!((active, active_profile, local.as_ref().unwrap().model_name()), (None, None, "yh-ut-base-m1"));

        let mut d_active = Some("alt".to_owned());
        let mut d_prof = Some("alt".to_owned());
        let mut d_local: Option<model::ModelClient> = None;
        handle_repl_model_cmd_tracked(None, &pdir, "@high", None, Some("daemon-base"), &mut d_active, &mut d_prof, &mut d_local);
        assert_eq!((d_active.as_deref(), d_prof.as_deref()), (Some("alt"), Some("alt")));
        handle_repl_model_cmd_tracked(None, &pdir, "default", None, Some("daemon-base"), &mut d_active, &mut d_prof, &mut d_local);
        assert_eq!((d_active, d_prof), (None, None));
    }
}
