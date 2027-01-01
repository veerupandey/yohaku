use serde_json::{json, Value};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    thread,
};

struct TempDir(PathBuf);
impl TempDir {
    fn new(prefix: &str) -> Self {
        Self(std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4().simple())))
    }
    fn path(&self) -> &Path { &self.0 }
}
impl Drop for TempDir {
    fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
}

struct CapturedReq {
    auth: Option<String>,
    body: Value,
}

fn spawn_capture_llm(reply: &'static str) -> (String, Arc<Mutex<Vec<CapturedReq>>>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let captured = Arc::new(Mutex::new(Vec::<CapturedReq>::new()));
    let cap2 = captured.clone();
    thread::spawn(move || {
        for mut s in listener.incoming().flatten() {
            let mut r = BufReader::new(s.try_clone().unwrap());
            let (mut first, mut line, mut cl, mut auth) = (String::new(), String::new(), 0usize, None);
            let _ = r.read_line(&mut first);
            while r.read_line(&mut line).unwrap_or(0) > 0 && !line.trim().is_empty() {
                if let Some((k, v)) = line.trim().split_once(':') {
                    if k.eq_ignore_ascii_case("content-length") {
                        cl = v.trim().parse().unwrap_or(0);
                    } else if k.eq_ignore_ascii_case("authorization") {
                        auth = Some(v.trim().to_owned());
                    }
                }
                line.clear();
            }
            let mut buf = vec![0u8; cl];
            let _ = r.read_exact(&mut buf);
            let body: Value = serde_json::from_slice(&buf).unwrap_or(Value::Null);
            cap2.lock().unwrap().push(CapturedReq { auth, body });
            let resp = json!({
                "choices": [{"message": {"role": "assistant", "content": reply}}],
                "usage": {"prompt_tokens": 12, "completion_tokens": 4}
            })
            .to_string();
            let _ = s.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp}",
                    resp.len()
                )
                .as_bytes(),
            );
        }
    });
    (format!("http://127.0.0.1:{port}/v1"), captured)
}

fn clean_env_cmd(cfg_dir: &Path, state_dir: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_yohaku"));
    cmd.args(["--state-dir", &state_dir.to_string_lossy()])
        .env("YOHAKU_CONFIG_DIR", cfg_dir);
    for k in [
        "YOHAKU_MODEL_PROTOCOL",
        "YOHAKU_MODEL_URL",
        "YOHAKU_MODEL_NAME",
        "YOHAKU_MODEL_KEY",
        "YOHAKU_REASONING_EFFORT",
        "OPENAI_API_KEY",
        "OPENAI_BASE_URL",
        "OPENAI_MODEL",
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_BASE_URL",
        "ANTHROPIC_MODEL",
        "GEMINI_API_KEY",
        "GOOGLE_API_KEY",
        "GEMINI_MODEL",
        "TELEGRAM_BOT_TOKEN",
        "TELEGRAM_OWNER_ID",
        "YOHAKU_WORKSPACE",
        "YOHAKU_SESSION",
    ] {
        cmd.env_remove(k);
    }
    cmd
}

