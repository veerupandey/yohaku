use anyhow::{bail, ensure, Context, Result};
use base64::Engine;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

const KEYCHAIN_SERVICE: &str = "yohaku-secret";

/// Normalize a secret name into an env-safe UPPER_SNAKE_CASE identifier.
/// Example: "gmail-app-pass" -> "GMAIL_APP_PASS".
pub fn normalize_name(raw: &str) -> Result<String> {
    let clean: String = raw
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = clean.trim_matches('_').to_owned();
    ensure!(
        !trimmed.is_empty() && trimmed.len() <= 64,
        "secret name must contain 1–64 letters/digits"
    );
    Ok(trimmed)
}

pub fn env_var_name(name: &str) -> String {
    format!("YOHAKU_SECRET_{name}")
}

fn backend() -> &'static str {
    if let Ok(b) = std::env::var("YOHAKU_SECRET_BACKEND") {
        if b.eq_ignore_ascii_case("file") {
            return "file";
        }
        if b.eq_ignore_ascii_case("keychain") {
            return "keychain";
        }
        if b.eq_ignore_ascii_case("dpapi") {
            return "dpapi";
        }
    }
    if cfg!(target_os = "macos") {
        "keychain"
    } else if cfg!(target_os = "windows") {
        "dpapi"
    } else {
        "file"
    }
}

fn use_keychain() -> bool {
    backend() == "keychain"
}

fn use_dpapi() -> bool {
    backend() == "dpapi"
}

fn dpapi_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("secrets-dpapi")
}

fn index_path(state_dir: &Path) -> PathBuf {
    state_dir.join("secrets-index.json")
}

fn file_vault_path(state_dir: &Path) -> PathBuf {
    state_dir.join("secrets.json")
}

pub fn list_names(state_dir: &Path) -> Vec<String> {
    if use_keychain() || use_dpapi() {
        fs::read_to_string(index_path(state_dir))
            .ok()
            .and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
            .unwrap_or_default()
    } else {
        load_file_vault(state_dir).into_keys().collect()
    }
}

fn add_to_index(state_dir: &Path, name: &str) -> Result<()> {
    let mut names = list_names(state_dir);
    if !names.iter().any(|n| n == name) {
        names.push(name.to_owned());
        names.sort();
        write_private(&index_path(state_dir), &serde_json::to_vec_pretty(&names)?)?;
    }
    Ok(())
}

pub fn set(state_dir: &Path, raw_name: &str, value: &str) -> Result<String> {
    fs::create_dir_all(state_dir)?;
    let name = normalize_name(raw_name)?;
    let value = value.trim_end_matches(&['\r', '\n'][..]);
    ensure!(!value.is_empty(), "secret value cannot be empty");

    if use_keychain() {
        let status = Command::new("security")
            .args([
                "add-generic-password",
                "-U",
                "-s",
                KEYCHAIN_SERVICE,
                "-a",
                &name,
                "-w",
                value,
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .context("run macOS security CLI")?;
        ensure!(status.success(), "failed to save secret in macOS Keychain");
        add_to_index(state_dir, &name)?;
    } else if use_dpapi() {
        fs::create_dir_all(dpapi_dir(state_dir))?;
        let dest = dpapi_dir(state_dir).join(format!("{name}.enc"));
        let status = Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "$s = ConvertTo-SecureString $env:YH_VAL -AsPlainText -Force; ConvertFrom-SecureString $s | Set-Content -LiteralPath $env:YH_OUT -NoNewline",
            ])
            .env("YH_VAL", value)
            .env("YH_OUT", &dest)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .context("encrypt secret with Windows DPAPI")?;
        ensure!(status.success(), "failed to save secret with Windows DPAPI");
        add_to_index(state_dir, &name)?;
    } else {
        let mut map = load_file_vault(state_dir);
        map.insert(name.clone(), value.to_owned());
        write_private(&file_vault_path(state_dir), &serde_json::to_vec_pretty(&map)?)?;
    }
    Ok(name)
}

pub fn delete(state_dir: &Path, raw_name: &str) -> Result<bool> {
    let name = normalize_name(raw_name)?;
    if use_keychain() || use_dpapi() {
        if use_keychain() {
            let _ = Command::new("security")
                .args(["delete-generic-password", "-s", KEYCHAIN_SERVICE, "-a", &name])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        } else {
            let _ = fs::remove_file(dpapi_dir(state_dir).join(format!("{name}.enc")));
        }
        let mut names = list_names(state_dir);
        let before = names.len();
        names.retain(|n| n != &name);
        if names.len() != before {
            write_private(&index_path(state_dir), &serde_json::to_vec_pretty(&names)?)?;
            return Ok(true);
        }
        Ok(false)
    } else {
        let mut map = load_file_vault(state_dir);
        let removed = map.remove(&name).is_some();
        if removed {
            write_private(&file_vault_path(state_dir), &serde_json::to_vec_pretty(&map)?)?;
        }
        Ok(removed)
    }
}

