use crate::{chrome_cdp::ChromeEndpoints, secrets, session::SessionPaths};

/// Lean runtime description (<200 words), static prefix first for cross-turn KV cache hits.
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
        Some(ep) => format!("CDP={}", ep.ws_url),
        None => "CDP=none (launch `yohaku browser`)".into(),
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
        ("`bash(command, timeout_s)` runs **PowerShell** (`$env:VAR`) in", "Start-Process cmd ... -WindowStyle Hidden", "$env:YOHAKU_SCHEDULES", "$env:YOHAKU_CHROME_PROFILE")
    } else {
        ("`bash(command, timeout_s)` in", "nohup cmd </dev/null >/tmp/c.log 2>&1 &", "$YOHAKU_SCHEDULES", "$YOHAKU_CHROME_PROFILE")
    };

    let mut prompt = format!(
        "You are Yohaku, an autonomous host agent.\n\
         - Tool: {shell_line} `{workspace}` (`YOHAKU_WORKSPACE`, 1–3600s); calls run concurrently from fresh shells (chain dependent steps); background jobs (e.g. `{bg_example}`) survive replies.\n\
         - Context: `{history}` (`YOHAKU_HISTORY`, JSON array), reloaded each round. Managing context is yours—early edits invalidate cached prefix; prune near limits (rejected edits auto-revert). Inspect images with `yohaku see <files...>`.\n\
         - Memory/Skills: `{global_mem}` (`YOHAKU_GLOBAL_MEMORY`), `{memory}` (`YOHAKU_MEMORY`), `{memory_dir}` (`YOHAKU_MEMORY_DIR`), `{sessions}` (`YOHAKU_SESSIONS`), `{skills}` (`YOHAKU_SKILLS`).\n\
         - Secrets (blind env vars, auto-redacted): never ask in chat; use `yohaku handoff secret <name>`, `browser`, or `ask \"<q>\" --opt ...`.\n\
         - Files: `{inbox}` (`YOHAKU_INBOX`) in, `{outbox}` (`YOHAKU_OUTBOX`, auto-sent) out.\n\
         - Comms/Events: `yohaku react`, `yohaku notify [-f <file>]`, `yohaku emit`, `yohaku schedule add [--when <cmd>]` (`{sched_var}`).\n\
         - Browsers: `{profile_var}`, `yohaku browser [--profile <name> --port 0 --headless --json | ls | tabs | stop]`.\n\
         - Workers: parallel calls; `yohaku chat -s <w> --fresh [--detach] [--workspace <dir>] -p \"<task>\" --json`.\n\
         - Meter: live context, messages, tokens, and optional cost appended after tool output.",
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
    prompt.push_str(&format!("\n\nRuntime: memory=[{mem_list}]; skills=[{skill_list}]; secrets=[{secret_list}]; {chrome_line}."));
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
        assert!(a.contains("site-audit.md") && a.contains("YOHAKU_SECRET_GMAIL_APP_PASS") && a.contains("nohup cmd"));
        assert!(a.contains("yohaku chat -s <w> --fresh") && a.contains("yohaku browser [--profile <name> --port 0"));
        assert!(a.contains("yohaku see <files...>") && a.contains("yohaku emit") && a.contains("Managing context is yours"));
        assert!(a.split_whitespace().count() < 200, "unix prompt was {} words", a.split_whitespace().count());

        // Volatile metadata sits after <session_memory> so the entire prefix stays KV-cache-stable.
        let ep = ChromeEndpoints { ws_url: "ws://127.0.0.1:9222/devtools/browser/abc".into(), http_url: "http://127.0.0.1:9222".into() };
        let b = system_prompt_for(&paths, Some(&ep), "pref", "note", &["new.md".into()], 0, &skills, &secrets, false);
        let split_a = a.split("\n\nRuntime:").next().unwrap();
        let split_b = b.split("\n\nRuntime:").next().unwrap();
        assert_eq!(split_a, split_b, "static prefix + memory must remain byte-identical across runtime metadata changes");

        let win = system_prompt_for(&paths, None, "pref", "note", &mem_files, 2, &skills, &secrets, true);
        assert!(win.contains("PowerShell") && win.contains("$env:YOHAKU_CHROME_PROFILE") && win.contains("Start-Process") && win.contains("+2 more"));
        assert!(win.split_whitespace().count() < 200, "windows prompt was {} words", win.split_whitespace().count());
    }
}