#[test]
fn non_caging_ordinary_turn_is_verbatim_across_oneshot_json_and_repl() {
    let (base_url, captured) = spawn_capture_llm("OK_ECHO");
    let tmp = TempDir::new("yh-noncage");
    let (cfg_dir, state_dir) = (tmp.path().join("cfg"), tmp.path().join("state"));
    let prompt = "Inspect /Users/alice/app.rs and summarize";

    let run_mode = |sess: &str, extra: &[&str], stdin_data: Option<&str>| {
        let mut cmd = clean_env_cmd(&cfg_dir, &state_dir);
        cmd.args(["chat", "-s", sess])
            .args(extra)
            .env("YOHAKU_MODEL_PROTOCOL", "openai_compat")
            .env("OPENAI_BASE_URL", &base_url)
            .env("OPENAI_MODEL", "eq-m1")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if stdin_data.is_some() {
            cmd.stdin(Stdio::piped());
        }
        let mut child = cmd.spawn().unwrap();
        if let Some(data) = stdin_data {
            child.stdin.take().unwrap().write_all(data.as_bytes()).unwrap();
        }
        child.wait_with_output().unwrap()
    };

    let out_plain = run_mode("s1", &["-p", prompt], None);
    assert!(out_plain.status.success(), "stderr: {}", String::from_utf8_lossy(&out_plain.stderr));
    assert_eq!(String::from_utf8_lossy(&out_plain.stdout).trim(), "OK_ECHO");

    let out_json = run_mode("s2", &["-p", prompt, "--json"], None);
    assert!(out_json.status.success());
    let parsed: Value = serde_json::from_slice(&out_json.stdout).expect("--json stdout must be pure valid JSON");
    assert_eq!(parsed["reply"], "OK_ECHO");

    let out_repl = run_mode("s3", &[], Some(&format!("{prompt}\n/quit\n")));
    assert!(out_repl.status.success());
    assert!(String::from_utf8_lossy(&out_repl.stdout).contains("OK_ECHO"));

    let reqs = captured.lock().unwrap();
    assert_eq!(reqs.len(), 3, "expected exactly 1 model call per mode");

    // Non-Caging Invariant: static system prompt prefix, tools, model, and user text are identical!
    let sys_prefix = |v: &Value| {
        v["messages"][0]["content"]
            .as_str()
            .unwrap()
            .split("\n\nRuntime:")
            .next()
            .unwrap()
            .to_owned()
    };
    assert_eq!(sys_prefix(&reqs[0].body), sys_prefix(&reqs[1].body));
    assert_eq!(sys_prefix(&reqs[0].body), sys_prefix(&reqs[2].body));
    assert_eq!(reqs[0].body["tools"], reqs[1].body["tools"]);
    assert_eq!(reqs[0].body["tools"], reqs[2].body["tools"]);
    for r in reqs.iter() {
        assert_eq!(r.body["model"], "eq-m1");
        assert_eq!(r.body["messages"][1]["role"], "user");
        assert_eq!(r.body["messages"][1]["content"], prompt);
    }
}

#[test]
fn repl_slash_parity_typo_guard_literal_escape_and_oneshot_bypass() {
    let (base_url, captured) = spawn_capture_llm("LLM_OK");
    let tmp = TempDir::new("yh-repl-cmds");
    let (cfg_dir, state_dir) = (tmp.path().join("cfg"), tmp.path().join("state"));

    let script = concat!(
        "/help\n",
        "/modle\n",
        "/reset now\n",
        "/new work\n",
        "/sessions\n",
        "/schedules\n",
        "/secrets\n",
        "/status\n",
        "/Users/rakesh/project\n",
        "//reset\n",
        "/quit\n"
    );

    let mut child = clean_env_cmd(&cfg_dir, &state_dir)
        .args(["chat", "-s", "start"])
        .env("YOHAKU_MODEL_PROTOCOL", "openai_compat")
        .env("OPENAI_BASE_URL", &base_url)
        .env("OPENAI_MODEL", "cmd-m1")
        .env("NO_COLOR", "1")
        .env("TERM", "dumb")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(script.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "stderr:\n{stderr}");
    assert!(stderr.contains("Did you mean `/model`"), "missing typo hint:\n{stderr}");
    assert!(stderr.contains("Usage: /reset"), "missing destructive arg guard:\n{stderr}");
    assert!(stderr.contains("Started session 'work'"), "missing /new:\n{stderr}");
    assert!(!stderr.contains("\x1b["), "NO_COLOR + TERM=dumb must emit zero ANSI escapes:\n{stderr}");
    assert_eq!(stdout.matches("LLM_OK").count(), 2);

    // One-shot `-p '/reset'` MUST bypass slash parsing and send literal `/reset` to the model.
    let one = clean_env_cmd(&cfg_dir, &state_dir)
        .args(["chat", "-s", "oneshot", "-p", "/reset", "--json"])
        .env("YOHAKU_MODEL_PROTOCOL", "openai_compat")
        .env("OPENAI_BASE_URL", &base_url)
        .env("OPENAI_MODEL", "cmd-m1")
        .output()
        .unwrap();
    assert!(one.status.success());
    let _: Value = serde_json::from_slice(&one.stdout).expect("valid JSON");

    let reqs = captured.lock().unwrap();
    assert_eq!(reqs.len(), 3, "only path, //reset literal, and -p '/reset' should hit LLM");
    fn last_msg(r: &CapturedReq) -> &str { r.body["messages"].as_array().unwrap().last().unwrap()["content"].as_str().unwrap() }
    assert_eq!(last_msg(&reqs[0]), "/Users/rakesh/project");
    assert_eq!(last_msg(&reqs[1]), "/reset");
    assert_eq!(last_msg(&reqs[2]), "/reset");
}

