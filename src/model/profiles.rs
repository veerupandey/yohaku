use super::ProviderConfig;
use crate::session::{default_config_dir, env_str};
use anyhow::{ensure, Context, Result};
use serde_json::Value;
use std::{collections::BTreeMap, fs, path::{Path, PathBuf}};

pub(super) const CODEX_URL: &str = "https://chatgpt.com/backend-api/codex/responses";
pub(super) fn is_codex_url(url: &str) -> bool { url.contains("chatgpt.com/backend-api/codex") }

pub(super) fn codex_auth() -> Result<(String, String)> {
    let p = env_str("CODEX_HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(env_str("HOME").or_else(|| env_str("USERPROFILE")).unwrap_or_default()).join(".codex")).join("auth.json");
    let v: Value = serde_json::from_str(&fs::read_to_string(&p).with_context(|| format!("read {} (run `codex login`)", p.display()))?)?;
    Ok((v["tokens"]["access_token"].as_str().filter(|s| !s.is_empty()).context("missing Codex access_token (run `codex login`)")?.into(), v["tokens"]["account_id"].as_str().filter(|s| !s.is_empty()).context("missing Codex account_id (run `codex login`)")?.into()))
}

fn split_spec(spec: &str) -> (&str, Option<&str>) {
    spec.trim().split_once('@').map_or((spec.trim(), None), |(t, e)| (t.trim(), Some(e.trim()).filter(|s| !s.is_empty())))
}

fn apply_effort(cfg: &mut ProviderConfig, effort_ov: Option<&str>) {
    if let Some(e) = effort_ov { cfg.effort = (!e.eq_ignore_ascii_case("default")).then(|| e.to_owned()); }
}

fn load_profile_cfg(
    target: &str,
    dir: &Path,
    fallback: &impl Fn(&str) -> Option<String>,
) -> Option<Result<ProviderConfig>> {
    let (prof, model_ov) = target.split_once(':').map_or((target, None), |(p, m)| (p.trim(), Some(m.trim()).filter(|s| !s.is_empty())));
    let path = dir.join(format!("{prof}.env"));
    if prof.is_empty() || !prof.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')) || !path.is_file() {
        return None;
    }
    Some((|| {
        let map: BTreeMap<String, String> = fs::read_to_string(&path)?.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#'))
            .filter_map(|l| l.split_once('=').map(|(k, v)| (k.trim().into(), v.trim().trim_matches('"').trim_matches('\'').into()))).collect();
        ProviderConfig::from_lookup(|k| {
            if k == "YOHAKU_MODEL_NAME" {
                model_ov.map(str::to_owned).or_else(|| map.get(k).cloned().filter(|v| !v.is_empty()))
            } else {
                map.get(k).cloned().filter(|v| !v.is_empty()).or_else(|| k.ends_with("_API_KEY").then(|| fallback(k)).flatten())
            }
        })
    })())
}

impl ProviderConfig {
    pub fn from_env_with_override(spec: Option<&str>) -> Result<Self> {
        Self::from_lookup_with_override(env_str, &default_config_dir().join("providers"), spec)
    }

    pub fn from_lookup_with_override(env: impl Fn(&str) -> Option<String>, dir: &Path, spec: Option<&str>) -> Result<Self> {
        let Some(raw) = spec.map(str::trim).filter(|s| !s.is_empty()) else { return Self::from_lookup(env); };
        let (target, effort_ov) = split_spec(raw);
        ensure!(!target.is_empty() || effort_ov.is_some(), "model cannot be empty");
        let mut cfg = if target.is_empty() {
            Self::from_lookup(&env)?
        } else if let Some(res) = load_profile_cfg(target, dir, &env) {
            res?
        } else {
            Self::from_lookup(|k| if k == "YOHAKU_MODEL_NAME" { Some(target.to_owned()) } else { env(k) })?
        };
        apply_effort(&mut cfg, effort_ov);
        Ok(cfg)
    }

    pub fn resolve_override(&self, spec: &str) -> Result<Self> { self.resolve_override_in(spec, &default_config_dir().join("providers"), env_str) }

    pub fn resolve_override_in(&self, spec: &str, dir: &Path, fallback: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let (target, effort_ov) = split_spec(spec);
        ensure!(!target.is_empty() || effort_ov.is_some(), "model cannot be empty");
        let mut cfg = if target.is_empty() {
            self.clone()
        } else if let Some(res) = load_profile_cfg(target, dir, &fallback) {
            res?
        } else {
            Self { model: target.into(), ..self.clone() }
        };
        apply_effort(&mut cfg, effort_ov);
        Ok(cfg)
    }
}

pub fn list_provider_profiles() -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(default_config_dir().join("providers")).into_iter().flatten().filter_map(Result::ok)
        .filter(|e| e.path().is_file()).filter_map(|e| e.file_name().to_str()?.strip_suffix(".env").map(str::to_owned)).collect();
    names.sort();
    names
}
