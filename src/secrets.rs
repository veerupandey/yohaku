use crate::session::write_atomic;
use anyhow::{ensure, Context, Result};
use base64::Engine;
use std::{
    collections::{BTreeMap, HashMap},
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Mutex, OnceLock},
    time::{Duration, Instant, SystemTime},
};

const KEYCHAIN_SERVICE: &str = "yohaku-secret";
const CACHE_TTL: Duration = Duration::from_secs(60);

struct CachedSecrets {
    backend: &'static str,
    mtime: Option<SystemTime>,
    loaded_at: Instant,
    values: BTreeMap<String, String>,
}

fn secret_cache() -> &'static Mutex<HashMap<PathBuf, CachedSecrets>> {
    static C: OnceLock<Mutex<HashMap<PathBuf, CachedSecrets>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn normalize_name(raw: &str) -> Result<String> {
    let clean: String = raw.trim().chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_uppercase() } else { '_' }).collect();
    let trimmed = clean.trim_matches('_').to_owned();
    ensure!(!trimmed.is_empty() && trimmed.len() <= 64, "secret name must contain 1–64 letters/digits");
    Ok(trimmed)
}

pub fn env_var_name(name: &str) -> String {
    format!("YOHAKU_SECRET_{name}")
}

fn backend() -> &'static str {
    match std::env::var("YOHAKU_SECRET_BACKEND").ok().as_deref().map(str::to_ascii_lowercase).as_deref() {
        Some("file") => "file",
        Some("keychain") => "keychain",
        Some("dpapi") => "dpapi",
        _ if cfg!(target_os = "macos") => "keychain",
        _ if cfg!(target_os = "windows") => "dpapi",
        _ => "file",
    }
}

pub fn list_names(state_dir: &Path) -> Vec<String> {
    if backend() == "file" {
        load_file_vault(state_dir).into_keys().collect()
    } else {
        fs::read_to_string(state_dir.join("secrets-index.json")).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
    }
}

