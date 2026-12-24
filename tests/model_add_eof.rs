use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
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

fn run_model_add(cfg_dir: &Path, state_dir: &Path, args: &[&str], stdin_data: &str) -> std::process::Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_yohaku"))
        .args(["--state-dir", &state_dir.to_string_lossy(), "model", "add"])
        .args(args)
        .env("YOHAKU_CONFIG_DIR", cfg_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn yohaku");
    child.stdin.take().unwrap().write_all(stdin_data.as_bytes()).unwrap();
    child.wait_with_output().expect("wait yohaku")
}

#[cfg(unix)]
#[test]
fn interactive_model_add_aborts_cleanly_on_eof_at_every_stage_and_saves_with_strict_perms() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new("yh-eof-add");
    let (cfg_dir, state_dir) = (tmp.path().join("cfg"), tmp.path().join("state"));
    let pdir = cfg_dir.join("providers");

    // EOF at prompt #1 (provider), #2 (API key), #3 (model), #4 (effort), #5 (profile name), plus compat URL prompt.
    for (stage, input) in [
        ("provider", ""),
        ("api_key", "2\n"),
        ("compat_url", "4\n"),
        ("model_name", "2\nsk-ant-test\n"),
        ("effort", "2\nsk-ant-test\nalt-m1\n"),
        ("profile_name", "2\nsk-ant-test\nalt-m1\nhigh\n"),
    ] {
        let out = run_model_add(&cfg_dir, &state_dir, &[], input);
        assert!(!out.status.success(), "expected non-zero exit on EOF at {stage}");
        assert!(!pdir.exists(), "must write zero files on EOF at {stage}");
    }

    // Complete input succeeds cleanly with 0700 config & providers dirs and 0600 profile file.
    let ok = run_model_add(&cfg_dir, &state_dir, &[], "2\nsk-ant-test\nalt-m1\nhigh\nmy-alt\n");
    assert!(ok.status.success(), "complete input failed: {}", String::from_utf8_lossy(&ok.stderr));
    let prof = pdir.join("my-alt.env");
    assert!(prof.is_file());
    assert_eq!(fs::metadata(&cfg_dir).unwrap().permissions().mode() & 0o777, 0o700);
    assert_eq!(fs::metadata(&pdir).unwrap().permissions().mode() & 0o777, 0o700);
    assert_eq!(fs::metadata(&prof).unwrap().permissions().mode() & 0o777, 0o600);
    let body = fs::read_to_string(&prof).unwrap();
    for expected in [
        "YOHAKU_MODEL_PROTOCOL=anthropic_compat",
        "ANTHROPIC_API_KEY=sk-ant-test",
        "ANTHROPIC_MODEL=alt-m1",
        "YOHAKU_REASONING_EFFORT=high",
    ] {
        assert!(body.contains(expected), "missing {expected} in:\n{body}");
    }
}

#[test]
fn non_interactive_model_add_rejects_empty_api_key_stdin_and_succeeds_with_key() {
    let tmp = TempDir::new("yh-cli-add");
    let (cfg_dir, state_dir) = (tmp.path().join("cfg"), tmp.path().join("state"));
    let pdir = cfg_dir.join("providers");

    let empty = run_model_add(&cfg_dir, &state_dir, &["alt", "--protocol", "anthropic", "--model", "alt-m1", "--api-key-stdin"], "   \n");
    assert!(!empty.status.success());
    assert!(!pdir.exists());

    let ok = run_model_add(&cfg_dir, &state_dir, &["alt", "--protocol", "anthropic", "--model", "alt-m1", "--effort", "LOW", "--api-key-stdin"], "sk-stdin-key\n");
    assert!(ok.status.success(), "stderr: {}", String::from_utf8_lossy(&ok.stderr));
    let body = fs::read_to_string(pdir.join("alt.env")).unwrap();
    assert!(body.contains("ANTHROPIC_API_KEY=sk-stdin-key") && body.contains("YOHAKU_REASONING_EFFORT=low"));
}

#[test]
fn model_add_rejects_reserved_and_invalid_names_before_prompting() {
    let tmp = TempDir::new("yh-upfront-name");
    let (cfg_dir, state_dir) = (tmp.path().join("cfg"), tmp.path().join("state"));
    let pdir = cfg_dir.join("providers");

    for (bad_name, expected_err) in [("default", "reserved"), ("../bad", "letters, digits")] {
        let out = run_model_add(&cfg_dir, &state_dir, &[bad_name], "");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "expected failure for {bad_name:?}");
        assert!(stdout.is_empty(), "must print zero wizard prompts for {bad_name:?}, got: {stdout:?}");
        assert!(stderr.contains(expected_err), "missing {expected_err:?} in stderr for {bad_name:?}: {stderr}");
        assert!(!stderr.contains("EOF") && !stderr.contains("aborted"), "must fail before EOF check for {bad_name:?}: {stderr}");
        assert!(!pdir.exists(), "must write zero files for {bad_name:?}");
    }
}

