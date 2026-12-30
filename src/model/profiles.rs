use super::ProviderConfig;
use crate::session::{default_config_dir, env_str, parse_env_file, write_atomic};
use anyhow::{bail, ensure, Context, Result};
use serde_json::Value;
use std::{collections::BTreeMap, fs, io, path::{Path, PathBuf}};

pub(super) const CODEX_URL: &str = "https://chatgpt.com/backend-api/codex/responses";
pub const OPENROUTER_URL: &str = "https://openrouter.ai/api/v1";
pub const OLLAMA_URL: &str = "http://localhost:11434/v1";
const RESERVED: &[&str] = &["default", "add", "list", "ls", "rm", "remove", "delete", "help"];
const VALID_EFFORTS: &[&str] = &["none", "minimal", "low", "medium", "high", "xhigh", "max"];

pub(super) fn url_has_host(raw: &str, host: &str) -> bool { url::Url::parse(raw).ok().and_then(|u| u.host_str().map(|h| h.eq_ignore_ascii_case(host))).unwrap_or(false) }
pub(super) fn is_codex_url(raw: &str) -> bool { url::Url::parse(raw).ok().is_some_and(|u| u.host_str().is_some_and(|h| h.eq_ignore_ascii_case("chatgpt.com")) && u.path().starts_with("/backend-api/codex")) }
pub fn providers_dir() -> PathBuf { default_config_dir().join("providers") }
fn is_safe_name(n: &str) -> bool {
    let b = n.as_bytes();
    (1..=64).contains(&b.len()) && b[0].is_ascii_alphanumeric() && b[1..].iter().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}
fn profile_path(dir: &Path, name: &str) -> Option<PathBuf> { is_safe_name(name).then(|| dir.join(format!("{name}.env"))) }
pub fn has_saved_profile(dir: &Path, name: &str) -> bool { profile_path(dir, name).is_some_and(|p| p.is_file()) }
pub fn active_profile_in(dir: &Path, spec: Option<&str>) -> Option<String> { spec?.trim().split([':', '@']).next().map(str::trim).filter(|p| has_saved_profile(dir, p)).map(str::to_owned) }

pub fn codex_auth_path() -> PathBuf {
    env_str("CODEX_HOME")
        .map_or_else(|| PathBuf::from(env_str("HOME").or_else(|| env_str("USERPROFILE")).unwrap_or_default()).join(".codex"), PathBuf::from)
        .join("auth.json")
}

pub(super) fn codex_auth() -> Result<(String, String)> {
    let p = codex_auth_path();
    let v: Value = serde_json::from_str(&fs::read_to_string(&p).with_context(|| format!("read {} (run `codex login`)", p.display()))?)?;
    let tok = |k| v["tokens"][k].as_str().filter(|s| !s.is_empty()).with_context(|| format!("missing Codex {k} (run `codex login`)")).map(str::to_owned);
    Ok((tok("access_token")?, tok("account_id")?))
}

pub(super) fn validate_effort(raw: &str) -> Result<Option<&'static str>> {
    let e = raw.trim();
    if e.is_empty() || e.eq_ignore_ascii_case("default") { return Ok(None); }
    VALID_EFFORTS.iter().copied().find(|v| v.eq_ignore_ascii_case(e)).map(Some)
        .with_context(|| format!("unsupported reasoning effort '{e}' (use: none, minimal, low, medium, high, xhigh, max, or default)"))
}

pub fn validate_base_url(raw: &str) -> Result<()> {
    let url = raw.trim();
    ensure!(!url.contains(['\n', '\r', '\0']), "config value cannot contain newlines or NUL bytes");
    let rest = url.strip_prefix("http://").or_else(|| url.strip_prefix("https://"));
    ensure!(rest.is_some_and(|r| !r.is_empty() && !r.starts_with('/') && !r.chars().any(char::is_whitespace)), "base URL must start with http:// or https:// and include a valid host");
    Ok(())
}

