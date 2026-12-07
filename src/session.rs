use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Debug, Clone)]
pub struct SessionPaths {
    pub root: PathBuf,
    pub session_id: String,
    pub session_dir: PathBuf,
    pub sessions_dir: PathBuf,
    pub skills_dir: PathBuf,
    pub workspace: PathBuf,
    pub history: PathBuf,
    pub memory: PathBuf,
    pub global_memory: PathBuf,
    pub inbox: PathBuf,
    pub outbox: PathBuf,
    pub sent: PathBuf,
    pub meter: PathBuf,
}

impl SessionPaths {
    pub fn from_root(state_dir: &Path, session_id: &str) -> Self {
        let safe_id = sanitize_session_id(session_id);
        let sessions_dir = state_dir.join("sessions");
        let session_dir = sessions_dir.join(&safe_id);
        Self {
            root: state_dir.to_path_buf(),
            session_id: safe_id,
            sessions_dir,
            skills_dir: state_dir.join("skills"),
            workspace: session_dir.join("workspace"),
            history: session_dir.join("history.json"),
            memory: session_dir.join("memory.md"),
            global_memory: state_dir.join("memory.md"),
            inbox: session_dir.join("inbox"),
            outbox: session_dir.join("outbox"),
            sent: session_dir.join("sent"),
            meter: session_dir.join("meter.json"),
            session_dir,
        }
    }

    pub fn ensure_dirs(&self) -> Result<()> {
        for dir in [
            &self.root,
            &self.sessions_dir,
            &self.skills_dir,
            &self.session_dir,
            &self.workspace,
            &self.inbox,
            &self.outbox,
            &self.sent,
        ] {
            fs::create_dir_all(dir)
                .with_context(|| format!("create directory {}", dir.display()))?;
        }
        if !self.history.exists() {
            atomic_write(&self.history, b"[]\n")?;
        }
        if !self.memory.exists() {
            atomic_write(&self.memory, b"")?;
        }
        if !self.global_memory.exists() {
            atomic_write(&self.global_memory, b"")?;
        }
        Ok(())
    }

    pub fn load_history(&self) -> Result<Vec<Value>> {
        if !self.history.exists() {
            return Ok(Vec::new());
        }
        let raw = fs::read_to_string(&self.history)
            .with_context(|| format!("read {}", self.history.display()))?;
        if raw.trim().is_empty() {
            return Ok(Vec::new());
        }
        let parsed: Vec<Value> = serde_json::from_str(&raw)
            .with_context(|| format!("parse {} as JSON array", self.history.display()))?;
        Ok(parsed)
    }

    pub fn save_history(&self, messages: &[Value]) -> Result<()> {
        let data = serde_json::to_vec_pretty(messages)?;
        atomic_write(&self.history, &data)
    }

    pub fn read_global_memory(&self) -> String {
        fs::read_to_string(&self.global_memory).unwrap_or_default()
    }

    pub fn read_session_memory(&self) -> String {
        fs::read_to_string(&self.memory).unwrap_or_default()
    }

    pub fn list_skill_names(&self) -> Vec<String> {
        list_skills(&self.root)
    }

