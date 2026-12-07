use crate::chrome_cdp::ChromeEndpoints;
use crate::secrets;
use crate::session::SessionPaths;

/// Lean Freehand runtime description (~195 words).
/// Frozen per turn so model KV prompt caches stay intact across all tool rounds;
/// the live meter is appended at the tail of each tool output.
pub fn system_prompt(
    paths: &SessionPaths,
    chrome: Option<&ChromeEndpoints>,
    global_memory: &str,
    session_memory: &str,
    skills: &[String],
    secret_names: &[String],
) -> String {
    let chrome_line = match chrome {
        Some(ep) => format!(
            "Signed-in Chrome CDP: `YOHAKU_CHROME_CDP_URL` ({}) / `YOHAKU_CHROME_HTTP_URL` ({}).",
            ep.ws_url, ep.http_url
        ),
        None => "No pre-attached Chrome CDP detected; launch `yohaku browser` or your own Chromium/Playwright.".into(),
    };
    let skill_list = if skills.is_empty() {
        "none yet".to_owned()
    } else {
        skills.join(", ")
    };
    let secret_list = if secret_names.is_empty() {
        "none".to_owned()
    } else {
        secret_names
            .iter()
            .map(|n| secrets::env_var_name(n))
            .collect::<Vec<_>>()
            .join(", ")
    };

    let mut prompt = format!(
        "You are Yohaku, an autonomous host agent.\n\
         - Tool: `bash(command, timeout_s)` in `{workspace}` (`YOHAKU_WORKSPACE`, timeout 1–3600s).\n\
         - Continuity: Workspace and background processes (e.g. `nohup chromium ... </dev/null >/tmp/c.log 2>&1 &`) stay alive across user replies. When you need user input, reply naturally and wait.\n\
         - Memory: Editable history `{history}` (`YOHAKU_HISTORY`, JSON) and notes `{memory}` (`YOHAKU_MEMORY`, global `{global_mem}` at `YOHAKU_GLOBAL_MEMORY`). Past sessions live in `{sessions}` (`YOHAKU_SESSIONS`).\n\
         - Skills (self-learning): Reusable playbooks in `{skills}` (`YOHAKU_SKILLS`; available: {skill_list}). Read matching skills before acting; create/patch concise `.md` playbooks when you solve a recurring workflow.\n\
         - Secrets (blind env vars, auto-redacted): {secret_list}. Never ask users to paste passwords in chat—run `yohaku handoff secret <name>` or `yohaku handoff browser` in background and share its 1-time link.\n\
         - Files: Incoming attachments in `{inbox}` (`YOHAKU_INBOX`). Place outgoing files in `{outbox}` (`YOHAKU_OUTBOX`).\n\
         - Telegram & Schedules: React with `yohaku react <emoji>`, send brief progress pings on long tasks with `yohaku notify \"<msg>\"`, and schedule reminders/recurring jobs with `yohaku schedule add` (`$YOHAKU_SCHEDULES`).\n\
         - Browsers: Persistent profile `$YOHAKU_CHROME_PROFILE`. Write your own Playwright/CDP scripts for signed-in, headless, or private browsers. {chrome_line}\n\
         - Meter: Appended after each tool output.\n\
         Reply concisely in plain language.",
        workspace = paths.workspace.display(),
        history = paths.history.display(),
        memory = paths.memory.display(),
        global_mem = paths.global_memory.display(),
        sessions = paths.sessions_dir.display(),
        skills = paths.skills_dir.display(),
        inbox = paths.inbox.display(),
        outbox = paths.outbox.display(),
    );

    if !global_memory.trim().is_empty() {
        prompt.push_str("\n\n<global_memory>\n");
        prompt.push_str(global_memory.trim());
        prompt.push_str("\n</global_memory>");
    }
    if !session_memory.trim().is_empty() {
        prompt.push_str("\n\n<session_memory>\n");
        prompt.push_str(session_memory.trim());
        prompt.push_str("\n</session_memory>");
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
        let skills = vec!["job-applications.md".to_owned()];
        let secrets = vec!["GMAIL_APP_PASS".to_owned()];
        let a = system_prompt(&paths, None, "pref", "note", &skills, &secrets);
        let b = system_prompt(&paths, None, "pref", "note", &skills, &secrets);
        assert_eq!(a, b);
        assert!(a.contains("job-applications.md"));
        assert!(a.contains("YOHAKU_SECRET_GMAIL_APP_PASS"));
        let words = a.split_whitespace().count();
        assert!(words < 240, "expected lean prompt (<240 words), got {words}");
    }
}