#[test]
fn d1_ambient_openai_key_neither_masks_config_env_nor_leaks_to_custom_url() {
    let (base_url, captured) = spawn_capture_llm("LOCAL_OK");
    let tmp = TempDir::new("yh-d1-e2e");
    let (cfg_dir, state_dir) = (tmp.path().join("cfg"), tmp.path().join("state"));
    fs::create_dir_all(&cfg_dir).unwrap();
    fs::write(
        cfg_dir.join("config.env"),
        format!("YOHAKU_MODEL_PROTOCOL=openai_compat\nOPENAI_BASE_URL={base_url}\nOPENAI_MODEL=local-m1\n"),
    )
    .unwrap();

    let out = clean_env_cmd(&cfg_dir, &state_dir)
        .args(["chat", "-s", "d1", "-p", "hello"])
        .env("OPENAI_API_KEY", "sk-ambient-secret-do-not-leak")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "ambient OPENAI_API_KEY must not break config.env provider; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "LOCAL_OK");

    let reqs = captured.lock().unwrap();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].body["model"], "local-m1");
    assert!(
        reqs[0].auth.as_deref().is_none_or(|a| !a.contains("sk-ambient-secret-do-not-leak")),
        "ambient OPENAI_API_KEY leaked to custom endpoint: {:?}",
        reqs[0].auth
    );
}

#[test]
fn project_workspace_inference_binding_env_priority_and_root_flag() {
    let (base_url, captured) = spawn_capture_llm("WS_OK");
    let tmp = TempDir::new("yh-proj-e2e");
    let (cfg_dir, state_dir) = (tmp.path().join("cfg"), tmp.path().join("state"));
    let repo = tmp.path().join("kageha_rust");
    let sub = repo.join("src/nested");
    let env_ws = tmp.path().join("env-ws");
    fs::create_dir_all(repo.join(".git")).unwrap();
    fs::create_dir_all(&sub).unwrap();
    fs::create_dir_all(&env_ws).unwrap();
    fs::write(repo.join("AGENTS.md"), "# repo guide\n").unwrap();

    let run = |args: &[&str], cwd: &Path, extra_env: &[(&str, &str)]| {
        let mut cmd = clean_env_cmd(&cfg_dir, &state_dir);
        cmd.current_dir(cwd)
            .env("YOHAKU_MODEL_PROTOCOL", "openai_compat")
            .env("OPENAI_BASE_URL", &base_url)
            .env("OPENAI_MODEL", "ws-m1")
            .args(args);
        for (k, v) in extra_env { cmd.env(k, v); }
        cmd.output().unwrap()
    };

    // 1. Running `chat -p` inside `repo/src/nested` infers git root, binds project session `kageha_rust`, and detects AGENTS.md.
    let o1 = run(&["chat", "-p", "hi", "--json"], &sub, &[]);
    assert!(o1.status.success(), "stderr: {}", String::from_utf8_lossy(&o1.stderr));
    let j1: Value = serde_json::from_slice(&o1.stdout).unwrap();
    assert_eq!(j1["session"], "kageha_rust");
    let canon_repo = fs::canonicalize(&repo).unwrap();
    let stored = fs::read_to_string(state_dir.join("sessions/kageha_rust/workspace.txt")).unwrap();
    assert_eq!(stored.trim(), canon_repo.to_string_lossy());

    // 2. `-s custom` alone stays in private session workspace.
    let o2 = run(&["chat", "-s", "custom", "-p", "hi", "--json"], &sub, &[]);
    assert!(o2.status.success());
    assert!(!state_dir.join("sessions/custom/workspace.txt").exists());

    // 3. `YOHAKU_WORKSPACE` env uses `default` session (priority 2) without overwriting session binding.
    let o3 = run(&["chat", "-p", "hi", "--json"], &sub, &[("YOHAKU_WORKSPACE", env_ws.to_str().unwrap())]);
    assert!(o3.status.success(), "stderr: {}", String::from_utf8_lossy(&o3.stderr));
    let j3: Value = serde_json::from_slice(&o3.stdout).unwrap();
    assert_eq!(j3["session"], "default");

    // 4. Root `-w` works with bare `yohaku` (piped stdin) and rejects `-w` combined with a subcommand.
    let bad = run(&["-w", ".", "doctor"], &sub, &[]);
    assert!(!bad.status.success());
    assert!(String::from_utf8_lossy(&bad.stderr).contains("-w/--workspace"));

    let mut root_w = clean_env_cmd(&cfg_dir, &state_dir);
    root_w.current_dir(&sub)
        .env("YOHAKU_MODEL_PROTOCOL", "openai_compat")
        .env("OPENAI_BASE_URL", &base_url)
        .env("OPENAI_MODEL", "ws-m1")
        .args(["-w", "."])
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = root_w.spawn().unwrap();
    child.stdin.take().unwrap().write_all(b"hi from sub\n/quit\n").unwrap();
    let o4 = child.wait_with_output().unwrap();
    assert!(o4.status.success(), "stderr: {}", String::from_utf8_lossy(&o4.stderr));

    let reqs = captured.lock().unwrap();
    assert_eq!(reqs.len(), 4);
    let sys = |i: usize| reqs[i].body["messages"][0]["content"].as_str().unwrap();
    assert!(sys(0).contains(&format!("workspace={}", canon_repo.display())) && sys(0).contains("guidance=[AGENTS.md]"));
    assert!(sys(1).contains("sessions/custom/workspace"));
    assert!(sys(2).contains(&format!("workspace={}", fs::canonicalize(&env_ws).unwrap().display())));
    assert!(sys(3).contains(&format!("workspace={}", fs::canonicalize(&sub).unwrap().display())));
}