/// Resolve all stored secrets for blind injection into `bash` env vars.
/// Supports `op://...` 1Password references automatically when `op` is installed.
pub fn resolve_all(state_dir: &Path) -> BTreeMap<String, String> {
    let raw: BTreeMap<String, String> = if use_keychain() {
        let mut map = BTreeMap::new();
        for name in list_names(state_dir) {
            if let Ok(val) = read_keychain(&name) {
                map.insert(name, val);
            }
        }
        map
    } else if use_dpapi() {
        let mut map = BTreeMap::new();
        for name in list_names(state_dir) {
            if let Ok(val) = read_dpapi(state_dir, &name) {
                map.insert(name, val);
            }
        }
        map
    } else {
        load_file_vault(state_dir)
    };

    let mut resolved = BTreeMap::new();
    for (name, val) in raw {
        let final_val = if val.starts_with("op://") {
            resolve_onepassword(&val).unwrap_or(val)
        } else {
            val
        };
        if !final_val.is_empty() {
            resolved.insert(name, final_val);
        }
    }
    resolved
}

/// Scrub all secret values (raw, URL-encoded, and base64-encoded) from text so
/// nothing ever leaks to the LLM or `history.json`.
pub fn redact(input: &str, secrets: &BTreeMap<String, String>) -> String {
    if input.is_empty() || secrets.is_empty() {
        return input.to_owned();
    }
    let mut out = input.to_owned();
    let mut needles: Vec<String> = Vec::new();
    for val in secrets.values() {
        if val.len() < 4 {
            continue;
        }
        needles.push(val.clone());
        let encoded = url_encode(val);
        if encoded != *val {
            needles.push(encoded);
        }
        let b64 = base64::engine::general_purpose::STANDARD.encode(val.as_bytes());
        if b64.len() >= 6 {
            needles.push(b64);
        }
    }
    // Longest needles first to avoid partial replacements.
    needles.sort_by(|a, b| b.len().cmp(&a.len()));
    needles.dedup();
    for needle in needles {
        if out.contains(&needle) {
            out = out.replace(&needle, "[REDACTED]");
        }
    }
    out
}

fn read_dpapi(state_dir: &Path, name: &str) -> Result<String> {
    let src = dpapi_dir(state_dir).join(format!("{name}.enc"));
    let out = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "$enc = Get-Content -LiteralPath $env:YH_IN -Raw; $s = ConvertTo-SecureString $enc; [Runtime.InteropServices.Marshal]::PtrToStringAuto([Runtime.InteropServices.Marshal]::SecureStringToBSTR($s))",
        ])
        .env("YH_IN", &src)
        .output()
        .context("decrypt Windows DPAPI secret")?;
    ensure!(out.status.success(), "failed to decrypt Windows DPAPI secret '{name}'");
    Ok(String::from_utf8_lossy(&out.stdout)
        .trim_end_matches(&['\r', '\n'][..])
        .to_owned())
}

fn read_keychain(name: &str) -> Result<String> {
    let out = Command::new("security")
        .args(["find-generic-password", "-s", KEYCHAIN_SERVICE, "-a", name, "-w"])
        .output()
        .context("read macOS Keychain")?;
    if !out.status.success() {
        bail!("secret '{name}' not found in Keychain");
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .trim_end_matches(&['\r', '\n'][..])
        .to_owned())
}

fn resolve_onepassword(reference: &str) -> Option<String> {
    let out = Command::new("op")
        .args(["read", reference])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(
        String::from_utf8_lossy(&out.stdout)
            .trim_end_matches(&['\r', '\n'][..])
            .to_owned(),
    )
}

fn load_file_vault(state_dir: &Path) -> BTreeMap<String, String> {
    fs::read_to_string(file_vault_path(state_dir))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension(format!("tmp.{}", uuid::Uuid::new_v4().simple()));
    fs::write(&tmp, bytes)?;
    #[cfg(unix)]
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
    fs::rename(&tmp, path)?;
    Ok(())
}

fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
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
        let raw = format!("logged in with S3cr3t!Pass#9 and encoded {b64} and S3cr3t%21Pass%239");
        let scrubbed = redact(&raw, &map);
        assert!(!scrubbed.contains("S3cr3t!Pass#9"));
        assert!(!scrubbed.contains(&b64));
        assert!(!scrubbed.contains("S3cr3t%21Pass%239"));
        assert_eq!(scrubbed.matches("[REDACTED]").count(), 3);
    }

    #[test]
    fn file_vault_roundtrip() {
        std::env::set_var("YOHAKU_SECRET_BACKEND", "file");
        let dir = std::env::temp_dir().join(format!("yh-sec-{}", uuid::Uuid::new_v4().simple()));
        let name = set(&dir, "linkedin-pass", "topsecret123").unwrap();
        assert_eq!(name, "LINKEDIN_PASS");
        assert_eq!(list_names(&dir), vec!["LINKEDIN_PASS"]);
        let resolved = resolve_all(&dir);
        assert_eq!(resolved.get("LINKEDIN_PASS").map(String::as_str), Some("topsecret123"));
        assert!(delete(&dir, "linkedin-pass").unwrap());
        assert!(list_names(&dir).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }
}
