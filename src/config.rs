//! Lossless transactional `.env` lens and atomic D1 process/file provenance overlay.

use crate::{control::acquire_flock, session::{default_config_dir, parse_env_file, write_atomic_durable}};
use anyhow::{bail, ensure, Context, Result};
use std::{collections::{BTreeMap, HashSet}, fs, path::{Path, PathBuf}, sync::{Mutex, OnceLock}};

pub const MODEL_CONFIG_KEYS: &[&str] = &[
    "YOHAKU_MODEL_PROTOCOL", "YOHAKU_MODEL_URL", "YOHAKU_MODEL_NAME", "YOHAKU_MODEL_KEY",
    "YOHAKU_REASONING_EFFORT", "YOHAKU_AGY_PERMISSIONS", "YOHAKU_AGY_BIN",
    "OPENAI_API_KEY", "OPENAI_BASE_URL", "OPENAI_MODEL",
    "ANTHROPIC_API_KEY", "ANTHROPIC_BASE_URL", "ANTHROPIC_MODEL",
    "GEMINI_API_KEY", "GOOGLE_API_KEY", "GEMINI_MODEL",
];
const PROVIDER_SWITCH_KEYS: &[&str] = &["YOHAKU_MODEL_PROTOCOL", "YOHAKU_MODEL_URL", "OPENAI_BASE_URL", "ANTHROPIC_BASE_URL"];
const PER_KEY_OVERRIDES: &[&str] = &["YOHAKU_MODEL_NAME", "OPENAI_MODEL", "ANTHROPIC_MODEL", "GEMINI_MODEL", "YOHAKU_REASONING_EFFORT", "YOHAKU_MODEL_KEY"];
const VENDOR_KEYS: &[&str] = &["OPENAI_API_KEY", "ANTHROPIC_API_KEY", "GEMINI_API_KEY", "GOOGLE_API_KEY"];

static PROCESS_ENV: OnceLock<BTreeMap<String, String>> = OnceLock::new();
static APPLIED_OVERLAY: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

pub fn process_env_snapshot() -> &'static BTreeMap<String, String> {
    PROCESS_ENV.get_or_init(|| std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?))).collect())
}
pub fn default_config_path() -> PathBuf { default_config_dir().join("config.env") }
pub fn get_key<'a>(raw: &'a str, key: &str) -> Option<&'a str> { parse_env_file(raw).find(|&(k, _)| k == key).map(|(_, v)| v) }

