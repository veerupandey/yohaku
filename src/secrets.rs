use crate::session::{read_json, write_atomic};
use anyhow::{ensure, Context, Result};
use base64::Engine;
use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap},
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Mutex, OnceLock},
    time::{Duration, Instant, SystemTime},
};

const KEYCHAIN_SERVICE: &str = "yohaku-secret";
const CACHE_TTL: Duration = Duration::from_secs(60);

struct CachedSecrets { backend: &'static str, mtime: Option<SystemTime>, loaded_at: Instant, values: BTreeMap<String, String> }
fn secret_cache() -> &'static Mutex<HashMap<PathBuf, CachedSecrets>> { static C: OnceLock<Mutex<HashMap<PathBuf, CachedSecrets>>> = OnceLock::new(); C.get_or_init(|| Mutex::new(HashMap::new())) }

pub fn normalize_name(raw: &str) -> Result<String> {
    let trimmed = raw.trim().chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_uppercase() } else { '_' }).collect::<String>().trim_matches('_').to_owned();
    ensure!(!trimmed.is_empty() && trimmed.len() <= 64, "secret name must contain 1–64 letters/digits");
    Ok(trimmed)
}

pub fn env_var_name(name: &str) -> String { format!("YOHAKU_SECRET_{name}") }

fn backend() -> &'static str {
    match std::env::var("YOHAKU_SECRET_BACKEND").ok().as_deref().map(str::to_ascii_lowercase).as_deref() {
        Some("file") => "file", Some("keychain") => "keychain", Some("dpapi") => "dpapi",
        _ if cfg!(target_os = "macos") => "keychain", _ if cfg!(target_os = "windows") => "dpapi", _ => "file",
    }
}

pub fn list_names(state_dir: &Path) -> Vec<String> {
    if backend() == "file" { load_file_vault(state_dir).into_keys().collect() }
    else { read_json(&state_dir.join("secrets-index.json")).unwrap_or_default() }
}

pub fn set(state_dir: &Path, raw_name: &str, value: &str) -> Result<String> {
    fs::create_dir_all(state_dir)?;
    let (name, value) = (normalize_name(raw_name)?, value.trim_end_matches(&['\r', '\n'][..]));
    ensure!(!value.is_empty(), "secret value cannot be empty");
    match backend() {
        "keychain" => {
            let hex: String = value.as_bytes().iter().map(|b| format!("{b:02x}")).collect();
            let mut child = Command::new("security")
                .arg("-i")
                .stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped())
                .spawn().context("run macOS security CLI")?;
            if let Some(mut stdin) = child.stdin.take() {
                writeln!(stdin, "add-generic-password -U -s {KEYCHAIN_SERVICE} -a {name} -X {hex}")?;
            }
            let out = child.wait_with_output().context("wait macOS security CLI")?;
            let stderr = String::from_utf8_lossy(&out.stderr);
            ensure!(out.status.success() && !stderr.contains("security:"), "Keychain save failed (unlock Keychain or set YOHAKU_SECRET_BACKEND=file)");
            update_index(state_dir, &name, true)?;
        }
        "dpapi" => {
            let dir = state_dir.join("secrets-dpapi");
            fs::create_dir_all(&dir)?;
            ensure!(Command::new("powershell.exe").args(["-NoProfile", "-NonInteractive", "-Command", "$s = ConvertTo-SecureString $env:YH_VAL -AsPlainText -Force; ConvertFrom-SecureString $s | Set-Content -LiteralPath $env:YH_OUT -NoNewline"]).env("YH_VAL", value).env("YH_OUT", dir.join(format!("{name}.enc"))).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().context("Windows DPAPI")?.success(), "DPAPI save failed");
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
        "keychain" => { let _ = Command::new("security").args(["delete-generic-password", "-s", KEYCHAIN_SERVICE, "-a", &name]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status(); update_index(state_dir, &name, false)? }
        "dpapi" => { let _ = fs::remove_file(state_dir.join("secrets-dpapi").join(format!("{name}.enc"))); update_index(state_dir, &name, false)? }
        _ => { let mut map = load_file_vault(state_dir); let had = map.remove(&name).is_some(); if had { write_atomic(&state_dir.join("secrets.json"), &serde_json::to_vec_pretty(&map)?, true)?; } had }
    };
    if let Ok(mut c) = secret_cache().lock() { c.remove(state_dir); }
    Ok(removed)
}

pub fn resolve_all(state_dir: &Path) -> BTreeMap<String, String> {
    let kind = backend();
    let mtime = fs::metadata(state_dir.join(if kind == "file" { "secrets.json" } else { "secrets-index.json" })).and_then(|m| m.modified()).ok();
    if let Ok(cache) = secret_cache().lock() {
        if let Some(e) = cache.get(state_dir).filter(|e| e.backend == kind && e.mtime == mtime && e.loaded_at.elapsed() < CACHE_TTL) { return e.values.clone(); }
    }
    let raw: BTreeMap<String, String> = match kind {
        "keychain" => list_names(state_dir).into_iter().filter_map(|n| {
            let out = Command::new("security").args(["find-generic-password", "-s", KEYCHAIN_SERVICE, "-a", &n, "-w"]).stdin(Stdio::null()).output().ok()?;
            out.status.success().then(|| (n, String::from_utf8_lossy(&out.stdout).trim_end_matches(&['\r', '\n'][..]).to_owned()))
        }).collect(),
        "dpapi" => { let names = list_names(state_dir); if names.is_empty() { BTreeMap::new() } else { read_all_dpapi(state_dir, &names).unwrap_or_default() } }
        _ => load_file_vault(state_dir),
    };
    let resolved: BTreeMap<String, String> = raw.into_iter().filter_map(|(k, v)| {
        let val = if v.starts_with("op://") {
            match Command::new("op").args(["read", &v]).stdin(Stdio::null()).stderr(Stdio::null()).output() {
                Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim_end_matches(&['\r', '\n'][..]).to_owned(),
                _ => {
                    eprintln!("warning: failed to resolve 1Password secret {}", env_var_name(&k));
                    return None;
                }
            }
        } else { v };
        (!val.is_empty()).then_some((k, val))
    }).collect();
    if let Ok(mut cache) = secret_cache().lock() { cache.insert(state_dir.to_path_buf(), CachedSecrets { backend: kind, mtime, loaded_at: Instant::now(), values: resolved.clone() }); }
    resolved
}

pub fn needles(secrets: &BTreeMap<String, String>) -> Vec<String> {
    let mut list = Vec::new();
    for val in secrets.values().filter(|v| v.len() >= 4) {
        list.push(val.clone());
        let enc: String = url::form_urlencoded::byte_serialize(val.as_bytes()).collect();
        if enc != *val { list.push(enc); }
        let b64 = base64::engine::general_purpose::STANDARD.encode(val.as_bytes());
        if b64.len() >= 6 { list.push(b64); }
        let b64u = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(val.as_bytes());
        if b64u.len() >= 6 { list.push(b64u); }
        if let Ok(js) = serde_json::to_string(val) {
            let inner = js.trim_matches('"');
            if inner != val && inner.len() >= 4 { list.push(inner.to_owned()); }
        }
    }
    list.sort_by_key(|b| std::cmp::Reverse(b.len()));
    list.dedup();
    list
}

pub fn redact_cow<'a>(input: &'a str, needles: &[String]) -> Cow<'a, str> {
    if input.is_empty() || needles.is_empty() || !needles.iter().any(|n| input.contains(n.as_str())) {
        return Cow::Borrowed(input);
    }
    let mut out = input.to_owned();
    for n in needles {
        if out.contains(n.as_str()) { out = out.replace(n.as_str(), "[REDACTED]"); }
    }
    Cow::Owned(out)
}