#[test]
fn resume_and_sessions_strictness_piped_compat_and_zero_llm_calls() {
    let (base_url, captured) = spawn_capture_llm("SHOULD_NOT_CALL");
    let tmp = TempDir::new("yh-resume-e2e");
    let (cfg_dir, state_dir) = (tmp.path().join("cfg"), tmp.path().join("state"));
    let sdir = state_dir.join("sessions/demo-one");
    fs::create_dir_all(&sdir).unwrap();
    fs::write(sdir.join("history.json"), serde_json::to_string_pretty(&[json!({"role": "user", "content": "check compaction thresholds"}), json!({"role": "assistant", "content": "Checked."})]).unwrap()).unwrap();

    // 1. Piped `yohaku sessions` prints exact bare names (script-compatible).
    let piped = clean_env_cmd(&cfg_dir, &state_dir).arg("sessions").output().unwrap();
    assert!(piped.status.success());
    assert_eq!(String::from_utf8_lossy(&piped.stdout).trim(), "demo-one");

    // 2. `yohaku resume nope` fails AND creates no session directory.
    let miss = clean_env_cmd(&cfg_dir, &state_dir)
        .env("YOHAKU_MODEL_PROTOCOL", "openai_compat")
        .env("OPENAI_BASE_URL", &base_url)
        .env("OPENAI_MODEL", "res-m1")
        .args(["resume", "nope"])
        .output().unwrap();
    assert!(!miss.status.success());
    assert!(!state_dir.join("sessions/nope").exists());

    // 3. In REPL: `/use nope` creates nothing, and `/resume` / `/sessions` make ZERO LLM calls.
    let mut child = clean_env_cmd(&cfg_dir, &state_dir)
        .env("YOHAKU_MODEL_PROTOCOL", "openai_compat")
        .env("OPENAI_BASE_URL", &base_url)
        .env("OPENAI_MODEL", "res-m1")
        .args(["chat", "-s", "demo-one"])
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped())
        .spawn().unwrap();
    child.stdin.take().unwrap().write_all(b"/use nope\n/sessions\n/resume\n/resume 1\n/quit\n").unwrap();
    let out = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stderr: {stderr}");
    assert!(stderr.contains("No session 'nope'"), "expected strict /use message, got:\n{stderr}");
    assert!(!state_dir.join("sessions/nope").exists(), "/use nope must not create a session dir");
    assert!(stderr.contains("check compaction thresholds"), "expected preview in /sessions, got:\n{stderr}");
    assert!(captured.lock().unwrap().is_empty(), "resume/sessions/use must make zero LLM calls");
}

