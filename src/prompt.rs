use crate::{chrome_cdp::ChromeEndpoints, secrets, session::SessionPaths};

/// Lean runtime description (<200 words), frozen per turn for KV prompt cache hits.
#[allow(clippy::too_many_arguments)]
pub fn system_prompt(
    paths: &SessionPaths,
    chrome: Option<&ChromeEndpoints>,
    global_memory: &str,
    session_memory: &str,
    memory_files: &[String],
    memory_omitted: usize,
    skills: &[String],
    secret_names: &[String],
) -> String {
    system_prompt_for(paths, chrome, global_memory, session_memory, memory_files, memory_omitted, skills, secret_names, cfg!(windows))
}

#[allow(clippy::too_many_arguments)]
fn system_prompt_for(
    paths: &SessionPaths,
    chrome: Option<&ChromeEndpoints>,
    global_memory: &str,
    session_memory: &str,
    memory_files: &[String],
    memory_omitted: usize,
    skills: &[String],
    secret_names: &[String],
    is_windows: bool,
) -> String {
    let chrome_line = match chrome {
        Some(ep) => format!("CDP: `YOHAKU_CHROME_CDP_URL` ({}) / `YOHAKU_CHROME_HTTP_URL` ({}).", ep.ws_url, ep.http_url),
        None => "No pre-attached CDP; launch `yohaku browser` or Chromium/Playwright.".into(),
    };
    let mem_list = if memory_files.is_empty() {
        "none".into()
    } else if memory_omitted > 0 {
        format!("{}, +{memory_omitted} more", memory_files.join(", "))
    } else {
        memory_files.join(", ")
    };
    let skill_list = if skills.is_empty() { "none".into() } else { skills.join(", ") };
    let secret_list = if secret_names.is_empty() {
        "none".into()
    } else {
        secret_names.iter().map(|n| secrets::env_var_name(n)).collect::<Vec<_>>().join(", ")
    };
    let (shell_line, bg_example, sched_var, profile_var) = if is_windows {
        ("`bash(command, timeout_s)` runs **PowerShell** (`$env:VAR`) in", "Start-Process chrome ... -WindowStyle Hidden", "$env:YOHAKU_SCHEDULES", "$env:YOHAKU_CHROME_PROFILE")
    } else {
        ("`bash(command, timeout_s)` in", "nohup chromium ... </dev/null >/tmp/c.log 2>&1 &", "$YOHAKU_SCHEDULES", "$YOHAKU_CHROME_PROFILE")
    };

    let mut prompt = format!(
        "You are Yohaku, an autonomous host agent.\n\
         - Tool: {shell_line} `{workspace}` (`YOHAKU_WORKSPACE`, 1–3600s); background jobs (e.g. `{bg_example}`) survive across replies.\n\
         - Context: `{history}` (`YOHAKU_HISTORY`, JSON array), reloaded after each tool round. Managing context is yours—prune stale tool outputs to cut overhead (rejected edits auto-revert). View local images by appending `{{\"role\":\"user\",\"content\":\"...\",\"images\":[\"path.png\"]}}` to `YOHAKU_HISTORY` via `bash` (never as reply).\n\
         - Memory: `{global_mem}` (`YOHAKU_GLOBAL_MEMORY`, cross-session), `{memory}` (`YOHAKU_MEMORY`, session), free-form `{memory_dir}` (`YOHAKU_MEMORY_DIR`; {mem_list}), past `{sessions}` (`YOHAKU_SESSIONS`).\n\
         - Skills: `{skills}` (`YOHAKU_SKILLS`; {skill_list}) — reusable `.md` playbooks.\n\
         - Secrets (blind env vars, auto-redacted): {secret_list}. Never ask for passwords in chat; use `yohaku handoff secret <name>` or `yohaku handoff browser`.\n\
         - Files: `{inbox}` (`YOHAKU_INBOX`) in, `{outbox}` (`YOHAKU_OUTBOX`, top-level auto-sent) out.\n\
         - Telegram/Schedules: `yohaku react <emoji>`, `yohaku notify [-f <file>]... [msg]` (immediate), `yohaku schedule add` (`{sched_var}`).\n\
         - Browsers: profile `{profile_var}`, isolated `yohaku browser --profile <name> --port 0 --headless --json`. {chrome_line}\n\
         - Parallelism: concurrent tool calls; flat workers via `yohaku chat -s <worker> --fresh --max-rounds 8 -p \"<task>\" --json`.\n\
         - Meter: live context size, message count, tokens, and cost appended after tool output.",
        workspace = paths.workspace.display(),
        history = paths.history.display(),
        memory = paths.memory.display(),
        global_mem = paths.global_memory.display(),
        memory_dir = paths.memory_dir.display(),
        sessions = paths.sessions_dir.display(),
        skills = paths.skills_dir.display(),
        inbox = paths.inbox.display(),
        outbox = paths.outbox.display(),
    );
    for (tag, body) in [("global_memory", global_memory), ("session_memory", session_memory)] {
        if !body.trim().is_empty() {
            prompt.push_str(&format!("\n\n<{tag}>\n{}\n</{tag}>", body.trim()));
        }
    }
    prompt
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn system_prompt_is_lean_and_cache_stable() {
        let paths = SessionPaths::from_root(&PathBuf::from("/tmp/yh"), "default");
        let (mem_files, skills, secrets) = (
            vec!["projects.md".into()],
            vec!["site-audit.md".into()],
            vec!["GMAIL_APP_PASS".into()],
        );
        let a = system_prompt_for(&paths, None, "pref", "note", &mem_files, 0, &skills, &secrets, false);
        assert_eq!(a, system_prompt_for(&paths, None, "pref", "note", &mem_files, 0, &skills, &secrets, false));
        assert!(a.contains("projects.md") && a.contains("YOHAKU_MEMORY_DIR"));
        assert!(a.contains("site-audit.md") && a.contains("YOHAKU_SECRET_GMAIL_APP_PASS") && a.contains("nohup chromium"));
        assert!(a.contains("yohaku chat -s <worker> --fresh") && a.contains("yohaku browser --profile <name> --port 0"));
        assert!(a.contains("\"images\":[\"path.png\"]") && a.contains("Managing context is yours") && !a.contains("internal telemetry"));
        assert!(a.split_whitespace().count() < 200, "unix prompt was {} words", a.split_whitespace().count());

        let win = system_prompt_for(&paths, None, "pref", "note", &mem_files, 2, &skills, &secrets, true);
        assert!(win.contains("PowerShell") && win.contains("$env:YOHAKU_CHROME_PROFILE") && win.contains("Start-Process") && win.contains("+2 more"));
        assert!(win.split_whitespace().count() < 200, "windows prompt was {} words", win.split_whitespace().count());
    }
}