pub fn build_profile_env_lines(protocol: &str, model: Option<&str>, api_key: Option<&str>, base_url: Option<&str>, effort: Option<&str>) -> Result<Vec<String>> {
    fn clean(v: Option<&str>) -> Result<Option<&str>> {
        let Some(s) = v.map(str::trim).filter(|s| !s.is_empty()) else { return Ok(None) };
        ensure!(!s.contains(['\n', '\r', '\0']), "config value cannot contain newlines or NUL bytes");
        Ok(Some(s))
    }
    let (p, m, k, u) = (protocol.trim().to_ascii_lowercase(), clean(model)?, clean(api_key)?, clean(base_url)?);
    if let Some(url) = u { validate_base_url(url)?; }
    let eff = clean(effort)?.map(validate_effort).transpose()?.flatten();
    let (pv, uk, kk, mk, def_u) = match p.as_str() {
        "openai" | "openai_responses" => ("openai_responses", Some("OPENAI_BASE_URL"), Some("OPENAI_API_KEY"), "OPENAI_MODEL", None),
        "anthropic" | "anthropic_compat" => ("anthropic_compat", Some("ANTHROPIC_BASE_URL"), Some("ANTHROPIC_API_KEY"), "ANTHROPIC_MODEL", None),
        "gemini" => ("gemini", None, Some("GEMINI_API_KEY"), "GEMINI_MODEL", None),
        "codex" => ("codex", None, None, "OPENAI_MODEL", None),
        "agy" => ("agy", None, None, "YOHAKU_MODEL_NAME", None),
        "openrouter" => ("openai_compat", Some("OPENAI_BASE_URL"), Some("OPENAI_API_KEY"), "OPENAI_MODEL", Some(OPENROUTER_URL)),
        "openai_compat" | "compat" | "local" | "ollama" => ("openai_compat", Some("OPENAI_BASE_URL"), Some("OPENAI_API_KEY"), "OPENAI_MODEL", (p == "ollama").then_some(OLLAMA_URL)),
        other => bail!("Unsupported protocol '{other}' (use: openai, anthropic, gemini, openrouter, openai_compat, ollama, codex, agy)"),
    };
    let mut out = vec![format!("YOHAKU_MODEL_PROTOCOL={pv}")];
    if let Some(uk) = uk {
        if let Some(u) = u.or(def_u) { out.push(format!("{uk}={u}")); }
        else if pv == "openai_compat" { bail!("base URL is required for {p} profiles"); }
    } else if u.is_some() {
        bail!("--url is not supported for '{p}' (use --protocol openai_compat for custom endpoints)");
    }
    if let (Some(kk), Some(k)) = (kk, k) { out.push(format!("{kk}={k}")); }
    if let Some(m) = m { out.push(format!("{mk}={m}")); }
    if let Some(e) = eff { out.push(format!("YOHAKU_REASONING_EFFORT={e}")); }
    Ok(out)
}

pub fn validate_profile_name(raw: &str) -> Result<&str> {
    let clean = raw.trim();
    ensure!(!clean.is_empty(), "profile name cannot be empty");
    ensure!(is_safe_name(clean), "profile name must be 1-64 chars, start with a letter or digit, and use only letters, digits, '-' or '_'");
    ensure!(!RESERVED.iter().any(|r| clean.eq_ignore_ascii_case(r)), "profile name '{clean}' is reserved");
    Ok(clean)
}

pub fn save_provider_profile(dir: &Path, name: &str, env_lines: &[String]) -> Result<PathBuf> {
    let clean = validate_profile_name(name)?;
    ensure!(!env_lines.is_empty(), "provider profile cannot be empty");
    fs::create_dir_all(dir)?;
    #[cfg(unix)] { use std::os::unix::fs::PermissionsExt; let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700)); }
    let path = dir.join(format!("{clean}.env"));
    write_atomic(&path, format!("{}\n", env_lines.join("\n")).as_bytes(), true)?;
    Ok(path)
}