fn validate_key(k: &str) -> Result<()> {
    ensure!(!k.is_empty() && !k.starts_with('#') && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'), "invalid config key '{k}'");
    Ok(())
}

fn format_val(v: &str) -> Result<String> {
    ensure!(!v.is_empty() && !v.contains(['\n', '\r', '\0']), "config value cannot be empty or contain newlines/NUL");
    let edge = |c: char| matches!(c, ' ' | '\t' | '"' | '\'');
    if !v.starts_with(edge) && !v.ends_with(edge) { return Ok(v.to_owned()); }
    if !v.contains('"') { return Ok(format!("\"{v}\"")); }
    if !v.contains('\'') { return Ok(format!("'{v}'")); }
    bail!("config value contains both quote types with edge whitespace/quotes")
}

/// True single-pass `.env` lens: byte-level GetPut on unchanged unique keys, PutGet, PutPut,
/// duplicate collapsing, and exact Frame preservation of untouched keys, comments, and CRLF/LF.
pub fn apply_patch(raw: &str, entries: &[(&str, Option<&str>)]) -> Result<String> {
    let mut patch: BTreeMap<&str, Option<(&str, String)>> = BTreeMap::new();
    for &(k, v) in entries {
        validate_key(k)?;
        patch.insert(k, match v { Some(val) => Some((val, format_val(val)?)), None => None });
    }
    let eol = if raw.contains("\r\n") { "\r\n" } else { "\n" };
    let (mut out, mut seen) = (String::with_capacity(raw.len() + patch.len() * 32), HashSet::<&str>::new());
    for line in raw.split_inclusive('\n') {
        let body = line.trim_end_matches(['\r', '\n']);
        let leol = &line[body.len()..];
        let trimmed = body.trim();
        let Some((lhs, rhs)) = (!trimmed.is_empty() && !trimmed.starts_with('#')).then(|| body.split_once('=')).flatten() else {
            out.push_str(line); continue;
        };
        let key = lhs.trim();
        let Some(edit) = patch.get(key) else { out.push_str(line); continue; };
        let Some((new_val, fmt)) = edit else { continue; };
        if !seen.insert(key) { continue; }
        if rhs.trim().trim_matches(['"', '\'']) == *new_val { out.push_str(line); }
        else { out.push_str(key); out.push('='); out.push_str(fmt); out.push_str(leol); }
    }
    for (k, edit) in &patch {
        if let Some((_, fmt)) = edit {
            if !seen.contains(k) {
                if !out.is_empty() && !out.ends_with('\n') { out.push_str(eol); }
                out.push_str(k); out.push('='); out.push_str(fmt); out.push_str(eol);
            }
        }
    }
    Ok(out)
}

/// Atomically updates a `.env` file under `.config.lock` with symlink-safe target resolution,
/// final-edit PutGet round-trip verification, and `0600` durable write.
pub fn config_patch(path: &Path, entries: &[(&str, Option<&str>)]) -> Result<()> {
    let target = fs::symlink_metadata(path).ok().filter(|m| m.file_type().is_symlink()).and_then(|_| fs::canonicalize(path).ok()).unwrap_or_else(|| path.to_path_buf());
    if let Some(dir) = target.parent() {
        fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        #[cfg(unix)] { use std::os::unix::fs::PermissionsExt; let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700)); }
    }
    let _lock = acquire_flock(&target.with_file_name(".config.lock"), 2_000, "config file lock busy")?;
    let raw = match fs::read_to_string(&target) { Ok(s) => s, Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(), Err(e) => return Err(e).with_context(|| format!("read {}", target.display())) };
    let next = apply_patch(&raw, entries)?;
    let mut verified: BTreeMap<&str, &str> = BTreeMap::new();
    for (k, v) in parse_env_file(&next) { verified.entry(k).or_insert(v); }
    let final_patch: BTreeMap<&str, Option<&str>> = entries.iter().copied().collect();
    for (k, v) in final_patch {
        ensure!(verified.get(k).copied() == v, "config lens round-trip check failed for key '{k}'");
    }
    if next != raw || !target.exists() { write_atomic_durable(&target, next.as_bytes(), true)?; }
    Ok(())
}

pub fn config_set(path: &Path, key: &str, value: Option<&str>) -> Result<()> { config_patch(path, &[(key, value)]) }

/// Atomically replaces base model provider keys without touching Telegram, routing, pricing-unrelated keys, or comments (D2).
pub fn replace_model_config(path: &Path, env_lines: &[String]) -> Result<()> {
    let parsed: Vec<(&str, &str)> = env_lines.iter().filter_map(|l| l.split_once('=')).map(|(k, v)| (k.trim(), v.trim())).filter(|(k, v)| !k.is_empty() && !v.is_empty()).collect();
    for &(k, _) in &parsed {
        ensure!(is_model_key(k) || is_pricing_key(k), "disallowed key '{k}' in model config (only provider and pricing keys are allowed)");
    }
    let mut entries: Vec<(&str, Option<&str>)> = MODEL_CONFIG_KEYS.iter().map(|&k| (k, None)).collect();
    for (k, v) in parsed { entries.push((k, Some(v))); }
    config_patch(path, &entries)
}

fn is_pricing_key(k: &str) -> bool { k.starts_with("YOHAKU_PRICE_") || matches!(k, "YOHAKU_LONG_CTX_THRESHOLD" | "YOHAKU_LONG_CTX_MULT") }

fn is_model_key(k: &str) -> bool {
    ["YOHAKU_MODEL_", "OPENAI_", "ANTHROPIC_", "GEMINI_"].iter().any(|p| k.starts_with(p))
        || matches!(k, "GOOGLE_API_KEY" | "YOHAKU_REASONING_EFFORT" | "YOHAKU_AGY_PERMISSIONS" | "YOHAKU_AGY_BIN")
}

fn url_host_is(raw: &str, host: &str) -> bool { url::Url::parse(raw).ok().and_then(|u| u.host_str().map(|h| h.eq_ignore_ascii_case(host))).unwrap_or(false) }

/// Pure D1 atomic source selection: file-configured provider wins over ambient vendor keys, while
/// guarding per-protocol custom endpoints from receiving unrelated ambient vendor keys.
pub fn compute_env_overlay(proc_env: &BTreeMap<String, String>, file_raw: &str) -> BTreeMap<String, String> {
    let mut fmap: BTreeMap<String, String> = BTreeMap::new();
    for (k, v) in parse_env_file(file_raw) { fmap.entry(k.to_owned()).or_insert_with(|| v.to_owned()); }
    let proc_val = |k: &str| proc_env.get(k).map(|v| v.trim()).filter(|v| !v.is_empty());
    let proc_has = |k: &str| proc_val(k).is_some();
    let proc_switches = PROVIDER_SWITCH_KEYS.iter().any(|k| proc_val(k).is_some_and(|pv| fmap.get(*k).map(String::as_str) != Some(pv)));
    let file_has_prov = PROVIDER_SWITCH_KEYS.iter().any(|k| fmap.contains_key(*k));
    let file_wins = file_has_prov && !proc_switches;
    let skip_model = !file_wins && (proc_switches || VENDOR_KEYS.iter().any(|k| proc_has(k)));

    let mut out = BTreeMap::new();
    for (k, v) in &fmap {
        let keep_proc = proc_has(k) && (!file_wins || !is_model_key(k) || PER_KEY_OVERRIDES.contains(&k.as_str()));
        if !keep_proc && (file_wins || !skip_model || !is_model_key(k)) {
            out.insert(k.clone(), v.clone());
        }
    }
    if file_wins {
        // Per-protocol custom endpoint key-leak guard (C3): check ONLY the selected protocol's own URL & key!
        let proto = fmap.get("YOHAKU_MODEL_PROTOCOL").map(|s| s.to_ascii_lowercase()).unwrap_or_default();
        let is_anth = matches!(proto.as_str(), "anthropic" | "anthropic_compat") || (proto.is_empty() && fmap.contains_key("ANTHROPIC_BASE_URL"));
        let is_gem = proto == "gemini";
        let (url, file_key_ok, official, ambient_risk) = if is_anth {
            let u = fmap.get("YOHAKU_MODEL_URL").or_else(|| fmap.get("ANTHROPIC_BASE_URL")).map(String::as_str);
            (u, fmap.contains_key("YOHAKU_MODEL_KEY") || fmap.contains_key("ANTHROPIC_API_KEY"), u.is_some_and(|s| url_host_is(s, "api.anthropic.com")), proc_has("ANTHROPIC_API_KEY"))
        } else if is_gem {
            let u = fmap.get("YOHAKU_MODEL_URL").or_else(|| fmap.get("OPENAI_BASE_URL")).map(String::as_str);
            (u, ["YOHAKU_MODEL_KEY", "GEMINI_API_KEY", "GOOGLE_API_KEY"].iter().any(|k| fmap.contains_key(*k)), u.is_some_and(|s| url_host_is(s, "generativelanguage.googleapis.com")), proc_has("GEMINI_API_KEY") || proc_has("GOOGLE_API_KEY") || proc_has("OPENAI_API_KEY"))
        } else {
            let u = fmap.get("YOHAKU_MODEL_URL").or_else(|| fmap.get("OPENAI_BASE_URL")).map(String::as_str);
            let off = u.is_some_and(|s| url_host_is(s, "api.openai.com") || url_host_is(s, "generativelanguage.googleapis.com"));
            (u, fmap.contains_key("YOHAKU_MODEL_KEY") || fmap.contains_key("OPENAI_API_KEY"), off, proc_has("OPENAI_API_KEY") || proc_has("ANTHROPIC_API_KEY"))
        };
        if url.is_some() && !official && !file_key_ok && !proc_has("YOHAKU_MODEL_KEY") && ambient_risk {
            out.insert("YOHAKU_MODEL_KEY".into(), "local".into());
        }
    }
    out
}

/// Applies `config.env` cleanly over the startup process snapshot and clears stale keys removed from the file.
pub fn reload_config_env() {
    let snap = process_env_snapshot();
    let raw = fs::read_to_string(default_config_path()).unwrap_or_default();
    let next = compute_env_overlay(snap, &raw);
    let mut prev = APPLIED_OVERLAY.get_or_init(|| Mutex::new(HashSet::new())).lock().unwrap();
    for old_k in prev.iter() {
        if !next.contains_key(old_k) {
            match snap.get(old_k) { Some(v) => std::env::set_var(old_k, v), None => std::env::remove_var(old_k) }
        }
    }
    prev.clear();
    for (k, v) in next { std::env::set_var(&k, &v); prev.insert(k); }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{model::ProviderConfig, test_util::TempDir};

    #[test]
    fn lens_laws_dedup_injection_and_concurrent_writers() {
        let samples = [
            "# Yohaku\nOPENAI_MODEL=\"gpt-5\"\n\n# TG\nTELEGRAM_BOT_TOKEN=123:a=b\n",
            "OPENAI_MODEL='sq'\r\n# c\r\nCUSTOM = keep\r\n",
            "NO_NL=val1",
            "DUP=first\nKEEP=yes\nDUP=second\n",
        ];
        for raw in samples {
            assert_eq!(apply_patch(raw, &[]).unwrap(), raw);
            if let Some(v) = get_key(raw, "OPENAI_MODEL") {
                assert_eq!(apply_patch(raw, &[("OPENAI_MODEL", Some(v))]).unwrap(), raw, "GetPut");
            }
            let p1 = apply_patch(raw, &[("OPENAI_MODEL", Some("m1"))]).unwrap();
            assert_eq!(get_key(&p1, "OPENAI_MODEL"), Some("m1"));
            assert_eq!(get_key(&p1, "TELEGRAM_BOT_TOKEN"), get_key(raw, "TELEGRAM_BOT_TOKEN"));
            let p2 = apply_patch(&p1, &[("OPENAI_MODEL", Some("m2"))]).unwrap();
            assert_eq!(get_key(&p2, "OPENAI_MODEL"), Some("m2"));
        }
        assert_eq!(apply_patch("DUP=a\nKEEP=1\nDUP=b\n", &[("DUP", Some("c"))]).unwrap(), "DUP=c\nKEEP=1\n");
        assert!(apply_patch("", &[("K", Some("a\nB=2"))]).is_err());
        assert!(apply_patch("", &[("K", Some("a\0b"))]).is_err());

        let dir = TempDir::new("yh-cfg-tx");
        let cfg = dir.join("config.env");
        fs::create_dir_all(&dir).unwrap();
        fs::write(&cfg, "# Header\nTELEGRAM_BOT_TOKEN=123:tok\nYOHAKU_ROUTE_MODE=auto\n").unwrap();
        replace_model_config(&cfg, &["YOHAKU_MODEL_PROTOCOL=codex".into(), "YOHAKU_MODEL_NAME=gpt-6.3-astra".into()]).unwrap();
        let after = fs::read_to_string(&cfg).unwrap();
        assert_eq!((get_key(&after, "YOHAKU_MODEL_PROTOCOL"), get_key(&after, "YOHAKU_MODEL_NAME"), get_key(&after, "TELEGRAM_BOT_TOKEN")), (Some("codex"), Some("gpt-6.3-astra"), Some("123:tok")));

        let (c1, c2) = (cfg.clone(), cfg.clone());
        let t1 = std::thread::spawn(move || config_set(&c1, "OPENAI_MODEL", Some("m-a")).unwrap());
        let t2 = std::thread::spawn(move || config_set(&c2, "TELEGRAM_OWNER_ID", Some("42")).unwrap());
        t1.join().unwrap(); t2.join().unwrap();
        let fin = fs::read_to_string(&cfg).unwrap();
        assert_eq!((get_key(&fin, "OPENAI_MODEL"), get_key(&fin, "TELEGRAM_OWNER_ID"), get_key(&fin, "TELEGRAM_BOT_TOKEN")), (Some("m-a"), Some("42"), Some("123:tok")));
        assert!(fin.contains("# Header") && fin.contains("YOHAKU_ROUTE_MODE=auto"));
    }

    #[test]
    fn d1_provenance_wins_over_ambient_keys_and_blocks_all_protocol_key_leaks() {
        let mut proc = BTreeMap::new();
        proc.insert("OPENAI_API_KEY".into(), "sk-ambient".into());
        proc.insert("ANTHROPIC_API_KEY".into(), "sk-ant-ambient".into());

        // File configures Ollama/custom OpenAI-compat -> wins AND blocks ambient key leak!
        let ov1 = compute_env_overlay(&proc, "YOHAKU_MODEL_PROTOCOL=openai_compat\nOPENAI_BASE_URL=http://127.0.0.1:11434/v1\nOPENAI_MODEL=llama\n");
        let lookup = |k: &str| ov1.get(k).or_else(|| proc.get(k)).cloned();
        let cfg = ProviderConfig::from_lookup(lookup).unwrap();
        assert_eq!((cfg.model.as_str(), cfg.api_key.as_str()), ("llama", "local"));

        // C3: Custom ANTHROPIC_BASE_URL with UNRELATED OPENAI_API_KEY in file MUST STILL block ambient ANTHROPIC_API_KEY leak!
        let ov2 = compute_env_overlay(&proc, "YOHAKU_MODEL_PROTOCOL=anthropic_compat\nANTHROPIC_BASE_URL=http://127.0.0.1:9000/v1\nANTHROPIC_MODEL=claude-proxy\nOPENAI_API_KEY=sk-unrelated\n");
        assert_eq!(ov2.get("YOHAKU_MODEL_KEY").map(String::as_str), Some("local"));

        // Explicit process OPENAI_BASE_URL overrides file.
        proc.insert("OPENAI_BASE_URL".into(), "http://127.0.0.1:8080/v1".into());
        let ov3 = compute_env_overlay(&proc, "YOHAKU_MODEL_PROTOCOL=codex\nOPENAI_MODEL=file-m\nTELEGRAM_BOT_TOKEN=1:t\n");
        assert!(!ov3.contains_key("YOHAKU_MODEL_PROTOCOL"));
        assert_eq!(ov3.get("TELEGRAM_BOT_TOKEN").map(String::as_str), Some("1:t"));

        // P0-7a: Per-key YOHAKU_MODEL_NAME / YOHAKU_REASONING_EFFORT override keeps file's provider/URL/key.
        let mut p_ov = BTreeMap::new();
        p_ov.insert("YOHAKU_MODEL_NAME".into(), "override-m".into());
        p_ov.insert("YOHAKU_REASONING_EFFORT".into(), "high".into());
        let file_cfg = "YOHAKU_MODEL_PROTOCOL=openai_compat\nOPENAI_BASE_URL=http://127.0.0.1:11434/v1\nOPENAI_MODEL=base-m\nOPENAI_API_KEY=sk-file\nYOHAKU_REASONING_EFFORT=low\n";
        let ov4 = compute_env_overlay(&p_ov, file_cfg);
        let cfg4 = ProviderConfig::from_lookup(|k| ov4.get(k).or_else(|| p_ov.get(k)).cloned()).unwrap();
        assert_eq!((cfg4.model.as_str(), cfg4.api_key.as_str(), cfg4.effort.as_deref()), ("override-m", "sk-file", Some("high")));

        // P0-7b: Nested agent shell inheriting YOHAKU_MODEL_PROTOCOL (after bash.rs strips API key) still loads key from config.env.
        let mut p_nested = BTreeMap::new();
        p_nested.insert("YOHAKU_MODEL_PROTOCOL".into(), "openai".into());
        p_nested.insert("OPENAI_MODEL".into(), "gpt-5".into());
        let ov5 = compute_env_overlay(&p_nested, "YOHAKU_MODEL_PROTOCOL=openai\nOPENAI_API_KEY=sk-from-file\nOPENAI_MODEL=gpt-5\n");
        assert_eq!(ov5.get("OPENAI_API_KEY").map(String::as_str), Some("sk-from-file"));

        // P0-7c: Gemini protocol with custom OPENAI_BASE_URL blocks ambient OPENAI_API_KEY leak.
        let mut p_gem = BTreeMap::new();
        p_gem.insert("OPENAI_API_KEY".into(), "sk-ambient".into());
        let ov6 = compute_env_overlay(&p_gem, "YOHAKU_MODEL_PROTOCOL=gemini\nOPENAI_BASE_URL=http://127.0.0.1:9100/v1\nGEMINI_MODEL=gem-local\n");
        assert_eq!(ov6.get("YOHAKU_MODEL_KEY").map(String::as_str), Some("local"));
        // P0-4.5: replace_model_config rejects unrelated keys like TELEGRAM_BOT_TOKEN / YOHAKU_ROUTE_MODE.
        let dir = TempDir::new("yh-cfg-guard");
        fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("config.env");
        assert!(replace_model_config(&cfg, &["YOHAKU_MODEL_PROTOCOL=openai".into(), "TELEGRAM_BOT_TOKEN=bad".into()]).is_err());
        assert!(replace_model_config(&cfg, &["YOHAKU_MODEL_PROTOCOL=openai".into(), "YOHAKU_PRICE_IN=2.5".into()]).is_ok());
    }
}
