use crate::{chrome_cdp::ChromeEndpoints, secrets, session::{env_str, SessionPaths}};

/// Lean runtime-aware system prompt (<200 words), static prefix first for cross-session & cross-turn KV cache hits.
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
    daemon_active: bool,
) -> String {
    let expose_keys = env_str("YOHAKU_EXPOSE_PROVIDER_KEYS").as_deref() == Some("1");
    system_prompt_for(
        paths, chrome, global_memory, session_memory, memory_files, memory_omitted,
        skills, secret_names, daemon_active, expose_keys, cfg!(windows), cfg!(target_os = "linux"),
    )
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
    daemon_active: bool,
    expose_keys: bool,
    is_windows: bool,
    is_linux: bool,
) -> String {
    let (shell_line, bg_example, hist_var, sched_var, profile_var) = if is_windows {
        ("`bash` (PowerShell, `$env:VAR`)", "Start-Process cmd ... -WindowStyle Hidden", "$env:YOHAKU_HISTORY", "$env:YOHAKU_SCHEDULES", "$env:YOHAKU_CHROME_PROFILE")
    } else if is_linux {
        ("`bash`", "setsid nohup cmd </dev/null >/tmp/c.log 2>&1 &", "$YOHAKU_HISTORY", "$YOHAKU_SCHEDULES", "$YOHAKU_CHROME_PROFILE")
    } else {
        ("`bash`", "nohup cmd </dev/null >/tmp/c.log 2>&1 &", "$YOHAKU_HISTORY", "$YOHAKU_SCHEDULES", "$YOHAKU_CHROME_PROFILE")
    };
    let has_mem_or_skills = daemon_active || !global_memory.trim().is_empty() || !session_memory.trim().is_empty() || !memory_files.is_empty() || !skills.is_empty();
    let has_secrets = daemon_active || !secret_names.is_empty();
    let has_chrome = daemon_active || chrome.is_some();
    let has_workers = daemon_active || expose_keys;

    // Static, path-free core first so prefix bytes stay identical across sessions/trials and rounds.
    let mut prompt = format!(
        "You are Yohaku, an autonomous agent.\n\
         - Tool: {shell_line} in `YOHAKU_WORKSPACE` (`timeout_s` 1–3600, 300s default; `max_output_bytes`, `pipefail`). Fresh shells run concurrently (`&&` chains), yielding as still-running `job-N` (`wait_ms` 60s; 120s if `timeout_s>60`). Await/kill `job-N` via `session` before dependents (or stateful shells); `{bg_example}` outlives exit (sessions/jobs exit too).\n\
         - Output & Completion: Slice truncated logs over rerunning; use `pipefail` filtering tests. Plain text ends the run; solve independently. Before finishing, recheck original requirements, run existing tests, probe edge cases/defaults/errors/interactions, fix gaps, report outcomes.\n\
         - Context: Editable `{hist_var}` (early edits bust cache; invalid revert); `yohaku see <files...>` views images; `[meter]` usage/cache, `[jobs]` events."
    );
    if has_mem_or_skills {
        prompt.push_str("\n- Memory/Skills: `YOHAKU_GLOBAL_MEMORY`, `YOHAKU_MEMORY`, `YOHAKU_MEMORY_DIR`, `YOHAKU_SESSIONS`, `YOHAKU_SKILLS`.");
    }
    if has_secrets {
        prompt.push_str("\n- Secrets (blind, redacted): never ask in chat—use `yohaku handoff secret <name>`, `browser`, or `ask \"<q>\" --opt ...`.");
    }
    if daemon_active {
        prompt.push_str(&format!("\n- Comms/Files: `YOHAKU_INBOX`/`YOHAKU_OUTBOX`; `yohaku react`, `notify`, `emit`, `schedule add [--when <cmd>]` (`{sched_var}`)."));
    }
    if has_chrome {
        prompt.push_str(&format!("\n- Browsers: `{profile_var}`, `yohaku browser [--profile <name> --port 0 --headless --json | ls | tabs | stop]`."));
    }
    if has_workers {
        prompt.push_str("\n- Workers: `yohaku chat -s <w> --fresh [--detach] [--workspace <dir>] -p \"<task>\" --json`.");
    }
    prompt.push_str("\nNothing else is prescribed.");

    for (tag, body) in [("global_memory", global_memory), ("session_memory", session_memory)] {
        if !body.trim().is_empty() {
            prompt.push_str(&format!("\n\n<{tag}>\n{}\n</{tag}>", body.trim()));
        }
    }

    // Volatile/session-specific paths and runtime state live at the tail after memory blocks.
    let mut rt = vec![
        format!("workspace={}", paths.workspace.display()),
        format!("history={}", paths.history.display()),
    ];
    let mut guidance = Vec::new();
    for group in [&["AGENTS.override.md"][..], &["AGENTS.md", "AGENTS.MD"], &["CLAUDE.md", "CLAUDE.MD"]] {
        if let Some(&name) = group.iter().find(|n| std::fs::symlink_metadata(paths.workspace.join(n)).is_ok_and(|m| m.is_file())) {
            guidance.push(name);
        }
    }
    if !guidance.is_empty() {
        rt.push(format!("guidance=[{}]", guidance.join(", ")));
    }
    if has_mem_or_skills {
        let mem_list = if memory_files.is_empty() { "none".into() } else if memory_omitted > 0 { format!("{}, +{memory_omitted} more", memory_files.join(", ")) } else { memory_files.join(", ") };
        let skill_list = if skills.is_empty() { "none".into() } else { skills.join(", ") };
        rt.push(format!("memory=[{mem_list}]"));
        rt.push(format!("skills=[{skill_list}]"));
    }
    if has_secrets {
        let secret_list = if secret_names.is_empty() { "none".into() } else { secret_names.iter().map(|n| secrets::env_var_name(n)).collect::<Vec<_>>().join(", ") };
        rt.push(format!("secrets=[{secret_list}]"));
    }
    if has_chrome {
        rt.push(match chrome { Some(ep) => format!("CDP={}", ep.ws_url), None => "CDP=none (launch `yohaku browser`)".into() });
    }
    prompt.push_str(&format!("\n\nRuntime: {}.", rt.join("; ")));
    prompt
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn system_prompt_is_lean_and_cache_stable() {
        let paths = SessionPaths::from_root_with_workspace(&PathBuf::from("/tmp/yh"), "default", None);
        // 1. Standalone headless prompt omits dead daemon/handoff/worker/outbox noise and states completion contract.
        let headless = system_prompt_for(&paths, None, "", "", &[], 0, &[], &[], false, false, false, true);
        assert!(headless.contains("Plain text ends the run") && headless.contains("Nothing else is prescribed."));
        assert!(headless.contains("`job-N`") && headless.contains("`pipefail`") && headless.contains("recheck original requirements") && headless.contains("[jobs]") && headless.contains("setsid nohup cmd") && headless.contains("yohaku see <files...>"));
        assert!(!headless.contains("yohaku react") && !headless.contains("yohaku handoff") && !headless.contains("yohaku chat -s <w>"));
        assert!(headless.split_whitespace().count() < 130, "headless prompt was {} words", headless.split_whitespace().count());

        // Repository guidance filenames appear after Runtime: without busting static prefix or touching YOHAKU_WORKSPACE.
        let gdir = crate::test_util::TempDir::new("yh-prompt-guide");
        let gpaths = SessionPaths::from_root_with_workspace(&gdir, "g", None);
        gpaths.ensure_dirs().unwrap();
        std::fs::write(gpaths.workspace.join("AGENTS.override.md"), "# ov").unwrap();
        std::fs::write(gpaths.workspace.join("AGENTS.md"), "# guide").unwrap();
        std::fs::write(gpaths.workspace.join("CLAUDE.md"), "# guide").unwrap();
        let guided = system_prompt_for(&gpaths, None, "", "", &[], 0, &[], &[], false, false, false, true);
        assert_eq!(headless.split("\n\nRuntime:").next(), guided.split("\n\nRuntime:").next());
        assert!(guided.contains("guidance=[AGENTS.override.md, AGENTS.md, CLAUDE.md]"));

        // macOS prompt avoids Linux-only setsid while keeping nohup.
        let mac = system_prompt_for(&paths, None, "", "", &[], 0, &[], &[], false, false, false, false);
        assert!(mac.contains("nohup cmd") && !mac.contains("setsid nohup"));

        // Cross-session static prefix before Runtime: is 100% byte-identical across different workspaces!
        let paths2 = SessionPaths::from_root_with_workspace(&PathBuf::from("/tmp/other-trial"), "bench2", None);
        let headless2 = system_prompt_for(&paths2, None, "", "", &[], 0, &[], &[], false, false, false, true);
        assert_eq!(headless.split("\n\nRuntime:").next(), headless2.split("\n\nRuntime:").next());

        // 2. Full host/daemon prompt keeps all host capabilities, stays <200 words, and keeps prefix stable across runtime metadata changes.
        let (mem_files, skills, secrets) = (vec!["projects.md".into()], vec!["site-audit.md".into()], vec!["GMAIL_APP_PASS".into()]);
        let a = system_prompt_for(&paths, None, "pref", "note", &mem_files, 0, &skills, &secrets, true, false, false, true);
        assert!(a.contains("projects.md") && a.contains("YOHAKU_MEMORY_DIR"));
        assert!(a.contains("site-audit.md") && a.contains("YOHAKU_SECRET_GMAIL_APP_PASS") && a.contains("setsid nohup cmd"));
        assert!(a.contains("yohaku chat -s <w> --fresh") && a.contains("yohaku browser [--profile <name> --port 0"));
        assert!(a.contains("yohaku see <files...>") && a.contains("emit"));
        assert!(a.split_whitespace().count() < 200, "daemon unix prompt was {} words", a.split_whitespace().count());

        let ep = ChromeEndpoints { ws_url: "ws://127.0.0.1:9222/devtools/browser/abc".into(), http_url: "http://127.0.0.1:9222".into() };
        let b = system_prompt_for(&paths, Some(&ep), "pref", "note", &["new.md".into()], 0, &skills, &secrets, true, false, false, true);
        assert_eq!(a.split("\n\nRuntime:").next(), b.split("\n\nRuntime:").next(), "static prefix + memory must stay byte-identical");

        let win = system_prompt_for(&gpaths, None, "pref", "note", &mem_files, 2, &skills, &secrets, true, false, true, false);
        assert!(win.contains("PowerShell") && win.contains("$env:YOHAKU_CHROME_PROFILE") && win.contains("Start-Process") && win.contains("+2 more") && win.contains("guidance=[AGENTS.override.md, AGENTS.md, CLAUDE.md]"));
        assert!(win.split_whitespace().count() < 200, "windows prompt was {} words", win.split_whitespace().count());
    }
}