#[test]
fn redteam_p0_worker_bound_workspace_fresh_switch_self_call_and_model_add_flags() {
    let (base_url, captured) = spawn_capture_llm("OK");
    let tmp = TempDir::new("yh-rt-cli");
    let (cfg_dir, state_dir) = (tmp.path().join("cfg"), tmp.path().join("state"));
    let (parent_ws, worker_ws) = (tmp.path().join("parent-tree"), tmp.path().join("worker-tree"));
    fs::create_dir_all(&parent_ws).unwrap();
    fs::create_dir_all(&worker_ws).unwrap();

    // P0-1: Create worker `w1` bound to `worker_ws`, then follow up from parent shell (`YOHAKU_WORKSPACE=parent_ws`): must stay in `worker_ws`!
    let o1 = clean_env_cmd(&cfg_dir, &state_dir)
        .args(["chat", "-s", "w1", "-w", worker_ws.to_str().unwrap(), "-p", "step 1", "--json"])
        .env("YOHAKU_MODEL_PROTOCOL", "openai_compat").env("OPENAI_BASE_URL", &base_url).env("OPENAI_MODEL", "m1")
        .output().unwrap();
    assert!(o1.status.success(), "stderr: {}", String::from_utf8_lossy(&o1.stderr));
    let o2 = clean_env_cmd(&cfg_dir, &state_dir)
        .args(["chat", "-s", "w1", "-p", "step 2", "--json"])
        .env("YOHAKU_WORKSPACE", &parent_ws)
        .env("YOHAKU_MODEL_PROTOCOL", "openai_compat").env("OPENAI_BASE_URL", &base_url).env("OPENAI_MODEL", "m1")
        .output().unwrap();
    assert!(o2.status.success(), "stderr: {}", String::from_utf8_lossy(&o2.stderr));
    let canon_worker = fs::canonicalize(&worker_ws).unwrap();
    let reqs_after_w1 = captured.lock().unwrap();
    assert!(reqs_after_w1[1].body["messages"][0]["content"].as_str().unwrap().contains(&format!("workspace={}", canon_worker.display())),
        "follow-up on bound session w1 must ignore parent YOHAKU_WORKSPACE");
    drop(reqs_after_w1);

    // P0-2: `chat -s A --fresh` followed by `/use B` then a prompt must NOT wipe B's history!
    let s_b = state_dir.join("sessions/sess-b");
    fs::create_dir_all(&s_b).unwrap();
    fs::write(s_b.join("history.json"), serde_json::to_string_pretty(&[json!({"role": "user", "content": "keep-b-marker"})]).unwrap()).unwrap();
    let mut child = clean_env_cmd(&cfg_dir, &state_dir)
        .args(["chat", "-s", "sess-a", "--fresh"])
        .env("YOHAKU_MODEL_PROTOCOL", "openai_compat").env("OPENAI_BASE_URL", &base_url).env("OPENAI_MODEL", "m1")
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped())
        .spawn().unwrap();
    child.stdin.take().unwrap().write_all(b"/use sess-b\nhello b\n/quit\n").unwrap();
    let o_b = child.wait_with_output().unwrap();
    assert!(o_b.status.success(), "stderr: {}", String::from_utf8_lossy(&o_b.stderr));
    let hist_b = fs::read_to_string(s_b.join("history.json")).unwrap();
    assert!(hist_b.contains("keep-b-marker"), "--fresh from sess-a must NOT wipe sess-b after /use: {hist_b}");

    // P1: Self-call `yohaku chat -s same -p` with `YOHAKU_SESSION=same` fails fast instead of deadlocking.
    let self_out = clean_env_cmd(&cfg_dir, &state_dir)
        .args(["chat", "-s", "w1", "-p", "recurse"])
        .env("YOHAKU_SESSION", "w1")
        .env("YOHAKU_MODEL_PROTOCOL", "openai_compat").env("OPENAI_BASE_URL", &base_url).env("OPENAI_MODEL", "m1")
        .output().unwrap();
    assert!(!self_out.status.success());
    assert!(String::from_utf8_lossy(&self_out.stderr).contains("recursively"));

    // P1: `model add --model foo` without `--protocol` rejects flags cleanly instead of ignoring them.
    let bad_add = clean_env_cmd(&cfg_dir, &state_dir)
        .args(["model", "add", "p1", "--model", "foo"])
        .output().unwrap();
    assert!(!bad_add.status.success());
    assert!(String::from_utf8_lossy(&bad_add.stderr).contains("--protocol"));
}