#[test]
fn interactive_repl_survives_turn_error_while_one_shot_exits_nonzero() {
    use std::{
        io::{BufRead, BufReader, Read},
        net::TcpListener,
        sync::{atomic::{AtomicUsize, Ordering}, Arc},
        thread,
    };

    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let step = Arc::new(AtomicUsize::new(0));
    let st2 = step.clone();
    thread::spawn(move || {
        for mut s in listener.incoming().flatten() {
            let n = st2.fetch_add(1, Ordering::SeqCst);
            let mut r = BufReader::new(s.try_clone().unwrap());
            let (mut l, mut cl) = (String::new(), 0usize);
            while r.read_line(&mut l).unwrap_or(0) > 0 && !l.trim().is_empty() {
                if let Some((k, v)) = l.trim().split_once(':') {
                    if k.eq_ignore_ascii_case("content-length") { cl = v.trim().parse().unwrap_or(0); }
                }
                l.clear();
            }
            let _ = r.read_exact(&mut vec![0u8; cl]);
            let (status, reason, body) = if n == 1 {
                (200, "OK", r#"{"choices":[{"message":{"role":"assistant","content":"RECOVERED_OK"}}],"usage":{"prompt_tokens":5,"completion_tokens":2}}"#)
            } else {
                (400, "Bad Request", r#"{"error":{"message":"simulated turn failure"}}"#)
            };
            let _ = s.write_all(format!("HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes());
        }
    });

    let tmp = TempDir::new("yh-repl-survive");
    let (cfg_dir, state_dir) = (tmp.path().join("cfg"), tmp.path().join("state"));
    let base_url = format!("http://127.0.0.1:{port}/v1");
    let base_cmd = |args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_yohaku"));
        cmd.args(["--state-dir", &state_dir.to_string_lossy(), "chat"]).args(args)
            .env("YOHAKU_CONFIG_DIR", &cfg_dir)
            .env("YOHAKU_MODEL_PROTOCOL", "openai_compat")
            .env("OPENAI_BASE_URL", &base_url)
            .env("OPENAI_MODEL", "test-m1");
        for k in ["OPENAI_API_KEY", "ANTHROPIC_API_KEY", "GEMINI_API_KEY", "GOOGLE_API_KEY", "YOHAKU_MODEL_URL", "YOHAKU_MODEL_NAME", "YOHAKU_MODEL_KEY", "YOHAKU_REASONING_EFFORT"] {
            cmd.env_remove(k);
        }
        cmd
    };

    // Interactive REPL survives HTTP 400 on Turn 1, prints error to stderr, recovers on Turn 2, exits 0 on /quit.
    let mut child = base_cmd(&["--session", "repl-survive"])
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped())
        .spawn().expect("spawn repl");
    child.stdin.take().unwrap().write_all(b"first prompt\nsecond prompt\n/quit\n").unwrap();
    let out = child.wait_with_output().expect("wait repl");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "REPL must exit 0 after surviving Turn 1 error; stderr:\n{stderr}");
    assert!(stderr.contains("Error:") && stderr.contains("simulated turn failure"), "expected Turn 1 error on stderr:\n{stderr}");
    assert!(stdout.contains("RECOVERED_OK"), "expected Turn 2 recovery on stdout:\n{stdout}");

    // One-shot `-p` mode still exits non-zero on HTTP 400.
    let one = base_cmd(&["--session", "oneshot-fail", "-p", "fail"]).output().expect("run one-shot");
    assert!(!one.status.success(), "one-shot `-p` must exit non-zero on turn failure");
}

#[test]
fn interactive_wizard_rejects_invalid_provider_and_bad_url_immediately() {
    let tmp = TempDir::new("yh-wiz-err");
    let (cfg_dir, state_dir) = (tmp.path().join("cfg"), tmp.path().join("state"));
    let pdir = cfg_dir.join("providers");

    // Invalid provider choice "99" fails immediately before API key or model prompts.
    let bad_prov = run_model_add(&cfg_dir, &state_dir, &[], "99\n");
    let p_out = String::from_utf8_lossy(&bad_prov.stdout);
    let p_err = String::from_utf8_lossy(&bad_prov.stderr);
    assert!(!bad_prov.status.success());
    assert!(p_err.contains("invalid provider choice"), "stderr: {p_err}");
    assert!(!p_out.contains("API key") && !p_out.contains("Default model name"), "must abort before follow-up prompts: {p_out}");
    assert!(!pdir.exists());

    // Option "4" with invalid Base URL fails immediately before API key or model prompts.
    let bad_url = run_model_add(&cfg_dir, &state_dir, &[], "4\nnot-a-url\n");
    let u_out = String::from_utf8_lossy(&bad_url.stdout);
    let u_err = String::from_utf8_lossy(&bad_url.stderr);
    assert!(!bad_url.status.success());
    assert!(u_err.contains("base URL must start with http://"), "stderr: {u_err}");
    assert!(!u_out.contains("API key") && !u_out.contains("Default model name"), "must abort before follow-up prompts: {u_out}");
    assert!(!pdir.exists());
}