pub fn remove_provider_profile(dir: &Path, name: &str) -> Result<bool> {
    let clean = name.trim();
    let Some(path) = profile_path(dir, clean) else { bail!("invalid profile name '{clean}'") };
    match fs::remove_file(&path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

pub fn split_model_spec(spec: &str) -> Result<(&str, Option<&str>)> {
    let s = spec.trim();
    let (target, effort) = match s.split_once('@') {
        Some((t, e)) => {
            let e = e.trim();
            ensure!(!e.is_empty(), "reasoning effort after '@' cannot be empty");
            (t.trim(), Some(validate_effort(e)?.unwrap_or("default")))
        }
        None => (s, None),
    };
    ensure!(!target.is_empty() || effort.is_some(), "model cannot be empty");
    Ok((target, effort))
}

fn apply_override(spec: &str, dir: &Path, fallback: &impl Fn(&str) -> Option<String>, make_base: impl FnOnce(Option<&str>) -> Result<ProviderConfig>) -> Result<ProviderConfig> {
    let (target, effort_ov) = split_model_spec(spec)?;
    let mut cfg = if !target.is_empty() {
        match load_profile_cfg(target, dir, fallback) { Some(res) => res?, None => make_base(Some(target))? }
    } else { make_base(None)? };
    if let Some(e) = effort_ov { cfg.effort = (e != "default").then(|| e.to_owned()); }
    Ok(cfg)
}

fn load_profile_cfg(target: &str, dir: &Path, fallback: &impl Fn(&str) -> Option<String>) -> Option<Result<ProviderConfig>> {
    let (prof, model_ov) = target.split_once(':').map_or((target, None), |(p, m)| (p.trim(), Some(m.trim()).filter(|s| !s.is_empty())));
    let path = profile_path(dir, prof)?;
    let raw = match fs::read_to_string(&path) {
        Ok(r) => r,
        Err(e) if e.kind() == io::ErrorKind::NotFound && path.symlink_metadata().is_err() => return None,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Some(Err(e).with_context(|| format!("read profile '{prof}' ({}): broken symlink", path.display()))),
        Err(e) => return Some(Err(e).with_context(|| format!("read profile '{prof}' ({})", path.display()))),
    };
    let map: BTreeMap<&str, &str> = parse_env_file(&raw).collect();
    let custom_url = ["OPENAI_BASE_URL", "ANTHROPIC_BASE_URL", "YOHAKU_MODEL_URL"].iter().find_map(|k| map.get(k).copied()).filter(|s| !s.is_empty());
    let allow_fallback = |k: &str| match custom_url {
        None => k.ends_with("_API_KEY"),
        Some(u) => (k == "OPENAI_API_KEY" && url_has_host(u, "api.openai.com"))
            || (k == "ANTHROPIC_API_KEY" && url_has_host(u, "api.anthropic.com"))
            || (matches!(k, "GEMINI_API_KEY" | "GOOGLE_API_KEY") && url_has_host(u, "generativelanguage.googleapis.com")),
    };
    Some(ProviderConfig::from_lookup(|k| if k == "YOHAKU_MODEL_NAME" {
        model_ov.map(str::to_owned).or_else(|| map.get(k).map(|&v| v.to_owned()))
    } else { map.get(k).map(|&v| v.to_owned()).or_else(|| allow_fallback(k).then(|| fallback(k)).flatten()) }))
}

fn normalize_with(current: Option<&str>, arg: &str, has_profile: impl Fn(&str) -> bool) -> String {
    let a = arg.trim();
    let norm = match a.split_once(char::is_whitespace) { Some((l, r)) if !l.contains('@') => format!("{l}@{}", r.trim().trim_start_matches('@')), _ => a.to_owned() };
    if norm.eq_ignore_ascii_case("default") { return "default".into(); }
    if norm.starts_with('@') { return format!("{}{norm}", current.map_or("", |s| s.split('@').next().unwrap_or(""))); }
    if let Some((p, r)) = norm.split_once(':') { if p.eq_ignore_ascii_case("default") { return r.trim().to_owned(); } }
    if let Some((p, r)) = norm.split_once('@') { if p.eq_ignore_ascii_case("default") { return if r.trim().eq_ignore_ascii_case("default") { "default".into() } else { format!("@{}", r.trim()) }; } }
    let norm_head = norm.split([':', '@']).next().unwrap_or("");
    match current.and_then(|s| s.split([':', '@']).next()).filter(|p| !p.is_empty() && *p != norm_head && has_profile(p) && !has_profile(norm_head)) {
        Some(p) => format!("{p}:{norm}"),
        None => norm,
    }
}

#[cfg(test)]
pub fn normalize_model_switch(current: Option<&str>, arg: &str, profiles: &[String]) -> String { normalize_with(current, arg, |p| profiles.iter().any(|x| x == p)) }
pub fn normalize_model_switch_in(current: Option<&str>, arg: &str, dir: &Path) -> String {
    normalize_with(current, arg, |p| profile_path(dir, p).is_some_and(|f| f.is_file() || (f.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink()) && !f.is_dir())))
}

pub fn switch_model_override(base: &ProviderConfig, current: &mut Option<String>, arg: &str, dir: &Path, fallback: impl Fn(&str) -> Option<String>) -> Result<Option<ProviderConfig>> {
    let raw = normalize_model_switch_in(current.as_deref(), arg, dir);
    if raw.eq_ignore_ascii_case("default") { *current = None; return Ok(None); }
    let spec = match split_model_spec(&raw)? { (t, Some(e)) => format!("{t}@{e}"), (t, None) => t.to_owned() };
    let cfg = base.resolve_override_in(&spec, dir, fallback)?;
    *current = Some(spec);
    Ok(Some(cfg))
}

impl ProviderConfig {
    pub fn from_env_with_override(spec: Option<&str>) -> Result<Self> { Self::from_lookup_with_override(env_str, &providers_dir(), spec) }
    pub fn from_lookup_with_override(env: impl Fn(&str) -> Option<String>, dir: &Path, spec: Option<&str>) -> Result<Self> {
        let Some(raw) = spec.map(str::trim).filter(|s| !s.is_empty()) else { return Self::from_lookup(env); };
        apply_override(raw, dir, &env, |t| Self::from_lookup(|k| if k == "YOHAKU_MODEL_NAME" { t.map(str::to_owned).or_else(|| env(k)) } else { env(k) }))
    }
    pub fn resolve_override(&self, spec: &str) -> Result<Self> { self.resolve_override_in(spec, &providers_dir(), env_str) }
    pub fn resolve_override_in(&self, spec: &str, dir: &Path, fallback: impl Fn(&str) -> Option<String>) -> Result<Self> {
        apply_override(spec, dir, &fallback, |t| Ok(match t { Some(m) => Self { model: m.into(), ..self.clone() }, None => self.clone() }))
    }
    /// Strict saved-profile resolver for automatic routing: NEVER falls back to treating a missing profile name
    /// as a model override on the incumbent provider endpoint.
    pub fn resolve_saved_profile_strict(spec: &str, dir: &Path, fallback: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let (target, effort_ov) = split_model_spec(spec)?;
        ensure!(!target.is_empty(), "routing profile name cannot be empty");
        let mut cfg = load_profile_cfg(target, dir, &fallback)
            .with_context(|| format!("saved routing profile '{target}' not found in {}", dir.display()))??;
        if cfg.protocol != super::Protocol::Agy {
            let parsed_url = url::Url::parse(&cfg.url).with_context(|| format!("invalid endpoint URL in routing profile '{target}'"))?;
            ensure!(matches!(parsed_url.scheme(), "http" | "https") && parsed_url.host_str().is_some_and(|h| !h.is_empty()), "invalid endpoint URL host in routing profile '{target}'");
        }
        if let Some(e) = effort_ov { cfg.effort = (e != "default").then(|| e.to_owned()); }
        Ok(cfg)
    }
}

pub fn list_provider_profiles_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir).into_iter().flatten().filter_map(Result::ok)
        .filter_map(|e| {
            let fname = e.file_name();
            let stem = fname.to_str()?.strip_suffix(".env")?;
            e.file_type().is_ok_and(|t| t.is_file() || (t.is_symlink() && !e.path().is_dir())).then(|| stem.to_owned())
        }).collect();
    names.sort();
    names
}

