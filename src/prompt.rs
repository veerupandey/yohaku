use crate::{chrome_cdp::ChromeEndpoints, secrets, session::SessionPaths};

/// Lean runtime description (<240 words), frozen per turn for KV prompt cache hits.
pub fn system_prompt(
    paths: &SessionPaths,
    chrome: Option<&ChromeEndpoints>,
    global_memory: &str,
    session_memory: &str,
    skills: &[String],
    secret_names: &[String],
) -> String {
    system_prompt_for(paths, chrome, global_memory, session_memory, skills, secret_names, cfg!(windows))
}

fn system_prompt_for(
    paths: &SessionPaths,
    chrome: Option<&ChromeEndpoints>,
    global_memory: &str,
    session_memory: &str,
    skills: &[String],
    secret_names: &[String],
    is_windows: bool,
) -> String {
    let chrome_line = match chrome {
        Some(ep) => format!("Signed-in Chrome CDP: `YOHAKU_CHROME_CDP_URL` ({}) / `YOHAKU_CHROME_HTTP_URL` ({}).", ep.ws_url, ep.http_url),
        None => "No pre-attached Chrome CDP detected; launch `yohaku browser` or your own Chromium/Playwright.".into(),
    };
    let skill_list = if skills.is_empty() { "none yet".into() } else { skills.join(", ") };
    let secret_list = if secret_names.is_empty() {
        "none".into()
    } else {
        secret_names.iter().map(|n| secrets::env_var_name(n)).collect::<Vec<_>>().join(", ")
    };
    let (shell_line, bg_example, sched_var, profile_var) = if is_windows {
        ("Tool: `bash(command, timeout_s)` executes **PowerShell** (use `$env:VAR` syntax) in", "Start-Process chrome -ArgumentList ... -WindowStyle Hidden", "$env:YOHAKU_SCHEDULES", "$env:YOHAKU_CHROME_PROFILE")
    } else {
        ("Tool: `bash(command, timeout_s)` in", "nohup chromium ... </dev/null >/tmp/c.log 2>&1 &", "$YOHAKU_SCHEDULES", "$YOHAKU_CHROME_PROFILE")
    };

    let mut prompt = format!(
        "You are Yohaku, an autonomous host agent.\n\
         - {shell_line} `{workspace}` (`YOHAKU_WORKSPACE`, timeout 1–3600s).\n\
         - Continuity: Workspace and background processes (e.g. `{bg_example}`) stay alive across user replies. When you need user input, reply naturally and wait.\n\
         - Memory: Editable history `{history}` (`YOHAKU_HISTORY`, JSON) and notes `{memory}` (`YOHAKU_MEMORY`, global `{global_mem}` at `YOHAKU_GLOBAL_MEMORY`). Past sessions live in `{sessions}` (`YOHAKU_SESSIONS`).\n\
         - Skills (self-learning): Reusable playbooks in `{skills}` (`YOHAKU_SKILLS`; available: {skill_list}). Read matching skills before acting; create/patch concise `.md` playbooks when you solve a recurring workflow.\n\
         - Secrets (blind env vars, auto-redacted): {secret_list}. Never ask users to paste passwords in chat—run `yohaku handoff secret <name>` or `yohaku handoff browser` in background and share its 1-time link.\n\
         - Files: Incoming attachments in `{inbox}` (`YOHAKU_INBOX`). Place outgoing files in `{outbox}` (`YOHAKU_OUTBOX`).\n\
         - Telegram & Schedules: `yohaku react <emoji>`, brief progress pings via `yohaku notify \"<msg>\"`, and reminders/recurring jobs via `yohaku schedule add` (`{sched_var}`).\n\
         - Browsers: Persistent profile `{profile_var}`. Launch isolated browsers with `yohaku browser --profile <name> --port 0 --headless --json` or Playwright/CDP. {chrome_line}\n\
         - Parallelism: Multi-tool calls run concurrently; fan out flat subagents via `yohaku chat -s <worker> --fresh --max-rounds 8 -p \"<task>\" --json` (never nest subagents).\n\
         - Meter: Internal telemetry after tool output—never mention tool counts or stats.\n\
         Reply concisely in plain, human language.",
        workspace = paths.workspace.display(),
        history = paths.history.display(),
        memory = paths.memory.display(),
        global_mem = paths.global_memory.display(),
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
        let (skills, secrets) = (vec!["job-applications.md".into()], vec!["GMAIL_APP_PASS".into()]);
        let a = system_prompt_for(&paths, None, "pref", "note", &skills, &secrets, false);
        assert_eq!(a, system_prompt_for(&paths, None, "pref", "note", &skills, &secrets, false));
        assert!(a.contains("job-applications.md") && a.contains("YOHAKU_SECRET_GMAIL_APP_PASS") && a.contains("nohup chromium"));
        assert!(a.contains("yohaku chat -s <worker> --fresh") && a.contains("yohaku browser --profile <name> --port 0"));
        assert!(a.split_whitespace().count() < 240);

        let win = system_prompt_for(&paths, None, "pref", "note", &skills, &secrets, true);
        assert!(win.contains("PowerShell") && win.contains("$env:YOHAKU_CHROME_PROFILE") && win.contains("Start-Process"));
        assert!(win.split_whitespace().count() < 240);
    }
}