pub fn redact_with_needles(input: &str, needles: &[String]) -> String {
    redact_cow(input, needles).into_owned()
}

pub fn redact(input: &str, secrets: &BTreeMap<String, String>) -> String {
    if input.is_empty() || secrets.is_empty() { return input.to_owned(); }
    redact_with_needles(input, &needles(secrets))
}

fn update_index(state_dir: &Path, name: &str, insert: bool) -> Result<bool> {
    let mut names = list_names(state_dir);
    let changed = if insert { let add = !names.iter().any(|n| n == name); if add { names.push(name.to_owned()); names.sort(); } add }
    else { let b = names.len(); names.retain(|n| n != name); names.len() != b };
    if changed { write_atomic(&state_dir.join("secrets-index.json"), &serde_json::to_vec_pretty(&names)?, true)?; }
    Ok(changed)
}

fn read_all_dpapi(state_dir: &Path, names: &[String]) -> Result<BTreeMap<String, String>> {
    let out = Command::new("powershell.exe").args(["-NoProfile", "-NonInteractive", "-Command", "$res = @{}; foreach ($n in (ConvertFrom-Json $env:YH_NAMES)) { $f = Join-Path $env:YH_DIR \"$n.enc\"; if (Test-Path -LiteralPath $f) { $enc = Get-Content -LiteralPath $f -Raw; $s = ConvertTo-SecureString $enc; $res[$n] = [Runtime.InteropServices.Marshal]::PtrToStringAuto([Runtime.InteropServices.Marshal]::SecureStringToBSTR($s)) } }; $res | ConvertTo-Json -Compress"]).env("YH_DIR", state_dir.join("secrets-dpapi")).env("YH_NAMES", serde_json::to_string(names)?).output()?;
    ensure!(out.status.success(), "batch DPAPI decrypt failed");
    Ok(serde_json::from_slice(&out.stdout)?)
}

fn load_file_vault(state_dir: &Path) -> BTreeMap<String, String> { read_json(&state_dir.join("secrets.json")).unwrap_or_default() }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_and_redacts_secrets() {
        assert_eq!(normalize_name("gmail-app pass").unwrap(), "GMAIL_APP_PASS");
        let mut map = BTreeMap::new();
        map.insert("STORE_API_KEY".into(), "S3cr3t!Pass#9".into());
        let b64 = base64::engine::general_purpose::STANDARD.encode("S3cr3t!Pass#9");
        let scrubbed = redact(&format!("logged in with S3cr3t!Pass#9 and encoded {b64} and S3cr3t%21Pass%239"), &map);
        assert!(!scrubbed.contains("S3cr3t!Pass#9") && !scrubbed.contains(&b64) && !scrubbed.contains("S3cr3t%21Pass%239"));
        assert_eq!(scrubbed.matches("[REDACTED]").count(), 3);
    }

    #[test]
    fn file_vault_roundtrip() {
        std::env::set_var("YOHAKU_SECRET_BACKEND", "file");
        let dir = crate::test_util::TempDir::new("yh-sec");
        assert_eq!(set(&dir, "store-token", "topsecret123").unwrap(), "STORE_TOKEN");
        assert_eq!(list_names(&dir), vec!["STORE_TOKEN"]);
        assert_eq!(resolve_all(&dir).get("STORE_TOKEN").map(String::as_str), Some("topsecret123"));
        assert!(delete(&dir, "store-token").unwrap() && list_names(&dir).is_empty());
    }
}