pub fn summarize_provider_profiles(dir: &Path) -> Vec<(String, String)> {
    list_provider_profiles_in(dir).into_iter().map(|name| {
        let path = dir.join(format!("{name}.env"));
        let Ok(raw) = fs::read_to_string(&path) else {
            let msg = if fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink()) { "error: broken symlink / unreadable" } else { "error: unreadable/invalid UTF-8" };
            return (name, msg.into());
        };
        let map: BTreeMap<&str, &str> = parse_env_file(&raw).collect();
        if map.is_empty() { return (name, "error: empty profile".into()); }
        let first = |ks: &[&str]| ks.iter().find_map(|k| map.get(k).copied()).filter(|s| !s.is_empty());
        let raw_proto = first(&["YOHAKU_MODEL_PROTOCOL"]).unwrap_or_else(|| if map.contains_key("OPENAI_BASE_URL") || map.contains_key("YOHAKU_MODEL_URL") { "openai_compat" } else if map.contains_key("ANTHROPIC_API_KEY") { "anthropic" } else if map.contains_key("GEMINI_API_KEY") || map.contains_key("GOOGLE_API_KEY") { "gemini" } else { "openai_responses" });
        let proto = if raw_proto == "anthropic_compat" { "anthropic" } else { raw_proto };
        if !matches!(proto, "openai_responses" | "openai_compat" | "anthropic" | "gemini" | "codex" | "agy") { return (name, format!("error: unsupported protocol '{proto}'")); }
        if proto == "openai_compat" && first(&["OPENAI_BASE_URL", "YOHAKU_MODEL_URL"]).is_none() && first(&["OPENAI_API_KEY", "YOHAKU_MODEL_KEY"]).is_none() { return (name, "error: missing OPENAI_BASE_URL".into()); }
        let mut desc = String::from(proto);
        if let Some(m) = first(&["YOHAKU_MODEL_NAME", "AGY_MODEL", "OPENAI_MODEL", "ANTHROPIC_MODEL", "GEMINI_MODEL"]) { desc.push_str(", "); desc.push_str(m); }
        if let Some(e) = first(&["YOHAKU_REASONING_EFFORT"]) {
            match validate_effort(e) {
                Ok(Some(v)) => { desc.push_str(", effort: "); desc.push_str(v); }
                Ok(None) => {}
                Err(_) => desc.push_str(", error: invalid effort"),
            }
        }
        if proto == "agy" && first(&["YOHAKU_AGY_PERMISSIONS"]).is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "skip" | "dangerously-skip-permissions" | "1" | "true")) { desc.push_str(", skip-perms"); }
        if let Some(u) = first(&["OPENAI_BASE_URL", "ANTHROPIC_BASE_URL", "YOHAKU_MODEL_URL"]) { desc.push_str(", "); desc.push_str(u); }
        (name, desc)
    }).collect()
}