    pub fn load_meter(&self) -> Meter {
        fs::read_to_string(&self.meter)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save_meter(&self, meter: &Meter) -> Result<()> {
        let data = serde_json::to_vec_pretty(meter)?;
        atomic_write(&self.meter, &data)
    }

    /// Collect all files placed in outbox/, move them to sent/, and return their new paths.
    pub fn drain_outbox(&self) -> Result<Vec<PathBuf>> {
        let mut delivered = Vec::new();
        if !self.outbox.is_dir() {
            return Ok(delivered);
        }
        let mut entries: Vec<_> = fs::read_dir(&self.outbox)?
            .filter_map(|e| e.ok())
            .filter(|e| e.path().is_file())
            .collect();
        entries.sort_by_key(|e| e.file_name());
        let stamp = now_ms();
        for entry in entries {
            let src = entry.path();
            let name = entry.file_name();
            let dest_name = format!("{stamp}-{}", name.to_string_lossy());
            let dest = self.sent.join(dest_name);
            fs::rename(&src, &dest)
                .with_context(|| format!("move {} to {}", src.display(), dest.display()))?;
            delivered.push(dest);
        }
        Ok(delivered)
    }

    pub fn reset(&self) -> Result<()> {
        atomic_write(&self.history, b"[]\n")?;
        atomic_write(&self.memory, b"")?;
        let meter = Meter::default();
        self.save_meter(&meter)?;
        Ok(())
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Meter {
    pub turns: u64,
    pub model_calls: u64,
    pub tool_calls: u64,
    pub input_tokens: u64,
    pub cached_tokens: u64,
    pub output_tokens: u64,
    pub last_context_tokens: u64,
    pub elapsed_ms: u64,
    pub estimated_cost_usd: f64,
}

impl Meter {
    pub fn record_model_call(
        &mut self,
        input_tokens: u64,
        cached_tokens: u64,
        output_tokens: u64,
        duration_ms: u64,
    ) {
        self.model_calls += 1;
        self.input_tokens += input_tokens;
        self.cached_tokens += cached_tokens;
        self.output_tokens += output_tokens;
        self.last_context_tokens = input_tokens;
        self.elapsed_ms += duration_ms;
        // Rough frontier-tier estimate ($2.50/M uncached input, $0.25/M cached, $10/M output)
        let uncached = input_tokens.saturating_sub(cached_tokens) as f64;
        let cached = cached_tokens as f64;
        let output = output_tokens as f64;
        self.estimated_cost_usd +=
            (uncached * 2.50 + cached * 0.25 + output * 10.0) / 1_000_000.0;
    }

    pub fn summary_line(&self) -> String {
        format!(
            "turns={} calls={} tools={} ctx_tok={} total_in={} cached={} out={} wall={:.1}s est_cost=${:.4}",
            self.turns,
            self.model_calls,
            self.tool_calls,
            self.last_context_tokens,
            self.input_tokens,
            self.cached_tokens,
            self.output_tokens,
            self.elapsed_ms as f64 / 1000.0,
            self.estimated_cost_usd,
        )
    }
}

pub fn list_skills(state_dir: &Path) -> Vec<String> {
    let dir = state_dir.join("skills");
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(|e| e.ok())
        .filter(|e| e.path().is_file())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| !n.starts_with('.'))
        .collect();
    names.sort();
    names
}

pub fn list_sessions(state_dir: &Path) -> Result<Vec<String>> {
    let dir = state_dir.join("sessions");
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut items: Vec<(SystemTime, String)> = Vec::new();
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        if !entry.path().is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        let modified = entry
            .path()
            .join("history.json")
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(UNIX_EPOCH);
        items.push((modified, name));
    }
    items.sort_by(|a, b| b.0.cmp(&a.0));
    Ok(items.into_iter().map(|(_, name)| name).collect())
}

pub fn sanitize_session_id(raw: &str) -> String {
    let clean: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    if clean.is_empty() {
        "default".into()
    } else {
        clean
    }
}

pub fn default_state_dir() -> PathBuf {
    if let Ok(val) = std::env::var("YOHAKU_STATE_DIR") {
        if !val.trim().is_empty() {
            return PathBuf::from(val);
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            if !local.trim().is_empty() {
                return PathBuf::from(local).join("yohaku");
            }
        }
    }
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
        if !xdg.trim().is_empty() {
            return PathBuf::from(xdg).join("yohaku");
        }
    }
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| "/tmp".into());
    PathBuf::from(home).join(".local/share/yohaku")
}

pub fn default_config_dir() -> PathBuf {
    if let Ok(val) = std::env::var("YOHAKU_CONFIG_DIR") {
        if !val.trim().is_empty() {
            return PathBuf::from(val);
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Ok(appdata) = std::env::var("APPDATA") {
            if !appdata.trim().is_empty() {
                return PathBuf::from(appdata).join("yohaku");
            }
        }
    }
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.trim().is_empty() {
            return PathBuf::from(xdg).join("yohaku");
        }
    }
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| "/tmp".into());
    PathBuf::from(home).join(".config/yohaku")
}

/// Auto-load key=value pairs from `<config_dir>/config.env`
/// without overriding environment variables already set by the caller.
pub fn load_config_env() {
    let explicit_model = [
        "YOHAKU_MODEL_PROTOCOL",
        "YOHAKU_MODEL_URL",
        "OPENAI_API_KEY",
        "OPENAI_BASE_URL",
        "ANTHROPIC_API_KEY",
    ]
    .iter()
    .any(|k| std::env::var(k).is_ok_and(|v| !v.trim().is_empty()));

    let path = default_config_dir().join("config.env");
    let Ok(raw) = fs::read_to_string(&path) else {
        return;
    };
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((k, v)) = trimmed.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim().trim_matches('"').trim_matches('\'');
        let is_model_var = key.starts_with("YOHAKU_MODEL_")
            || key.starts_with("OPENAI_")
            || key.starts_with("ANTHROPIC_");
        if explicit_model && is_model_var {
            continue;
        }
        if !key.is_empty() && !val.is_empty() && std::env::var_os(key).is_none() {
            std::env::set_var(key, val);
        }
    }
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension(format!("tmp.{}", uuid::Uuid::new_v4().simple()));
    fs::write(&tmp, bytes).with_context(|| format!("write temp {}", tmp.display()))?;
    fs::rename(&tmp, path).with_context(|| format!("rename to {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_roundtrip_and_outbox_drain() {
        let dir = std::env::temp_dir().join(format!("yh-test-{}", uuid::Uuid::new_v4().simple()));
        let paths = SessionPaths::from_root(&dir, "my chat/1");
        assert_eq!(paths.session_id, "my_chat_1");
        paths.ensure_dirs().unwrap();
        paths
            .save_history(&[serde_json::json!({"role": "user", "content": "hi"})])
            .unwrap();
        let loaded = paths.load_history().unwrap();
        assert_eq!(loaded.len(), 1);

        fs::write(paths.outbox.join("slide.png"), b"png").unwrap();
        let delivered = paths.drain_outbox().unwrap();
        assert_eq!(delivered.len(), 1);
        assert!(delivered[0].exists());
        assert!(paths.drain_outbox().unwrap().is_empty());

        let _ = fs::remove_dir_all(&dir);
    }
}