pub fn set(state_dir: &Path, raw_name: &str, value: &str) -> Result<String> {
    fs::create_dir_all(state_dir)?;
    let (name, value) = (normalize_name(raw_name)?, value.trim_end_matches(&['\r', '\n'][..]));
    ensure!(!value.is_empty(), "secret value cannot be empty");

    match backend() {
        "keychain" => {
            let st = Command::new("security").args(["add-generic-password", "-U", "-s", KEYCHAIN_SERVICE, "-a", &name, "-w", value]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().context("run macOS security CLI")?;
            ensure!(st.success(), "failed to save secret in macOS Keychain (unlock Keychain or set YOHAKU_SECRET_BACKEND=file)");
            update_index(state_dir, &name, true)?;
        }
        "dpapi" => {
            let dir = state_dir.join("secrets-dpapi");
            fs::create_dir_all(&dir)?;
            let st = Command::new("powershell.exe")
                .args(["-NoProfile", "-NonInteractive", "-Command", "$s = ConvertTo-SecureString $env:YH_VAL -AsPlainText -Force; ConvertFrom-SecureString $s | Set-Content -LiteralPath $env:YH_OUT -NoNewline"])
                .env("YH_VAL", value)
                .env("YH_OUT", dir.join(format!("{name}.enc")))
                .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().context("encrypt secret with Windows DPAPI")?;
            ensure!(st.success(), "failed to save secret with Windows DPAPI");
            update_index(state_dir, &name, true)?;
        }
        _ => {
            let mut map = load_file_vault(state_dir);
            map.insert(name.clone(), value.to_owned());
            write_atomic(&state_dir.join("secrets.json"), &serde_json::to_vec_pretty(&map)?, true)?;
        }
    }
    if let Ok(mut c) = secret_cache().lock() { c.remove(state_dir); }
    Ok(name)
}

pub fn delete(state_dir: &Path, raw_name: &str) -> Result<bool> {
    let name = normalize_name(raw_name)?;
    let removed = match backend() {
        "keychain" => {
            let _ = Command::new("security").args(["delete-generic-password", "-s", KEYCHAIN_SERVICE, "-a", &name]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
            update_index(state_dir, &name, false)?
        }
        "dpapi" => {
            let _ = fs::remove_file(state_dir.join("secrets-dpapi").join(format!("{name}.enc")));
            update_index(state_dir, &name, false)?
        }
        _ => {
            let mut map = load_file_vault(state_dir);
            let had = map.remove(&name).is_some();
            if had { write_atomic(&state_dir.join("secrets.json"), &serde_json::to_vec_pretty(&map)?, true)?; }
            had
        }
    };
    if let Ok(mut c) = secret_cache().lock() { c.remove(state_dir); }
    Ok(removed)
}

/// Resolve all stored secrets for blind injection (cached per state_dir with mtime + 60s TTL).
pub fn resolve_all(state_dir: &Path) -> BTreeMap<String, String> {
    let kind = backend();
    let meta_path = state_dir.join(if kind == "file" { "secrets.json" } else { "secrets-index.json" });
    let mtime = fs::metadata(meta_path).and_then(|m| m.modified()).ok();
    if let Ok(cache) = secret_cache().lock() {
        if let Some(e) = cache.get(state_dir).filter(|e| e.backend == kind && e.mtime == mtime && e.loaded_at.elapsed() < CACHE_TTL) {
            return e.values.clone();
        }
    }

    let raw: BTreeMap<String, String> = match kind {
        "keychain" => list_names(state_dir).into_iter().filter_map(|n| {
            let out = Command::new("security").args(["find-generic-password", "-s", KEYCHAIN_SERVICE, "-a", &n, "-w"]).stdin(Stdio::null()).output().ok()?;
            out.status.success().then(|| (n, String::from_utf8_lossy(&out.stdout).trim_end_matches(&['\r', '\n'][..]).to_owned()))
        }).collect(),
        "dpapi" => {
            let names = list_names(state_dir);
            if names.is_empty() { BTreeMap::new() } else { read_all_dpapi(state_dir, &names).unwrap_or_default() }
        }
        _ => load_file_vault(state_dir),
    };

    let resolved: BTreeMap<String, String> = raw.into_iter().filter_map(|(k, v)| {
        let val = if v.starts_with("op://") {
            Command::new("op").args(["read", &v]).stderr(Stdio::null()).output().ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim_end_matches(&['\r', '\n'][..]).to_owned())
                .unwrap_or(v)
        } else {
            v
        };
        (!val.is_empty()).then_some((k, val))
    }).collect();

    if let Ok(mut cache) = secret_cache().lock() {
        cache.insert(state_dir.to_path_buf(), CachedSecrets { backend: kind, mtime, loaded_at: Instant::now(), values: resolved.clone() });
    }
    resolved
}

pub fn redact(input: &str, secrets: &BTreeMap<String, String>) -> String {
    if input.is_empty() || secrets.is_empty() { return input.to_owned(); }
    let mut needles = Vec::new();
    for val in secrets.values().filter(|v| v.len() >= 4) {
        needles.push(val.clone());
        let encoded: String = url::form_urlencoded::byte_serialize(val.as_bytes()).collect();
        if encoded != *val { needles.push(encoded); }
        let b64 = base64::engine::general_purpose::STANDARD.encode(val.as_bytes());
        if b64.len() >= 6 { needles.push(b64); }
    }
    needles.sort_by_key(|b| std::cmp::Reverse(b.len()));
    needles.dedup();
    needles.into_iter().fold(input.to_owned(), |acc, n| if acc.contains(&n) { acc.replace(&n, "[REDACTED]") } else { acc })
}

fn update_index(state_dir: &Path, name: &str, insert: bool) -> Result<bool> {
    let mut names = list_names(state_dir);
    let changed = if insert {
        let add = !names.iter().any(|n| n == name);
        if add { names.push(name.to_owned()); names.sort(); }
        add
    } else {
        let before = names.len();
        names.retain(|n| n != name);
        names.len() != before
    };
    if changed { write_atomic(&state_dir.join("secrets-index.json"), &serde_json::to_vec_pretty(&names)?, true)?; }
    Ok(changed)
}

fn read_all_dpapi(state_dir: &Path, names: &[String]) -> Result<BTreeMap<String, String>> {
    let out = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", "$res = @{}; foreach ($n in (ConvertFrom-Json $env:YH_NAMES)) { $f = Join-Path $env:YH_DIR \"$n.enc\"; if (Test-Path -LiteralPath $f) { $enc = Get-Content -LiteralPath $f -Raw; $s = ConvertTo-SecureString $enc; $res[$n] = [Runtime.InteropServices.Marshal]::PtrToStringAuto([Runtime.InteropServices.Marshal]::SecureStringToBSTR($s)) } }; $res | ConvertTo-Json -Compress"])
        .env("YH_DIR", state_dir.join("secrets-dpapi"))
        .env("YH_NAMES", serde_json::to_string(names)?)
        .output()?;
    ensure!(out.status.success(), "batch DPAPI decrypt failed");
    Ok(serde_json::from_slice(&out.stdout)?)
}

fn load_file_vault(state_dir: &Path) -> BTreeMap<String, String> {
    fs::read_to_string(state_dir.join("secrets.json")).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_and_redacts_secrets() {
        assert_eq!(normalize_name("gmail-app pass").unwrap(), "GMAIL_APP_PASS");
        let mut map = BTreeMap::new();
        map.insert("WORKDAY_PASS".into(), "S3cr3t!Pass#9".into());
        let b64 = base64::engine::general_purpose::STANDARD.encode("S3cr3t!Pass#9");
        let scrubbed = redact(&format!("logged in with S3cr3t!Pass#9 and encoded {b64} and S3cr3t%21Pass%239"), &map);
        assert!(!scrubbed.contains("S3cr3t!Pass#9") && !scrubbed.contains(&b64) && !scrubbed.contains("S3cr3t%21Pass%239"));
        assert_eq!(scrubbed.matches("[REDACTED]").count(), 3);
    }

    #[test]
    fn file_vault_roundtrip() {
        std::env::set_var("YOHAKU_SECRET_BACKEND", "file");
        let dir = std::env::temp_dir().join(format!("yh-sec-{}", uuid::Uuid::new_v4().simple()));
        assert_eq!(set(&dir, "linkedin-pass", "topsecret123").unwrap(), "LINKEDIN_PASS");
        assert_eq!(list_names(&dir), vec!["LINKEDIN_PASS"]);
        assert_eq!(resolve_all(&dir).get("LINKEDIN_PASS").map(String::as_str), Some("topsecret123"));
        assert!(delete(&dir, "linkedin-pass").unwrap() && list_names(&dir).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }
}
