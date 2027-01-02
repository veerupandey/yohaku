use super::{dedup_batch_call_ids, profiles::CODEX_URL, wire::*, Protocol, ProviderConfig, ToolCall};
use crate::test_util::TempDir;
use serde_json::json;
use std::fs;

#[test]
fn resolves_provider_from_env() {
    assert!(ProviderConfig::from_lookup(|k| (k == "OPENAI_API_KEY").then(|| "sk-t".into())).is_err());
    assert!(ProviderConfig::from_lookup(|k| (k == "YOHAKU_MODEL_PROTOCOL").then(|| "codex".into())).is_err());

    let oai = ProviderConfig::from_lookup(|k| match k { "OPENAI_API_KEY" => Some("sk-t".into()), "OPENAI_MODEL" => Some("test-model".into()), _ => None }).unwrap();
    assert_eq!((oai.protocol, oai.model.as_str()), (Protocol::OpenAiResponses, "test-model"));
    let ant = ProviderConfig::from_lookup(|k| match k { "ANTHROPIC_API_KEY" => Some("sk-a".into()), "ANTHROPIC_MODEL" => Some("test-anthropic".into()), _ => None }).unwrap();
    assert_eq!((ant.protocol, ant.model.as_str()), (Protocol::Anthropic, "test-anthropic"));
    let cfg = ProviderConfig::from_lookup(|k| match k { "OPENAI_BASE_URL" => Some("http://127.0.0.1:8080/v1".into()), "OPENAI_MODEL" => Some("local-model".into()), _ => None }).unwrap();
    assert_eq!((cfg.protocol, cfg.url.as_str()), (Protocol::OpenAiCompat, "http://127.0.0.1:8080/v1/chat/completions"));
    let gem = ProviderConfig::from_lookup(|k| match k { "GEMINI_API_KEY" => Some("AIza-t".into()), "GEMINI_MODEL" => Some("test-gemini".into()), _ => None }).unwrap();
    assert_eq!((gem.protocol, gem.model.as_str()), (Protocol::OpenAiCompat, "test-gemini"));
    assert!(gem.url.contains("generativelanguage.googleapis.com"));
    let cdx = ProviderConfig::from_lookup(|k| match k { "YOHAKU_MODEL_PROTOCOL" => Some("codex".into()), "OPENAI_MODEL" => Some("test-codex".into()), _ => None }).unwrap();
    assert_eq!((&cdx.protocol, cdx.url.as_str(), cdx.model.as_str()), (&Protocol::OpenAiResponses, CODEX_URL, "test-codex"));
    let wire = to_compat_msg(&json!({"role": "assistant", "content": "", "tool_calls": [{"id": "c1", "name": "bash", "arguments": {"command": "ls"}}], "reasoning": [{"reasoning_content": "step 1"}, {"call_id": "c1", "thought_signature": "sig_gem_1"}]}));
    assert_eq!(wire["reasoning_content"], "step 1");
    assert_eq!(wire["tool_calls"][0]["extra_content"]["google"]["thought_signature"], "sig_gem_1");

    let dir = TempDir::new("yh-prov");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("gem.env"), "YOHAKU_MODEL_PROTOCOL=gemini\nGEMINI_API_KEY=AIza-p\nGEMINI_MODEL=test-gem-1\nYOHAKU_REASONING_EFFORT=medium\n").unwrap();
    fs::write(dir.join("prov.env"), "OPENAI_BASE_URL=https://api.example.com/v1\nOPENAI_API_KEY=pk-1\n").unwrap();
    let cli = ProviderConfig::from_lookup_with_override(|k| (k == "OPENAI_API_KEY").then(|| "sk-t".into()), &dir, Some("custom-model@high")).unwrap();
    assert_eq!((cli.model.as_str(), cli.effort.as_deref()), ("custom-model", Some("high")));
    let cli_prof = ProviderConfig::from_lookup_with_override(|_| None, &dir, Some("prov:org/model-a:free@low")).unwrap();
    assert_eq!((cli_prof.model.as_str(), cli_prof.effort.as_deref()), ("org/model-a:free", Some("low")));

    let g = cdx.resolve_override_in("gem:test-gem-2", &dir, |_| None).unwrap();
    assert_eq!((g.model.as_str(), g.effort.as_deref()), ("test-gem-2", Some("medium")));
    assert_eq!(cdx.resolve_override_in("prov:org/model-a:free@low", &dir, |_| None).unwrap().effort.as_deref(), Some("low"));
    assert_eq!(cdx.resolve_override_in("@high", &dir, |_| None).unwrap().effort.as_deref(), Some("high"));
    assert_eq!(cdx.resolve_override_in("other-model@default", &dir, |_| None).unwrap().effort, None);
    assert_eq!(parse_max_output_tokens(Some(" 4096 ")), Some(4096));
    assert_eq!(parse_max_output_tokens(Some("0")), None);
    assert_eq!(parse_max_output_tokens(Some("abc")), None);
    assert_eq!(parse_max_output_tokens(None), None);
}

#[test]
fn assembles_compat_sse_stream() {
    let sse = concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"reasoning_content\":\"think \"}}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"more\",\"content\":\"Running \"}}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"cmd\",\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"bash\",\"arguments\":\"{\\\"command\\\":\"}}]}}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"echo hi\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":120,\"completion_tokens\":18,\"prompt_tokens_details\":{\"cached_tokens\":64}}}\n\n",
        "data: [DONE]\n"
    );
    let assembled = assemble_compat_sse(std::io::Cursor::new(sse)).unwrap();
    let msg = &assembled["choices"][0]["message"];
    assert_eq!(msg["reasoning_content"], "think more");
    assert_eq!(msg["content"], "Running cmd");
    assert_eq!(msg["tool_calls"][0]["id"], "call_1");
    assert_eq!(msg["tool_calls"][0]["function"]["name"], "bash");
    assert_eq!(msg["tool_calls"][0]["function"]["arguments"], "{\"command\":\"echo hi\"}");
    assert_eq!(assembled["usage"]["prompt_tokens"], 120);
    assert_eq!(assembled["usage"]["prompt_tokens_details"]["cached_tokens"], 64);

    assert!(assemble_compat_sse(std::io::Cursor::new("data: [DONE]\n")).is_err());
    assert!(assemble_compat_sse(std::io::Cursor::new("data: {\"error\":{\"message\":\"upstream drop\"}}\n\ndata: [DONE]\n")).is_err());
    let sse_ctx = assemble_compat_sse(std::io::Cursor::new("data: {\"error\":{\"message\":\"context budget exhausted\"}}\n\n")).unwrap_err().downcast::<super::ModelApiError>().unwrap();
    assert!(sse_ctx.status == 400 && sse_ctx.is_context_overflow() && !sse_ctx.is_failover_eligible());
    let sse_pol = assemble_compat_sse(std::io::Cursor::new("data: {\"error\":{\"message\":\"Blocked by content filter\"}}\n\n")).unwrap_err().downcast::<super::ModelApiError>().unwrap();
    assert!(sse_pol.status == 403 && sse_pol.is_policy_rejection() && !sse_pol.is_failover_eligible());
    let sse_rl = assemble_compat_sse(std::io::Cursor::new("data: {\"error\":{\"message\":\"RESOURCE_EXHAUSTED: Quota exceeded for requests per minute\"}}\n\n")).unwrap_err().downcast::<super::ModelApiError>().unwrap();
    assert!(sse_rl.status == 429 && sse_rl.is_rate_limited() && !sse_rl.is_quota_exhausted());
    let len_only = assemble_compat_sse(std::io::Cursor::new("data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"partial\"},\"finish_reason\":\"length\"}]}\n\ndata: [DONE]\n")).unwrap();
    assert_eq!(len_only["choices"][0]["finish_reason"], "length");

    // Dropped streams without finish_reason or [DONE] must error so transport retries / wrap-up fallback trigger.
    assert!(assemble_compat_sse(std::io::Cursor::new("data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Halfway\"}}]}\n\n")).is_err());
    assert!(assemble_compat_sse(std::io::Cursor::new("data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"bash\",\"arguments\":\"{\\\"command\\\":\\\"ls\"}}]}}]}\n\n")).is_err());
    assert!(assemble_compat_sse(std::io::Cursor::new("data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"bash\",\"arguments\":\"{\\\"command\\\":\\\"ls\"}}]}}]}\n\ndata: [DONE]\n")).is_err());
    assert_eq!(assemble_compat_sse(std::io::Cursor::new("data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Done\"}}]}\n\ndata: [DONE]\n")).unwrap()["choices"][0]["message"]["content"], "Done");
    assert_eq!(assemble_compat_sse(std::io::Cursor::new("data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Done\"},\"finish_reason\":\"stop\"}]}\n\n")).unwrap()["choices"][0]["finish_reason"], "stop");
}

#[test]
fn assembles_responses_sse_stream() {
    let sse = concat!(
        "event: response.created\n",
        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\",\"status\":\"in_progress\"}}\n\n",
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"hi\"}]}],\"usage\":{\"input_tokens\":80,\"output_tokens\":5,\"input_tokens_details\":{\"cached_tokens\":32}}}}\n\n"
    );
    let completed = assemble_responses_sse(std::io::Cursor::new(sse)).unwrap();
    assert_eq!(completed["output"][0]["content"][0]["text"], "hi");
    assert_eq!(completed["usage"]["input_tokens"], 80);
    assert_eq!(completed["usage"]["input_tokens_details"]["cached_tokens"], 32);

    let incomplete = "data: {\"type\":\"response.incomplete\",\"response\":{\"status\":\"incomplete\",\"output\":[]}}\n\n";
    assert_eq!(assemble_responses_sse(std::io::Cursor::new(incomplete)).unwrap()["status"], "incomplete");

    let failed = "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"message\":\"billing_not_active\"}}}\n\n";
    let resp_q = assemble_responses_sse(std::io::Cursor::new(failed)).unwrap_err().downcast::<super::ModelApiError>().unwrap();
    assert!(resp_q.status == 402 && resp_q.is_quota_exhausted() && resp_q.is_failover_eligible());
    for msg in ["spending_limit", "plan_limit", "insufficient_quota"] {
        let e = assemble_compat_sse(std::io::Cursor::new(format!("data: {{\"error\":{{\"message\":\"{msg}\"}}}}\n\n"))).unwrap_err().downcast::<super::ModelApiError>().unwrap();
        assert!(e.status == 402 && e.is_quota_exhausted());
    }

    let truncated = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\n";
    assert!(assemble_responses_sse(std::io::Cursor::new(truncated)).is_err());
}

#[test]
fn normalizes_non_object_tool_call_arguments_across_protocols() {
    let msg = json!({
        "role": "assistant",
        "content": "",
        "tool_calls": [
            {"id": "c1", "name": "bash", "arguments": "[pruned stale tool arguments]"},
            {"id": "c2", "name": "bash", "arguments": "{\"command\":\"ls\"}"},
            {"id": "c3", "name": "bash", "arguments": {"command": "pwd"}}
        ]
    });
    let compat = to_compat_msg(&msg);
    assert_eq!(compat["tool_calls"][0]["function"]["arguments"], "{}");
    assert_eq!(compat["tool_calls"][1]["function"]["arguments"], "{\"command\":\"ls\"}");
    assert_eq!(compat["tool_calls"][2]["function"]["arguments"], "{\"command\":\"pwd\"}");

    let mut resp = Vec::new();
    to_responses_items(&msg, &mut resp);
    assert_eq!(resp[0]["arguments"], "{}");
    assert_eq!(resp[1]["arguments"], "{\"command\":\"ls\"}");
    assert_eq!(resp[2]["arguments"], "{\"command\":\"pwd\"}");

    let anth = to_anthropic_msgs(&[msg]);
    assert_eq!(anth[0]["content"][0]["input"], json!({}));
    assert_eq!(anth[0]["content"][1]["input"], json!({"command": "ls"}));
    assert_eq!(anth[0]["content"][2]["input"], json!({"command": "pwd"}));
}

#[test]
fn sends_commandcode_session_header_on_every_protocol() {
    use super::{conversation_id, ModelClient, SESSION_HEADER};
    use std::{io::{BufRead, BufReader, Read, Write}, net::TcpListener, sync::mpsc, thread};
    assert_eq!(conversation_id("tg_42"), "yohaku-tg_42");
    assert!(conversation_id(&"x".repeat(400)).len() <= 256);
    for (protocol, path, reply) in [
        (Protocol::OpenAiCompat, "/v1/chat/completions", json!({"choices": [{"message": {"content": "ok"}, "finish_reason": "stop"}]})),
        (Protocol::OpenAiResponses, "/v1/responses", json!({"output": [], "status": "completed"})),
        (Protocol::Anthropic, "/v1/messages", json!({"content": [], "stop_reason": "end_turn"})),
    ] {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let mut s = listener.incoming().flatten().next().unwrap();
            let mut r = BufReader::new(s.try_clone().unwrap());
            let (mut l, mut cl, mut sid) = (String::new(), 0usize, None);
            while r.read_line(&mut l).unwrap_or(0) > 0 && !l.trim().is_empty() {
                if let Some((k, v)) = l.trim().split_once(':') {
                    if k.eq_ignore_ascii_case("content-length") { cl = v.trim().parse().unwrap_or(0); }
                    if k.eq_ignore_ascii_case(SESSION_HEADER) { sid = Some(v.trim().to_owned()); }
                }
                l.clear();
            }
            let _ = r.read_exact(&mut vec![0u8; cl]);
            let body = serde_json::to_vec(&reply).unwrap();
            let _ = s.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).as_bytes());
            let _ = s.write_all(&body);
            tx.send(sid).unwrap();
        });
        let cfg = ProviderConfig { protocol, url: format!("http://127.0.0.1:{port}{path}"), api_key: "k".into(), model: "m".into(), effort: None, context_window: None, pricing: Default::default(), agy_skip_permissions: false };
        ModelClient::new(cfg).unwrap().complete_with_workspace("tg_42", "sys", &[json!({"role": "user", "content": "hi"})], None).unwrap();
        assert_eq!(rx.recv().unwrap().as_deref(), Some("yohaku-tg_42"), "{path}");
    }
}

#[test]
fn wrap_up_transcript_preserves_reasoning_signatures_and_tool_pairing_across_protocols() {
    let wrap_user = json!({"role": "user", "content": "[harness] Tool execution has ended for this turn. Reply in plain text without calling tools."});
    let tool_out = json!({"role": "tool", "tool_call_id": "c1", "content": "{\"exit_code\":0,\"output\":\"done\"}\n[meter] round=1/1 remaining=0 turn_tools=1 turn_elapsed=2s"});

    // 1. OpenAI Compat + Gemini thought_signature & reasoning_content
    let compat_hist = [
        json!({"role": "user", "content": "render video"}),
        json!({"role": "assistant", "content": "", "tool_calls": [{"id": "c1", "name": "bash", "arguments": {"command": "echo done"}}], "reasoning": [{"reasoning_content": "step thought"}, {"call_id": "c1", "thought_signature": "sig_gem"}]}),
        tool_out.clone(),
        wrap_user.clone(),
    ];
    let compat: Vec<serde_json::Value> = compat_hist.iter().map(to_compat_msg).collect();
    assert_eq!(compat.len(), 4);
    assert_eq!(compat[1]["reasoning_content"], "step thought");
    assert_eq!(compat[1]["tool_calls"][0]["extra_content"]["google"]["thought_signature"], "sig_gem");
    assert_eq!((compat[2]["role"].as_str(), compat[2]["tool_call_id"].as_str()), (Some("tool"), Some("c1")));
    assert_eq!(compat[3]["role"], "user");
    assert!(compat[3]["content"].as_str().unwrap().contains("Tool execution has ended"));

    // 2. OpenAI Responses / Codex with encrypted reasoning item
    let resp_hist = [
        json!({"role": "user", "content": "render video"}),
        json!({"role": "assistant", "content": "", "tool_calls": [{"id": "c1", "name": "bash", "arguments": {"command": "echo done"}}], "reasoning": [{"type": "reasoning", "id": "rs_enc", "encrypted_content": "enc_blob", "summary": []}]}),
        tool_out.clone(),
        wrap_user.clone(),
    ];
    let mut resp = Vec::new();
    for m in &resp_hist { to_responses_items(m, &mut resp); }
    assert_eq!(resp.len(), 5);
    assert_eq!((resp[1]["type"].as_str(), resp[1]["encrypted_content"].as_str()), (Some("reasoning"), Some("enc_blob")));
    assert_eq!((resp[2]["type"].as_str(), resp[2]["call_id"].as_str()), (Some("function_call"), Some("c1")));
    assert_eq!((resp[3]["type"].as_str(), resp[3]["call_id"].as_str()), (Some("function_call_output"), Some("c1")));
    assert_eq!(resp[4]["role"], "user");
    assert!(resp[4]["content"][0]["text"].as_str().unwrap().contains("Tool execution has ended"));

    // 3. Anthropic thinking + tool_use followed by merged user [tool_result, text]
    let anth_hist = [
        json!({"role": "user", "content": "render video"}),
        json!({"role": "assistant", "content": "", "tool_calls": [{"id": "c1", "name": "bash", "arguments": {"command": "echo done"}}], "reasoning": [{"type": "thinking", "thinking": "check output", "signature": "sig_anth"}]}),
        tool_out,
        wrap_user,
    ];
    let anth = to_anthropic_msgs(&anth_hist);
    assert_eq!(anth.len(), 3);
    let asst_blocks = anth[1]["content"].as_array().unwrap();
    assert_eq!(asst_blocks.len(), 2);
    assert_eq!((asst_blocks[0]["type"].as_str(), asst_blocks[0]["signature"].as_str()), (Some("thinking"), Some("sig_anth")));
    assert_eq!((asst_blocks[1]["type"].as_str(), asst_blocks[1]["id"].as_str()), (Some("tool_use"), Some("c1")));
    let user_blocks = anth[2]["content"].as_array().unwrap();
    assert_eq!(user_blocks.len(), 2);
    assert_eq!((user_blocks[0]["type"].as_str(), user_blocks[0]["tool_use_id"].as_str()), (Some("tool_result"), Some("c1")));
    assert_eq!(user_blocks[1]["type"], "text");
    assert!(user_blocks[1]["text"].as_str().unwrap().contains("Tool execution has ended"));
}

#[test]
fn manages_and_switches_provider_profiles_safely() {
    use super::profiles::{
        build_profile_env_lines, list_provider_profiles_in, normalize_model_switch,
        remove_provider_profile, save_provider_profile, summarize_provider_profiles,
        switch_model_override, OLLAMA_URL, OPENROUTER_URL,
    };

    let dir = TempDir::new("yh-prof-crud");
    for bad in ["", "default", "ADD", "rm", "list", "../escape", "has space", "a:b"] { assert!(save_provider_profile(&dir, bad, &["A=1".into()]).is_err(), "{bad:?}"); }
    assert!(build_profile_env_lines("openai", Some("m\nBAD=1"), Some("k"), None, None).is_err());
    assert!(build_profile_env_lines("openai_compat", Some("m"), None, None, None).is_err());

    save_provider_profile(&dir, "ollama", &build_profile_env_lines("ollama", Some("local-m1"), None, None, Some("low")).unwrap()).unwrap();
    save_provider_profile(&dir, "openrouter", &build_profile_env_lines("openrouter", None, Some("or-secret-key"), None, None).unwrap()).unwrap();
    save_provider_profile(&dir, "claude", &build_profile_env_lines("anthropic", Some("ant-m1"), Some("ant-secret-key"), None, Some("high")).unwrap()).unwrap();
    assert_eq!(list_provider_profiles_in(&dir), vec!["claude", "ollama", "openrouter"]);

    let summaries = summarize_provider_profiles(&dir);
    assert_eq!(summaries.len(), 3);
    for (_, d) in &summaries { assert!(!d.contains("or-secret-key") && !d.contains("ant-secret-key"), "key leaked: {d}"); }
    assert!(summaries[1].1.contains(OLLAMA_URL) && summaries[2].1.contains(OPENROUTER_URL));

    let base = ProviderConfig::from_lookup(|k| match k { "OPENAI_API_KEY" => Some("sk-base".into()), "OPENAI_MODEL" => Some("base-model".into()), _ => None }).unwrap();
    let mut ov = None;
    let c1 = switch_model_override(&base, &mut ov, "claude", &dir, |_| None).unwrap().unwrap();
    assert_eq!((c1.protocol, c1.model.as_str(), c1.effort.as_deref(), ov.as_deref()), (Protocol::Anthropic, "ant-m1", Some("high"), Some("claude")));
    let c2 = switch_model_override(&base, &mut ov, "ant-m2 low", &dir, |_| None).unwrap().unwrap();
    assert_eq!((c2.protocol, c2.model.as_str(), c2.effort.as_deref(), ov.as_deref()), (Protocol::Anthropic, "ant-m2", Some("low"), Some("claude:ant-m2@low")));
    let c3 = switch_model_override(&base, &mut ov, "@max", &dir, |_| None).unwrap().unwrap();
    assert_eq!((c3.protocol, c3.model.as_str(), c3.effort.as_deref()), (Protocol::Anthropic, "ant-m2", Some("max")));
    let c4 = switch_model_override(&base, &mut ov, "openrouter:vendor/model:free", &dir, |_| None).unwrap().unwrap();
    assert_eq!((c4.protocol, c4.model.as_str()), (Protocol::OpenAiCompat, "vendor/model:free"));
    assert!(c4.url.starts_with(OPENROUTER_URL));
    assert_eq!(normalize_model_switch(ov.as_deref(), "default:base-fast@low", &["openrouter".into()]), "base-fast@low");
    let c5 = switch_model_override(&base, &mut ov, "default:base-fast@low", &dir, |_| None).unwrap().unwrap();
    assert_eq!((c5.protocol, c5.model.as_str(), c5.effort.as_deref()), (Protocol::OpenAiResponses, "base-fast", Some("low")));
    assert!(switch_model_override(&base, &mut ov, "default", &dir, |_| None).unwrap().is_none() && ov.is_none());

    assert!(remove_provider_profile(&dir, "../escape").is_err());
    assert!(remove_provider_profile(&dir, "ollama").unwrap() && !remove_provider_profile(&dir, "ollama").unwrap());
    assert_eq!(list_provider_profiles_in(&dir), vec!["claude", "openrouter"]);
}

#[test]
fn normalize_model_switch_in_handles_default_effort_sticky_and_cross_profile() {
    use super::profiles::{
        build_profile_env_lines, normalize_model_switch_in, save_provider_profile, switch_model_override,
    };

    let dir = TempDir::new("yh-norm-in");
    save_provider_profile(&dir, "prof-a", &build_profile_env_lines("anthropic", Some("alt-m1"), Some("sk-a"), None, Some("medium")).unwrap()).unwrap();
    save_provider_profile(&dir, "prof-b", &build_profile_env_lines("openrouter", Some("vendor/b1"), Some("sk-b"), None, None).unwrap()).unwrap();

    // Mixed-case default: prefix always breaks out of active profile back to base provider.
    assert_eq!(normalize_model_switch_in(Some("prof-a:alt-m1@high"), "Default:foo", &dir), "foo");
    assert_eq!(normalize_model_switch_in(Some("prof-a:alt-m1@high"), "DEFAULT:bar@low", &dir), "bar@low");
    assert_eq!(normalize_model_switch_in(Some("prof-a"), "DeFaUlT:bar low", &dir), "bar@low");
    assert_eq!(normalize_model_switch_in(Some("prof-a:alt-m1"), "default:@high", &dir), "@high");

    // Effort-only switching preserves current target (or none) and replaces prior effort.
    assert_eq!(normalize_model_switch_in(None, "@high", &dir), "@high");
    assert_eq!(normalize_model_switch_in(Some("@low"), "@high", &dir), "@high");
    assert_eq!(normalize_model_switch_in(Some("prof-a"), "@high", &dir), "prof-a@high");
    assert_eq!(normalize_model_switch_in(Some("prof-a:alt-m1@low"), "@high", &dir), "prof-a:alt-m1@high");
    assert_eq!(normalize_model_switch_in(Some("base-m1@low"), "@max", &dir), "base-m1@max");

    // Sticky profile switching keeps current profile for plain models & colon-suffixed model IDs.
    assert_eq!(normalize_model_switch_in(Some("prof-a"), "alt-m2", &dir), "prof-a:alt-m2");
    assert_eq!(normalize_model_switch_in(Some("prof-a:alt-m1@low"), "alt-m2 high", &dir), "prof-a:alt-m2@high");
    assert_eq!(normalize_model_switch_in(Some("prof-b"), "vendor/m2:free", &dir), "prof-b:vendor/m2:free");
    assert_eq!(normalize_model_switch_in(Some("prof-a:alt-m1@low"), "prof-a", &dir), "prof-a");
    assert_eq!(normalize_model_switch_in(Some("base-m1@low"), "base-m2", &dir), "base-m2");

    // Switching directly between two saved profiles replaces profile rather than nesting.
    assert_eq!(normalize_model_switch_in(Some("prof-a:alt-m1@low"), "prof-b", &dir), "prof-b");
    assert_eq!(normalize_model_switch_in(Some("prof-a:alt-m1@low"), "prof-b:vendor/b2 high", &dir), "prof-b:vendor/b2@high");
    assert_eq!(normalize_model_switch_in(Some("prof-b:vendor/b1@low"), "prof-a@max", &dir), "prof-a@max");

    // Failed switch_model_override must leave current override intact.
    let base = ProviderConfig::from_lookup(|k| match k { "OPENAI_API_KEY" => Some("sk-base".into()), "OPENAI_MODEL" => Some("base-m1".into()), _ => None }).unwrap();
    let mut empty_ov = None;
    assert!(switch_model_override(&base, &mut empty_ov, "@", &dir, |_| None).is_err() && empty_ov.is_none());
    let mut ov = Some("prof-a:alt-m1@low".to_owned());
    assert!(switch_model_override(&base, &mut ov, "default:", &dir, |_| None).is_err());
    assert_eq!(ov.as_deref(), Some("prof-a:alt-m1@low"));
}

#[test]
fn build_profile_env_lines_covers_all_protocols_sanitization_and_permissions() {
    use super::profiles::{build_profile_env_lines, save_provider_profile, OLLAMA_URL, OPENROUTER_URL};

    // All 7 canonical protocol aliases (+ extra aliases & case-insensitivity).
    let oai = build_profile_env_lines("OpenAI", Some("test-m1"), Some(" sk-oai \n"), Some("https://oai.example/v1"), Some("high")).unwrap();
    assert_eq!(oai, vec!["YOHAKU_MODEL_PROTOCOL=openai_responses", "OPENAI_BASE_URL=https://oai.example/v1", "OPENAI_API_KEY=sk-oai", "OPENAI_MODEL=test-m1", "YOHAKU_REASONING_EFFORT=high"]);
    assert_eq!(build_profile_env_lines("openai_responses", Some("test-m1"), Some("sk-oai"), None, Some("default")).unwrap(), vec!["YOHAKU_MODEL_PROTOCOL=openai_responses", "OPENAI_API_KEY=sk-oai", "OPENAI_MODEL=test-m1"]);

    let ant = build_profile_env_lines("anthropic", Some("ant-m1"), Some("sk-ant"), Some("https://ant.example/v1"), Some("DEFAULT")).unwrap();
    assert_eq!(ant, vec!["YOHAKU_MODEL_PROTOCOL=anthropic_compat", "ANTHROPIC_BASE_URL=https://ant.example/v1", "ANTHROPIC_API_KEY=sk-ant", "ANTHROPIC_MODEL=ant-m1"]);
    assert_eq!(build_profile_env_lines("anthropic_compat", Some("ant-m1"), Some("sk-ant"), None, Some("low")).unwrap(), vec!["YOHAKU_MODEL_PROTOCOL=anthropic_compat", "ANTHROPIC_API_KEY=sk-ant", "ANTHROPIC_MODEL=ant-m1", "YOHAKU_REASONING_EFFORT=low"]);

    let gem = build_profile_env_lines("gemini", Some("gem-m1"), Some("sk-gem"), None, Some("medium")).unwrap();
    assert_eq!(gem, vec!["YOHAKU_MODEL_PROTOCOL=gemini", "GEMINI_API_KEY=sk-gem", "GEMINI_MODEL=gem-m1", "YOHAKU_REASONING_EFFORT=medium"]);

    let cdx = build_profile_env_lines("codex", Some("cdx-m1"), Some("ignored-key"), None, Some("high")).unwrap();
    assert_eq!(cdx, vec!["YOHAKU_MODEL_PROTOCOL=codex", "OPENAI_MODEL=cdx-m1", "YOHAKU_REASONING_EFFORT=high"]);

    let or_def = build_profile_env_lines("openrouter", Some("vendor/m1"), Some("sk-or"), None, None).unwrap();
    assert_eq!(or_def, vec!["YOHAKU_MODEL_PROTOCOL=openai_compat", &format!("OPENAI_BASE_URL={OPENROUTER_URL}"), "OPENAI_API_KEY=sk-or", "OPENAI_MODEL=vendor/m1"]);
    let or_custom = build_profile_env_lines("openrouter", Some("vendor/m1"), Some("sk-or"), Some("https://or-proxy.example/v1"), Some("default")).unwrap();
    assert!(or_custom.contains(&"OPENAI_BASE_URL=https://or-proxy.example/v1".to_owned()) && !or_custom.iter().any(|l| l.starts_with("YOHAKU_REASONING_EFFORT=")));

    let oll = build_profile_env_lines("ollama", Some("local-m1"), None, None, Some("   ")).unwrap();
    assert_eq!(oll, vec!["YOHAKU_MODEL_PROTOCOL=openai_compat", &format!("OPENAI_BASE_URL={OLLAMA_URL}"), "OPENAI_MODEL=local-m1"]);

    let compat = build_profile_env_lines("openai_compat", Some("compat-m1"), Some("sk-c"), Some("http://127.0.0.1:8080/v1"), Some("low")).unwrap();
    assert_eq!(compat, vec!["YOHAKU_MODEL_PROTOCOL=openai_compat", "OPENAI_BASE_URL=http://127.0.0.1:8080/v1", "OPENAI_API_KEY=sk-c", "OPENAI_MODEL=compat-m1", "YOHAKU_REASONING_EFFORT=low"]);
    assert!(build_profile_env_lines("compat", Some("m"), None, Some("http://127.0.0.1:8080/v1"), None).is_ok());
    assert!(build_profile_env_lines("local", Some("m"), None, Some("http://127.0.0.1:8080/v1"), None).is_ok());

    // Error cases: missing base URL, unsupported protocol, and embedded \r/\n injection in any field.
    for proto in ["openai_compat", "compat", "local"] { assert!(build_profile_env_lines(proto, Some("m"), None, None, None).is_err(), "missing URL should fail for {proto}"); }
    assert!(build_profile_env_lines("unknown_proto", Some("m"), Some("k"), None, None).is_err());
    for (m, k, u, e) in [
        (Some("m\nBAD=1"), Some("k"), None, None),
        (Some("m\rBAD=1"), Some("k"), None, None),
        (Some("m"), Some("k\nBAD=1"), None, None),
        (Some("m"), Some("k\rBAD=1"), None, None),
        (Some("m"), Some("k"), Some("https://a.example\nBAD=1"), None),
        (Some("m"), Some("k"), Some("https://a.example\rBAD=1"), None),
        (Some("m"), Some("k"), None, Some("low\nBAD=1")),
        (Some("m"), Some("k"), None, Some("low\rBAD=1")),
    ] {
        assert!(build_profile_env_lines("openai", m, k, u, e).is_err(), "newline injection must fail: ({m:?}, {k:?}, {u:?}, {e:?})");
    }

    // Roundtrip resolution across all 7 protocols + Unix 0600 permissions on saved profile files.
    let dir = TempDir::new("yh-proto-rt");
    let base = ProviderConfig::from_lookup(|k| match k { "OPENAI_API_KEY" => Some("sk-base".into()), "OPENAI_MODEL" => Some("base-m".into()), _ => None }).unwrap();
    for (name, lines, exp_proto, exp_model) in [
        ("p-oai", oai, Protocol::OpenAiResponses, "test-m1"),
        ("p-ant", ant, Protocol::Anthropic, "ant-m1"),
        ("p-gem", gem, Protocol::OpenAiCompat, "gem-m1"),
        ("p-cdx", cdx, Protocol::OpenAiResponses, "cdx-m1"),
        ("p-or", or_def, Protocol::OpenAiCompat, "vendor/m1"),
        ("p-oll", oll, Protocol::OpenAiCompat, "local-m1"),
        ("p-cmp", compat, Protocol::OpenAiCompat, "compat-m1"),
    ] {
        let path = save_provider_profile(&dir, name, &lines).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600, "{name} must be 0600");
        }
        let cfg = base.resolve_override_in(name, &dir, |_| None).unwrap();
        assert_eq!((cfg.protocol, cfg.model.as_str()), (exp_proto, exp_model), "{name}");
    }
}

#[test]
fn rejects_bare_and_trailing_at_and_normalizes_spaced_at_effort() {
    use super::profiles::{
        build_profile_env_lines, normalize_model_switch_in, save_provider_profile, split_model_spec,
        switch_model_override,
    };

    let dir = TempDir::new("yh-bare-at");
    save_provider_profile(&dir, "prof-a", &build_profile_env_lines("anthropic", Some("alt-m1"), Some("sk-a"), None, Some("low")).unwrap()).unwrap();
    let base = ProviderConfig::from_lookup(|k| match k { "OPENAI_API_KEY" => Some("sk-base".into()), "OPENAI_MODEL" => Some("base-m1".into()), _ => None }).unwrap();

    for bad in ["", "   ", "@", "fast@", "prof-a:alt-m1@", "prof-a@"] {
        assert!(split_model_spec(bad).is_err(), "split_model_spec must reject {bad:?}");
    }

    let mut empty_ov = None;
    for bad in ["@", "fast@", "prof-a:alt-m1@", "fast @", "default:"] {
        assert!(switch_model_override(&base, &mut empty_ov, bad, &dir, |_| None).is_err(), "empty state must reject {bad:?}");
        assert!(empty_ov.is_none());
    }

    let mut active_ov = Some("prof-a:alt-m1@low".to_owned());
    for bad in ["@", "fast@", "prof-a:alt-m1@", "fast @", "default:"] {
        assert!(switch_model_override(&base, &mut active_ov, bad, &dir, |_| None).is_err(), "active state must reject {bad:?}");
        assert_eq!(active_ov.as_deref(), Some("prof-a:alt-m1@low"), "active override mutated on {bad:?}");
    }

    // Spaced @effort syntax normalizes cleanly both with and without an active profile.
    assert_eq!(normalize_model_switch_in(None, "fast @high", &dir), "fast@high");
    assert_eq!(normalize_model_switch_in(Some("prof-a"), "alt-m2 @high", &dir), "prof-a:alt-m2@high");
    assert_eq!(normalize_model_switch_in(Some("prof-a:alt-m1@low"), "prof-a @max", &dir), "prof-a@max");
    let cfg = switch_model_override(&base, &mut active_ov, "alt-m2 @high", &dir, |_| None).unwrap().unwrap();
    assert_eq!((cfg.protocol, cfg.model.as_str(), cfg.effort.as_deref(), active_ov.as_deref()), (Protocol::Anthropic, "alt-m2", Some("high"), Some("prof-a:alt-m2@high")));
}

#[test]
fn validates_profile_urls_efforts_and_dir_permissions() {
    use super::profiles::{build_profile_env_lines, save_provider_profile};

    for bad_url in ["not-a-url", "http://", "https://", "ftp://example.com/v1"] {
        assert!(build_profile_env_lines("openai_compat", Some("m"), None, Some(bad_url), None).is_err(), "bad URL accepted: {bad_url:?}");
    }
    assert!(build_profile_env_lines("openai_compat", Some("m"), None, Some("http://127.0.0.1:8080/v1"), None).is_ok());
    assert!(build_profile_env_lines("openai_compat", Some("m"), None, Some("https://api.example.com/v1"), None).is_ok());

    for (raw, expected) in [
        ("NONE", "none"), ("Minimal", "minimal"), ("LOW", "low"), ("Medium", "medium"),
        ("HIGH", "high"), ("XHigh", "xhigh"), ("MAX", "max"),
    ] {
        let lines = build_profile_env_lines("openai", Some("m"), Some("k"), None, Some(raw)).unwrap();
        assert!(lines.contains(&format!("YOHAKU_REASONING_EFFORT={expected}")), "{raw} -> {lines:?}");
    }
    for bad_eff in ["turbo", "ultra", "very_high"] {
        assert!(build_profile_env_lines("openai", Some("m"), Some("k"), None, Some(bad_eff)).is_err(), "bad effort accepted: {bad_eff:?}");
    }

    let root = TempDir::new("yh-dir-perm");
    let prov_dir = root.join("providers");
    let path = save_provider_profile(&prov_dir, "secure", &build_profile_env_lines("ollama", Some("local-m1"), None, None, None).unwrap()).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(&prov_dir).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    }
}

#[test]
fn handles_corrupt_malformed_and_fallback_profile_files() {
    use super::profiles::{list_provider_profiles_in, summarize_provider_profiles};

    let dir = TempDir::new("yh-corrupt-prof");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("empty.env"), "").unwrap();
    fs::write(dir.join("badproto.env"), "YOHAKU_MODEL_PROTOCOL=bogus\nOPENAI_MODEL=m1\n").unwrap();
    fs::write(dir.join("commented.env"), "# leading comment\n\nYOHAKU_MODEL_PROTOCOL = openai_compat\nOPENAI_BASE_URL='http://127.0.0.1:8080/v1'\nOPENAI_MODEL=\"alt-m1\"\n").unwrap();
    fs::write(dir.join("needkey.env"), "YOHAKU_MODEL_PROTOCOL=anthropic_compat\nANTHROPIC_MODEL=alt-ant\n").unwrap();
    fs::write(dir.join("notes.txt"), "ignored").unwrap();
    fs::create_dir_all(dir.join("subdir.env")).unwrap();

    let base = ProviderConfig::from_lookup(|k| match k { "OPENAI_API_KEY" => Some("sk-base".into()), "OPENAI_MODEL" => Some("base-m1".into()), _ => None }).unwrap();
    assert!(base.resolve_override_in("empty", &dir, |_| None).is_err());
    assert!(base.resolve_override_in("badproto", &dir, |_| None).is_err());

    let commented = base.resolve_override_in("commented", &dir, |_| None).unwrap();
    assert_eq!((commented.protocol, commented.model.as_str(), commented.url.as_str()), (Protocol::OpenAiCompat, "alt-m1", "http://127.0.0.1:8080/v1/chat/completions"));

    assert!(base.resolve_override_in("needkey", &dir, |_| None).is_err());
    let inherited = base.resolve_override_in("needkey", &dir, |k| (k == "ANTHROPIC_API_KEY").then(|| "sk-env-ant".into())).unwrap();
    assert_eq!((inherited.protocol, inherited.model.as_str(), inherited.api_key.as_str()), (Protocol::Anthropic, "alt-ant", "sk-env-ant"));

    let listed = list_provider_profiles_in(&dir);
    assert_eq!(listed, vec!["badproto", "commented", "empty", "needkey"]);
    assert!(!listed.iter().any(|n| n == "notes" || n == "subdir"));
    let summarized = summarize_provider_profiles(&dir);
    assert_eq!(summarized.len(), 4);
}

#[test]
fn rejects_unsupported_urls_on_fixed_protocols_and_validates_runtime_effort() {
    use super::profiles::{
        build_profile_env_lines, save_provider_profile, split_model_spec, switch_model_override,
    };

    // --url rejected on fixed-endpoint protocols (gemini, codex), case-insensitively.
    for proto in ["gemini", "GEMINI", "codex", "Codex"] {
        let err = format!("{:#}", build_profile_env_lines(proto, Some("m1"), Some("k"), Some("https://proxy.example/v1"), None).unwrap_err());
        assert!(err.contains("--url is not supported"), "{proto} -> {err}");
    }

    // Tighter URL host validation rejects slash-only or whitespace-containing URLs.
    for bad_url in ["http:///path", "https:///", "https://bad host", "http://a\tb"] {
        assert!(build_profile_env_lines("openai_compat", Some("m1"), None, Some(bad_url), None).is_err(), "bad URL accepted: {bad_url:?}");
    }

    // Runtime effort validation rejects bogus values without mutating current override, and normalizes case + default.
    let dir = TempDir::new("yh-rt-eff");
    save_provider_profile(&dir, "prof-a", &build_profile_env_lines("anthropic", Some("alt-m1"), Some("sk-a"), None, Some("medium")).unwrap()).unwrap();
    let base = ProviderConfig::from_lookup(|k| match k { "OPENAI_API_KEY" => Some("sk-base".into()), "OPENAI_MODEL" => Some("base-m1".into()), _ => None }).unwrap();

    for bad in ["@bogus", "fast@turbo", "prof-a@nope"] {
        assert!(split_model_spec(bad).is_err(), "split_model_spec accepted {bad:?}");
    }
    let mut ov = Some("prof-a:alt-m1@low".to_owned());
    for bad in ["@bogus", "fast@turbo", "prof-a@nope", "prof-a @turbo"] {
        assert!(switch_model_override(&base, &mut ov, bad, &dir, |_| None).is_err(), "switch accepted {bad:?}");
        assert_eq!(ov.as_deref(), Some("prof-a:alt-m1@low"), "override mutated on {bad:?}");
    }

    assert_eq!(split_model_spec("fast@HIGH").unwrap(), ("fast", Some("high")));
    assert_eq!(split_model_spec("fast@DEFAULT").unwrap(), ("fast", Some("default")));

    let mut plain = None;
    let c_hi = switch_model_override(&base, &mut plain, "fast@HIGH", &dir, |_| None).unwrap().unwrap();
    assert_eq!((c_hi.model.as_str(), c_hi.effort.as_deref()), ("fast", Some("high")));
    let c_def = switch_model_override(&base, &mut plain, "fast@DEFAULT", &dir, |_| None).unwrap().unwrap();
    assert_eq!((c_def.model.as_str(), c_def.effort), ("fast", None));
    let c_pdef = switch_model_override(&base, &mut plain, "prof-a@DEFAULT", &dir, |_| None).unwrap().unwrap();
    assert_eq!((c_pdef.protocol, c_pdef.model.as_str(), c_pdef.effort), (Protocol::Anthropic, "alt-m1", None));
}

#[test]
fn anthropic_thinking_wire_maps_effort_to_budget_and_max_tokens() {
    use super::ModelClient;
    use crate::test_util::spawn_mock_http;
    use std::sync::{Arc, Mutex};

    let seen = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let seen2 = seen.clone();
    let url = spawn_mock_http(move |_, req| {
        seen2.lock().unwrap().push(req);
        (200, json!({"content": [{"type": "text", "text": "ok"}], "stop_reason": "end_turn", "usage": {"input_tokens": 10, "output_tokens": 2}}))
    });
    let base_max = max_output_tokens().unwrap_or(8192);

    for (effort, exp_budget, min_max_tokens) in [
        (Some("minimal"), Some(1024u64), 8192u64),
        (Some("low"), Some(2048), 8192),
        (Some("medium"), Some(8192), 12288),
        (Some("high"), Some(16384), 20480),
        (Some("xhigh"), Some(32768), 36864),
        (Some("max"), Some(32768), 36864),
        (Some("none"), None, base_max),
        (None, None, base_max),
    ] {
        let cfg = ProviderConfig { protocol: Protocol::Anthropic, url: url.clone(), api_key: "sk-ant-test".into(), model: "test-ant".into(), effort: effort.map(str::to_owned), context_window: None, pricing: Default::default(), agy_skip_permissions: false };
        ModelClient::new(cfg).unwrap().complete_with_workspace("s-think", "sys", &[json!({"role": "user", "content": "hi"})], None).unwrap();
        let req = seen.lock().unwrap().last().cloned().unwrap();
        match exp_budget {
            Some(b) => {
                assert_eq!(req["thinking"], json!({"type": "enabled", "budget_tokens": b}), "effort={effort:?}");
                assert!(req["max_tokens"].as_u64().unwrap_or(0) >= min_max_tokens, "effort={effort:?} max_tokens={}", req["max_tokens"]);
            }
            None => {
                assert!(req.get("thinking").is_none(), "effort={effort:?} must omit thinking: {req}");
                assert_eq!(req["max_tokens"].as_u64(), Some(base_max), "effort={effort:?}");
            }
        }
    }
}

#[test]
fn enforces_nul_hygiene_from_lookup_effort_validation_and_canonical_override_casing() {
    use super::profiles::{build_profile_env_lines, save_provider_profile, switch_model_override};

    // NUL byte injection rejected across all 4 fields; secret API keys are never echoed in error strings.
    let secret = "sk-top-secret-never-echo-99";
    for (m, k, u, e) in [
        (Some("m\0evil"), Some("sk-ok"), None, None),
        (Some("m"), Some("sk-top-secret-never-echo-99\0tail"), None, None),
        (Some("m"), Some("sk-top-secret-never-echo-99\nBAD=1"), None, None),
        (Some("m"), Some("sk-top-secret-never-echo-99\rBAD=1"), None, None),
        (Some("m"), Some("sk-ok"), Some("https://api.example/v1\0"), None),
        (Some("m"), Some("sk-ok"), None, Some("low\0")),
    ] {
        let err = format!("{:#}", build_profile_env_lines("openai", m, k, u, e).unwrap_err());
        assert!(!err.contains(secret), "secret leaked in error: {err}");
    }

    // ProviderConfig::from_lookup validates and normalizes YOHAKU_REASONING_EFFORT.
    let lookup_with_eff = |eff: &'static str| {
        ProviderConfig::from_lookup(move |k| match k {
            "OPENAI_API_KEY" => Some("sk-t".into()),
            "OPENAI_MODEL" => Some("test-m1".into()),
            "YOHAKU_REASONING_EFFORT" => Some(eff.into()),
            _ => None,
        })
    };
    assert!(lookup_with_eff("turbo").is_err());
    assert_eq!(lookup_with_eff("HIGH").unwrap().effort.as_deref(), Some("high"));
    assert_eq!(lookup_with_eff("DEFAULT").unwrap().effort, None);

    // Canonical override casing: effort lowercased while preserving model ID casing.
    let dir = TempDir::new("yh-canon-case");
    save_provider_profile(&dir, "prof-a", &build_profile_env_lines("anthropic", Some("alt-m1"), Some("sk-a"), None, Some("low")).unwrap()).unwrap();
    let base = ProviderConfig::from_lookup(|k| match k { "OPENAI_API_KEY" => Some("sk-base".into()), "OPENAI_MODEL" => Some("base-m1".into()), _ => None }).unwrap();

    let mut ov = None;
    let c1 = switch_model_override(&base, &mut ov, "prof-a@HIGH", &dir, |_| None).unwrap().unwrap();
    assert_eq!((ov.as_deref(), c1.effort.as_deref()), (Some("prof-a@high"), Some("high")));
    let c2 = switch_model_override(&base, &mut ov, "@DEFAULT", &dir, |_| None).unwrap().unwrap();
    assert_eq!((ov.as_deref(), c2.effort), (Some("prof-a@default"), None));
    let c3 = switch_model_override(&base, &mut ov, "default:MixedCaseModel@LOW", &dir, |_| None).unwrap().unwrap();
    assert_eq!((ov.as_deref(), c3.model.as_str(), c3.effort.as_deref()), (Some("MixedCaseModel@low"), "MixedCaseModel", Some("low")));
    let c4 = switch_model_override(&base, &mut ov, "MixedCaseModel @XHIGH", &dir, |_| None).unwrap().unwrap();
    assert_eq!((ov.as_deref(), c4.model.as_str(), c4.effort.as_deref()), (Some("MixedCaseModel@xhigh"), "MixedCaseModel", Some("xhigh")));
}

#[test]
fn default_effort_shorthand_breaks_out_of_active_profile_and_rejects_invalid() {
    use super::profiles::{build_profile_env_lines, save_provider_profile, switch_model_override};

    let dir = TempDir::new("yh-def-eff");
    save_provider_profile(&dir, "alt", &build_profile_env_lines("anthropic", Some("alt-m1"), Some("sk-a"), None, Some("low")).unwrap()).unwrap();
    let base = ProviderConfig::from_lookup(|k| match k { "OPENAI_API_KEY" => Some("sk-base".into()), "OPENAI_MODEL" => Some("base-m1".into()), _ => None }).unwrap();

    for cmd in ["default high", "default @high", "DEFAULT@HIGH"] {
        let mut ov = Some("alt:alt-m1@low".to_owned());
        let cfg = switch_model_override(&base, &mut ov, cmd, &dir, |_| None).unwrap().unwrap();
        assert_eq!((ov.as_deref(), cfg.protocol, cfg.model.as_str(), cfg.effort.as_deref()), (Some("@high"), Protocol::OpenAiResponses, "base-m1", Some("high")), "{cmd}");
    }
    for reset_cmd in ["default default", "default @default"] {
        let mut ov = Some("alt:alt-m1@low".to_owned());
        assert!(switch_model_override(&base, &mut ov, reset_cmd, &dir, |_| None).unwrap().is_none(), "{reset_cmd}");
        assert!(ov.is_none(), "{reset_cmd}");
    }
    for bad in ["default @bogus", "default @"] {
        let mut ov = Some("alt:alt-m1@low".to_owned());
        assert!(switch_model_override(&base, &mut ov, bad, &dir, |_| None).is_err(), "{bad}");
        assert_eq!(ov.as_deref(), Some("alt:alt-m1@low"), "{bad}");
    }
}

#[test]
fn retries_without_effort_on_reasoning_error_only_when_history_has_no_reasoning() {
    use super::ModelClient;
    use crate::test_util::spawn_mock_http;
    use std::sync::{Arc, Mutex};

    // 1. Anthropic: 400 thinking error retries without `thinking` and succeeds.
    let anth_reqs = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let ar = anth_reqs.clone();
    let anth_url = spawn_mock_http(move |step, req| {
        ar.lock().unwrap().push(req);
        if step == 0 { (400, json!({"error": {"message": "thinking is not enabled for this model"}})) }
        else { (200, json!({"content": [{"type": "text", "text": "ANTH_OK"}], "stop_reason": "end_turn", "usage": {"input_tokens": 10, "output_tokens": 2}})) }
    });
    let anth_cfg = ProviderConfig { protocol: Protocol::Anthropic, url: anth_url, api_key: "sk-a".into(), model: "test-ant".into(), effort: Some("high".into()), context_window: None, pricing: Default::default(), agy_skip_permissions: false };
    let r_anth = ModelClient::new(anth_cfg).unwrap().complete_with_cache("s-anth", "sys", &[json!({"role": "user", "content": "hi"})], None, None).unwrap();
    assert_eq!(r_anth.text, "ANTH_OK");
    let areqs = anth_reqs.lock().unwrap();
    assert_eq!(areqs.len(), 2);
    assert!(areqs[0].get("thinking").is_some() && areqs[1].get("thinking").is_none());

    // 2. OpenAI-compat: 400 reasoning_effort error retries without `reasoning_effort` and succeeds.
    let cmp_reqs = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let cr = cmp_reqs.clone();
    let cmp_url = spawn_mock_http(move |step, req| {
        cr.lock().unwrap().push(req);
        if step == 0 { (400, json!({"error": {"message": "Unrecognized request argument: reasoning_effort"}})) }
        else { (200, json!({"choices": [{"message": {"role": "assistant", "content": "COMPAT_OK"}}], "usage": {"prompt_tokens": 10, "completion_tokens": 2}})) }
    });
    let cmp_cfg = ProviderConfig { protocol: Protocol::OpenAiCompat, url: cmp_url, api_key: "sk-c".into(), model: "test-cmp".into(), effort: Some("high".into()), context_window: None, pricing: Default::default(), agy_skip_permissions: false };
    let r_cmp = ModelClient::new(cmp_cfg).unwrap().complete_with_cache("s-cmp", "sys", &[json!({"role": "user", "content": "hi"})], None, None).unwrap();
    assert_eq!(r_cmp.text, "COMPAT_OK");
    let creqs = cmp_reqs.lock().unwrap();
    assert_eq!(creqs.len(), 2);
    assert_eq!(creqs[0]["reasoning_effort"], "high");
    assert!(creqs[1].get("reasoning_effort").is_none());

    // 3. History already containing prior `reasoning` items must NOT double-retry; return error immediately.
    let prior_hits = Arc::new(Mutex::new(0usize));
    let ph = prior_hits.clone();
    let prior_url = spawn_mock_http(move |_, _| {
        *ph.lock().unwrap() += 1;
        (400, json!({"error": {"message": "invalid thinking signature in history"}}))
    });
    let prior_cfg = ProviderConfig { protocol: Protocol::Anthropic, url: prior_url, api_key: "sk-a".into(), model: "test-ant".into(), effort: Some("high".into()), context_window: None, pricing: Default::default(), agy_skip_permissions: false };
    let hist_with_reasoning = [
        json!({"role": "user", "content": "step 1"}),
        json!({"role": "assistant", "content": "done", "reasoning": [{"type": "thinking", "thinking": "prior", "signature": "sig_1"}]}),
        json!({"role": "user", "content": "step 2"}),
    ];
    assert!(ModelClient::new(prior_cfg).unwrap().complete_with_cache("s-prior", "sys", &hist_with_reasoning, None, None).is_err());
    assert_eq!(*prior_hits.lock().unwrap(), 1);
}

#[test]
fn isolates_gemini_api_key_and_fails_fast_on_keyless_openai_compat() {
    // Keyless openai_compat targeting default api.openai.com fails fast even when GEMINI_API_KEY is set.
    let err = format!("{:#}", ProviderConfig::from_lookup(|k| match k {
        "YOHAKU_MODEL_PROTOCOL" => Some("openai_compat".into()),
        "OPENAI_MODEL" => Some("test-m1".into()),
        "GEMINI_API_KEY" => Some("sk-gem-secret".into()),
        _ => None,
    }).unwrap_err());
    assert!(err.contains("Set OPENAI_API_KEY"), "unexpected err: {err}");

    // Custom local OPENAI_BASE_URL never inherits GEMINI_API_KEY.
    let local = ProviderConfig::from_lookup(|k| match k {
        "YOHAKU_MODEL_PROTOCOL" => Some("openai_compat".into()),
        "OPENAI_BASE_URL" => Some("http://127.0.0.1:11434/v1".into()),
        "OPENAI_MODEL" => Some("local-m1".into()),
        "GEMINI_API_KEY" => Some("sk-gem-secret".into()),
        _ => None,
    }).unwrap();
    assert!(local.api_key.is_empty(), "GEMINI_API_KEY leaked to local endpoint: {}", local.api_key);

    // Google OpenAI-compat endpoint still receives GEMINI_API_KEY.
    let google = ProviderConfig::from_lookup(|k| match k {
        "YOHAKU_MODEL_PROTOCOL" => Some("openai_compat".into()),
        "OPENAI_BASE_URL" => Some("https://generativelanguage.googleapis.com/v1beta/openai".into()),
        "GEMINI_MODEL" => Some("gem-m1".into()),
        "GEMINI_API_KEY" => Some("sk-gem-secret".into()),
        _ => None,
    }).unwrap();
    assert_eq!(google.api_key, "sk-gem-secret");
}

#[test]
fn surfaces_corrupt_empty_bad_protocol_and_invalid_effort_profiles() {
    use super::profiles::summarize_provider_profiles;

    let dir = TempDir::new("yh-prof-diag");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("corrupt_utf8.env"), [0xffu8, 0xfe]).unwrap();
    fs::write(dir.join("empty.env"), "").unwrap();
    fs::write(dir.join("bad_proto.env"), "YOHAKU_MODEL_PROTOCOL=bogus\nOPENAI_API_KEY=sk-secret-never-leak\n").unwrap();
    fs::write(dir.join("bad_effort.env"), "YOHAKU_MODEL_PROTOCOL=openai_responses\nOPENAI_API_KEY=sk-secret-never-leak\nOPENAI_MODEL=m1\nYOHAKU_REASONING_EFFORT=turbo\n").unwrap();
    fs::write(dir.join("nourl_compat.env"), "YOHAKU_MODEL_PROTOCOL=openai_compat\nOPENAI_MODEL=m1\n").unwrap();

    let summary: std::collections::BTreeMap<String, String> = summarize_provider_profiles(&dir).into_iter().collect();
    assert_eq!(summary.len(), 5);
    for name in ["corrupt_utf8", "empty", "bad_proto", "bad_effort", "nourl_compat"] {
        let desc = summary.get(name).unwrap_or_else(|| panic!("missing {name}"));
        assert!(desc.contains("error:"), "{name} -> {desc}");
        assert!(!desc.contains("sk-secret-never-leak"), "key leaked in {name}: {desc}");
    }
    assert_eq!(summary.get("nourl_compat").map(String::as_str), Some("error: missing OPENAI_BASE_URL"));

    let base = ProviderConfig::from_lookup(|k| match k { "OPENAI_API_KEY" => Some("sk-base".into()), "OPENAI_MODEL" => Some("base-m1".into()), _ => None }).unwrap();
    let err = format!("{:#}", base.resolve_override_in("corrupt_utf8", &dir, |_| None).unwrap_err());
    assert!(err.contains("corrupt_utf8"), "error must name profile: {err}");
}

#[test]
fn url_host_matching_blocks_path_spoofing_and_handles_case_insensitivity() {
    use super::profiles::is_codex_url;

    // Path-spoofed Google URL must NOT receive GEMINI_API_KEY.
    let spoof_gem = ProviderConfig::from_lookup(|k| match k {
        "YOHAKU_MODEL_PROTOCOL" => Some("openai_compat".into()),
        "OPENAI_BASE_URL" => Some("https://evil.example/generativelanguage.googleapis.com/v1".into()),
        "OPENAI_MODEL" => Some("test-m1".into()),
        "GEMINI_API_KEY" => Some("sk-gem-secret".into()),
        _ => None,
    }).unwrap();
    assert!(spoof_gem.api_key.is_empty(), "GEMINI_API_KEY leaked to spoofed URL");

    // Codex URL matching rejects path-spoofed hosts and matches host case-insensitively.
    assert!(!is_codex_url("https://evil.example/chatgpt.com/backend-api/codex/responses"));
    assert!(!is_codex_url("https://chatgpt.com/other/path"));
    assert!(is_codex_url("https://CHATGPT.COM/backend-api/codex/responses"));

    // Path-spoofed OpenAI / Anthropic URLs do not trigger official-host key requirement; uppercase official hosts DO.
    assert!(ProviderConfig::from_lookup(|k| match k {
        "YOHAKU_MODEL_PROTOCOL" => Some("openai_responses".into()),
        "OPENAI_BASE_URL" => Some("https://evil.example/api.openai.com/v1".into()),
        "OPENAI_MODEL" => Some("m1".into()),
        _ => None,
    }).is_ok());
    assert!(ProviderConfig::from_lookup(|k| match k {
        "YOHAKU_MODEL_PROTOCOL" => Some("openai_compat".into()),
        "OPENAI_BASE_URL" => Some("https://evil.example/api.openai.com/v1".into()),
        "OPENAI_MODEL" => Some("m1".into()),
        _ => None,
    }).is_ok());
    assert!(ProviderConfig::from_lookup(|k| match k {
        "YOHAKU_MODEL_PROTOCOL" => Some("anthropic_compat".into()),
        "ANTHROPIC_BASE_URL" => Some("https://evil.example/api.anthropic.com/v1".into()),
        "ANTHROPIC_MODEL" => Some("m1".into()),
        _ => None,
    }).is_ok());

    assert!(ProviderConfig::from_lookup(|k| match k {
        "YOHAKU_MODEL_PROTOCOL" => Some("openai_responses".into()),
        "OPENAI_BASE_URL" => Some("https://API.OPENAI.COM/v1".into()),
        "OPENAI_MODEL" => Some("m1".into()),
        _ => None,
    }).is_err());
    assert!(ProviderConfig::from_lookup(|k| match k {
        "YOHAKU_MODEL_PROTOCOL" => Some("openai_compat".into()),
        "OPENAI_BASE_URL" => Some("https://API.OPENAI.COM/v1".into()),
        "OPENAI_MODEL" => Some("m1".into()),
        _ => None,
    }).is_err());
    assert!(ProviderConfig::from_lookup(|k| match k {
        "YOHAKU_MODEL_PROTOCOL" => Some("anthropic_compat".into()),
        "ANTHROPIC_BASE_URL" => Some("https://API.ANTHROPIC.COM/v1".into()),
        "ANTHROPIC_MODEL" => Some("m1".into()),
        _ => None,
    }).is_err());

    // Custom/local profile URLs must NEVER inherit OPENAI_API_KEY/ANTHROPIC_API_KEY from host env, while official-host profiles still inherit.
    let dir = TempDir::new("yh-key-fb");
    super::profiles::save_provider_profile(&dir, "local", &super::profiles::build_profile_env_lines("ollama", Some("loc-m1"), None, None, None).unwrap()).unwrap();
    super::profiles::save_provider_profile(&dir, "oai", &super::profiles::build_profile_env_lines("openai", Some("oai-m1"), None, None, None).unwrap()).unwrap();
    let host_env = |k: &str| match k { "OPENAI_API_KEY" => Some("sk-host-secret".into()), "ANTHROPIC_API_KEY" => Some("sk-ant-host".into()), _ => None };
    let loc = ProviderConfig::from_lookup_with_override(host_env, &dir, Some("local")).unwrap();
    assert!(loc.api_key.is_empty(), "host OPENAI_API_KEY leaked into local profile: {}", loc.api_key);
    let oai = ProviderConfig::from_lookup_with_override(host_env, &dir, Some("oai")).unwrap();
    assert_eq!(oai.api_key, "sk-host-secret");
}

#[test]
fn hardens_profile_names_and_handles_dangling_and_valid_symlinks() {
    use super::profiles::{
        list_provider_profiles_in, remove_provider_profile, save_provider_profile,
        summarize_provider_profiles, validate_profile_name,
    };

    let len64 = "a".repeat(64);
    let len65 = "a".repeat(65);
    for bad in ["", "--help", "-weird", "_hidden", &len65] {
        assert!(validate_profile_name(bad).is_err(), "must reject {bad:?}");
    }
    assert_eq!(validate_profile_name(&len64).unwrap(), len64.as_str());
    assert_eq!(validate_profile_name("a1_b-2").unwrap(), "a1_b-2");

    let dir = TempDir::new("yh-name-sym");
    let pdir = dir.join("providers");
    assert!(save_provider_profile(&pdir, &len65, &["YOHAKU_MODEL_PROTOCOL=codex".into()]).is_err());
    assert!(save_provider_profile(&pdir, &len64, &["YOHAKU_MODEL_PROTOCOL=codex".into(), "OPENAI_MODEL=m1".into()]).is_ok());

    #[cfg(unix)]
    {
        use super::profiles::switch_model_override;
        use std::os::unix::fs::symlink;
        let ext_file = dir.join("external.env");
        let ext_dir = dir.join("subdir");
        fs::write(&ext_file, "YOHAKU_MODEL_PROTOCOL=codex\nOPENAI_MODEL=linked-m1\n").unwrap();
        fs::create_dir_all(&ext_dir).unwrap();
        symlink("/nonexistent/yohaku/target", pdir.join("dangling.env")).unwrap();
        symlink(&ext_file, pdir.join("linkok.env")).unwrap();
        symlink(&ext_dir, pdir.join("dirlink.env")).unwrap();

        let listed = list_provider_profiles_in(&pdir);
        assert!(listed.iter().any(|n| n == "dangling") && listed.iter().any(|n| n == "linkok"));
        assert!(!listed.iter().any(|n| n == "dirlink"), "directory symlink must be ignored");

        let summary: std::collections::BTreeMap<String, String> = summarize_provider_profiles(&pdir).into_iter().collect();
        assert_eq!(summary.get("dangling").map(String::as_str), Some("error: broken symlink / unreadable"));
        assert!(summary.get("linkok").is_some_and(|d| d.contains("codex") && d.contains("linked-m1")));

        // Dangling symlink must fail fast with "broken symlink" rather than falling back to a bare model ID on base.
        let base = ProviderConfig::from_lookup(|k| match k { "OPENAI_API_KEY" => Some("sk-base".into()), "OPENAI_MODEL" => Some("base-m1".into()), _ => None }).unwrap();
        let e_res = format!("{:#}", base.resolve_override_in("dangling", &pdir, |_| None).unwrap_err());
        assert!(e_res.contains("broken symlink"), "unexpected resolve error: {e_res}");
        let mut ov = Some("linkok".to_owned());
        let e_sw = format!("{:#}", switch_model_override(&base, &mut ov, "dangling", &pdir, |_| None).unwrap_err());
        assert!(e_sw.contains("broken symlink"), "unexpected switch error: {e_sw}");
        assert_eq!(ov.as_deref(), Some("linkok"), "failed switch on dangling symlink from active profile must preserve override");

        assert!(remove_provider_profile(&pdir, "dangling").unwrap());
        assert!(!list_provider_profiles_in(&pdir).iter().any(|n| n == "dangling"));
    }
}

#[test]
fn image_detection_requires_valid_magic_bytes_and_rejects_empty_files() {
    assert_eq!(detect_image_mime_ext(&[], "empty.png", "image/png"), None);
    assert_eq!(detect_image_mime_ext(b"<html>404</html>", "fake.png", "image/png"), None);
    assert_eq!(detect_image_mime_ext(b"not-a-jpg", "fake.jpg", "image/jpeg"), None);
    assert_eq!(encode_image_bytes(&[], "zero.png", ""), None);
    assert_eq!(detect_image_mime_ext(&[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a], "x.bin", ""), Some(("image/png", "png")));
    assert_eq!(detect_image_mime_ext(&[0xff, 0xd8, 0xff, 0xe0], "x.bin", ""), Some(("image/jpeg", "jpg")));
    assert_eq!(detect_image_mime_ext(b"GIF89a...", "x.bin", ""), Some(("image/gif", "gif")));
    assert_eq!(detect_image_mime_ext(b"RIFF\x00\x00\x00\x00WEBP", "x.bin", ""), Some(("image/webp", "webp")));
}

#[test]
fn anthropic_accounts_for_cache_creation_input_tokens_and_write_pricing() {
    use super::ModelClient;
    use crate::{session::{Meter, Pricing}, test_util::spawn_mock_http};

    let url = spawn_mock_http(|_, _| {
        (200, json!({
            "content": [{"type": "text", "text": "CACHED_OK"}],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 1_000, "cache_creation_input_tokens": 40_000, "cache_read_input_tokens": 60_000, "output_tokens": 500}
        }))
    });
    let pricing = Pricing { input_per_m: Some(3.0), cache_write_per_m: Some(3.75), cached_per_m: Some(0.30), output_per_m: Some(15.0), long_ctx_threshold: Some(200_000), long_ctx_mult: Some(2.0) };
    let cfg = ProviderConfig { protocol: Protocol::Anthropic, url, api_key: "sk-ant".into(), model: "claude-test".into(), effort: None, context_window: None, pricing: pricing.clone(), agy_skip_permissions: false };
    let reply = ModelClient::new(cfg).unwrap().complete_with_workspace("s-cw", "sys", &[json!({"role": "user", "content": "hi"})], None).unwrap();
    assert_eq!(reply.usage.input_tokens, 101_000);
    assert_eq!(reply.usage.cache_creation_tokens, 40_000);
    assert_eq!(reply.usage.cached_tokens, 60_000);
    assert!((pricing.asymmetry_alpha(true) - 12.5).abs() < 1e-9);

    let mut m = Meter::default();
    m.record_model_call_for_protocol(reply.usage.input_tokens, reply.usage.cache_creation_tokens, reply.usage.cached_tokens, reply.usage.output_tokens, 100, Some(&pricing), true);
    // Expected: (1000*3.0 + 40000*3.75 + 60000*0.30 + 500*15.0) / 1e6 = 0.1785
    assert!((m.estimated_cost_usd - 0.1785).abs() < 1e-9, "got {}", m.estimated_cost_usd);
    assert_eq!(m.cache_write_tokens, 40_000);
}

#[test]
fn responses_cache_write_tokens_and_anthropic_20_block_breakpoint_guard() {
    use super::ModelClient;
    use crate::test_util::spawn_mock_http;
    use std::sync::{Arc, Mutex};

    // 1. OpenAI Responses API parses input_tokens_details.cache_write_tokens into cache_creation_tokens (both streaming and YOHAKU_NO_STREAM=1).
    let l = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || if let Ok((mut st, _)) = l.accept() {
        use std::io::{BufRead, BufReader, Read, Write};
        let mut r = BufReader::new(st.try_clone().unwrap());
        let (mut line, mut cl) = (String::new(), 0usize);
        while r.read_line(&mut line).unwrap_or(0) > 0 && !line.trim().is_empty() {
            if let Some((k, v)) = line.trim().split_once(':') { if k.eq_ignore_ascii_case("content-length") { cl = v.trim().parse().unwrap_or(0); } }
            line.clear();
        }
        let mut b = vec![0u8; cl]; let _ = r.read_exact(&mut b);
        let req: serde_json::Value = serde_json::from_slice(&b).unwrap_or_default();
        let resp_json = json!({"status": "completed", "output": [{"type": "message", "content": [{"type": "output_text", "text": "OK"}]}], "usage": {"input_tokens": 5000, "output_tokens": 20, "input_tokens_details": {"cached_tokens": 3000, "cache_write_tokens": 1200}}});
        let (ctype, body) = if req["stream"].as_bool() == Some(true) {
            ("text/event-stream", format!("event: response.completed\ndata: {}\n\n", json!({"type": "response.completed", "response": resp_json})))
        } else {
            ("application/json", resp_json.to_string())
        };
        let _ = st.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes());
    });
    let cfg_r = ProviderConfig { protocol: Protocol::OpenAiResponses, url: format!("http://127.0.0.1:{port}/v1/responses"), api_key: "sk-o".into(), model: "gpt-test".into(), effort: None, context_window: None, pricing: Default::default(), agy_skip_permissions: false };
    let rep_r = ModelClient::new(cfg_r).unwrap().complete_with_workspace("s-r", "sys", &[json!({"role": "user", "content": "hi"})], None).unwrap();
    assert_eq!((rep_r.usage.input_tokens, rep_r.usage.cached_tokens, rep_r.usage.cache_creation_tokens), (5000, 3000, 1200));

    // 2. Anthropic 20-block lookback guard adds a second breakpoint on messages[len-3] when a large parallel batch (>=16 blocks) arrives, keeping total breakpoints <= 3.
    let captured: Arc<Mutex<Option<serde_json::Value>>> = Arc::new(Mutex::new(None));
    let cap2 = captured.clone();
    let url_a = spawn_mock_http(move |_, req| {
        *cap2.lock().unwrap() = Some(req);
        (200, json!({"content": [{"type": "text", "text": "OK"}], "stop_reason": "end_turn", "usage": {"input_tokens": 100, "output_tokens": 5}}))
    });
    let mut hist = vec![json!({"role": "user", "content": "initial prompt"})];
    let calls: Vec<serde_json::Value> = (0..10).map(|i| json!({"id": format!("c{i}"), "name": "bash", "arguments": {"command": "echo hi"}})).collect();
    hist.push(json!({"role": "assistant", "content": "", "tool_calls": calls}));
    for i in 0..10 { hist.push(json!({"role": "tool", "tool_call_id": format!("c{i}"), "content": "exit=0 1ms stdout=3 stderr=0\nhi\n"})); }
    let cfg_a = ProviderConfig { protocol: Protocol::Anthropic, url: url_a, api_key: "sk-a".into(), model: "claude-test".into(), effort: None, context_window: None, pricing: Default::default(), agy_skip_permissions: false };
    ModelClient::new(cfg_a).unwrap().complete_with_workspace("s-a", "sys", &hist, None).unwrap();
    let req = captured.lock().unwrap().clone().unwrap();
    let msgs = req["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 3);
    assert!(msgs[0]["content"][0].get("cache_control").is_some(), "prior-turn anchor messages[len-3] must receive cache_control");
    assert!(msgs[2]["content"].as_array().unwrap().last().unwrap().get("cache_control").is_some(), "last block must receive cache_control");
    let total_cc = serde_json::to_string(&req).unwrap().matches("\"cache_control\"").count();
    assert_eq!(total_cc, 3, "system + anchor + last = 3 breakpoints <= 4 limit");

    // 3. Large parallel batch (>=16 blocks) + trailing [harness] transient note places exactly 4 breakpoints (system + len-3 + pre-transient + last), never > 4.
    hist.push(json!({"role": "user", "content": "[harness] Tool execution has ended for this turn."}));
    let captured_tr: Arc<Mutex<Option<serde_json::Value>>> = Arc::new(Mutex::new(None));
    let cap_tr2 = captured_tr.clone();
    let url_a2 = spawn_mock_http(move |_, req| {
        *cap_tr2.lock().unwrap() = Some(req);
        (200, json!({"content": [{"type": "text", "text": "OK"}], "stop_reason": "end_turn", "usage": {"input_tokens": 100, "output_tokens": 5}}))
    });
    let cfg_a2 = ProviderConfig { protocol: Protocol::Anthropic, url: url_a2, api_key: "sk-a".into(), model: "claude-test".into(), effort: None, context_window: None, pricing: Default::default(), agy_skip_permissions: false };
    ModelClient::new(cfg_a2).unwrap().complete_with_workspace("s-a2", "sys", &hist, None).unwrap();
    let req2 = captured_tr.lock().unwrap().clone().unwrap();
    let msgs2 = req2["messages"].as_array().unwrap();
    let last_blocks = msgs2[2]["content"].as_array().unwrap();
    assert!(msgs2[0]["content"][0].get("cache_control").is_some(), "len-3 anchor must have cache_control");
    assert!(last_blocks[last_blocks.len() - 2].get("cache_control").is_some(), "pre-transient block must have cache_control");
    assert!(last_blocks.last().unwrap().get("cache_control").is_some(), "last block must have cache_control");
    let total_cc2 = serde_json::to_string(&req2).unwrap().matches("\"cache_control\"").count();
    assert_eq!(total_cc2, 4, "system + anchor + pre-transient + last = 4 breakpoints (max Anthropic limit)");
}

#[test]
fn ajec_sse_parallel_collision_and_prompt_cache_key_fallback() {
    use super::wire::{assemble_compat_sse, parse_tool_args_checked};
    use super::ModelClient;
    use crate::test_util::spawn_mock_http;
    use std::{io::Cursor, sync::{Arc, Mutex}};

    // 1. AJEC Theorem 4: identity on valid JSON, repairs illegal regex escapes & raw newlines & double-encoding & stray }, fails closed on truncation!
    let (v1, e1) = parse_tool_args_checked(&json!(r#"{"command": "grep '\d+\s+' foo.py\necho 'ok'"}"#), false);
    assert!(e1.is_none() && v1["command"].as_str().unwrap().contains("\\d+\\s+"));
    let (v2, e2) = parse_tool_args_checked(&json!("```json\n{\"command\":\"echo hi\"}}\n```"), false);
    assert!(e2.is_none() && v2["command"] == "echo hi");
    let (v3, e3) = parse_tool_args_checked(&json!("\"{\\\"command\\\":\\\"ls\\\"}\""), false);
    assert!(e3.is_none() && v3["command"] == "ls");
    let (_, e4) = parse_tool_args_checked(&json!(r#"{"command": "echo cut"#), true);
    assert!(e4.as_deref().is_some_and(|s| s.contains("truncated at max_tokens")));
    let (_, e5) = parse_tool_args_checked(&json!("not json at all Demo\\Secret42"), false);
    assert!(e5.as_deref().is_some_and(|s| s.contains("malformed JSON tool arguments") && !s.contains("Secret42")), "parse_error must never echo raw argument/secret snippets");
    let (_, e_arr) = parse_tool_args_checked(&json!(["DemoSecretArray99"]), false);
    assert!(e_arr.as_deref().is_some_and(|s| s.contains("got array") && !s.contains("DemoSecretArray99")), "non-object JSON error must never echo array elements");
    // P1-1: AJEC must reject concatenated second JSON object (never execute prefix of malformed multi-object payload!):
    let (_, e6) = parse_tool_args_checked(&json!(r#"{"command":"echo first"}{"command":"echo second"}"#), false);
    assert!(e6.is_some(), "concatenated JSON objects must be rejected");
    // P1-2: anonymous indexed call followed by conflicting same-ID reconciliation must be rejected (never duplicate execution):
    let sse_conflict = concat!(
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"name\":\"bash\",\"arguments\":\"{\\\"command\\\":\\\"a\\\"}\"}}]}}]}\n",
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"id\":\"c1\",\"function\":{\"name\":\"bash\",\"arguments\":\"{\\\"command\\\":\\\"b\\\"}\"}}]}}]}\n",
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"bash\",\"arguments\":\"\"}}]}}]}\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n",
        "data: [DONE]\n"
    );
    assert!(assemble_compat_sse(Cursor::new(sse_conflict.as_bytes())).is_err(), "conflicting anonymous index/id reconciliation must fail");

    // 2. SSE parallel tool_calls: omitted index + distinct IDs, repeated full function name, AND unindexed->indexed retransmission of same ID never duplicates:
    let sse = concat!(
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"id\":\"c1\",\"function\":{\"name\":\"bash\",\"arguments\":\"{\\\"command\\\":\\\"a\\\"}\"}}]}}]}\n",
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"bash\",\"arguments\":\"\"}}]}}]}\n",
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"id\":\"c2\",\"function\":{\"name\":\"bash\",\"arguments\":\"{\\\"command\\\":\\\"b\\\"}\"}}]}}]}\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n",
        "data: [DONE]\n"
    );
    let assembled = assemble_compat_sse(Cursor::new(sse.as_bytes())).unwrap();
    let calls = assembled["choices"][0]["message"]["tool_calls"].as_array().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!((calls[0]["id"].as_str(), calls[0]["function"]["name"].as_str()), (Some("c1"), Some("bash")));
    assert_eq!((calls[1]["id"].as_str(), calls[1]["function"]["name"].as_str()), (Some("c2"), Some("bash")));

    // 3. Closed-loop prompt_cache_key fallback on HTTP 400 extra_forbidden + DeepSeek prompt_cache_hit_tokens parsing:
    let seen: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
    let s2 = seen.clone();
    let url = spawn_mock_http(move |_, req| {
        s2.lock().unwrap().push(req.clone());
        if req.get("prompt_cache_key").is_some() {
            (400, json!({"error": {"message": "extra_forbidden: prompt_cache_key"}}))
        } else {
            (200, json!({"choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": "OK"}}], "usage": {"prompt_tokens": 500, "prompt_cache_hit_tokens": 450, "completion_tokens": 5}}))
        }
    });
    let cfg = ProviderConfig { protocol: Protocol::OpenAiCompat, url, api_key: "sk-x".into(), model: "ds-test".into(), effort: None, context_window: None, pricing: Default::default(), agy_skip_permissions: false };
    let client = ModelClient::new(cfg).unwrap();
    let r1 = client.complete_with_workspace("s-ck", "sys", &[json!({"role": "user", "content": "hi"})], None).unwrap();
    assert_eq!((r1.text.as_str(), r1.usage.cached_tokens), ("OK", 450));
    let r2 = client.complete_with_workspace("s-ck", "sys", &[json!({"role": "user", "content": "hi 2"})], None).unwrap();
    assert_eq!(r2.text, "OK");
    let reqs = seen.lock().unwrap();
    assert_eq!(reqs.len(), 3, "call 1 retried without key (2 reqs), call 2 skipped key directly (1 req)");
    assert!(reqs[0].get("prompt_cache_key").is_some() && reqs[1].get("prompt_cache_key").is_none() && reqs[2].get("prompt_cache_key").is_none());

    // 4. Strict SSE rejects malformed JSON chunks and ambiguous unindexed fragments, handles empty reasoning_content shadowing & reasoning_details,
    //    and latches effort fallback (max -> high) across rounds without wiping prior reasoning.
    assert!(assemble_compat_sse(std::io::Cursor::new("data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"bash\",\"arguments\":\"{\\\"command\\\":\\\"ls\"}}]}}]}\n\ndata: {CORRUPT_MID_CHUNK\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n")).is_err(), "malformed SSE chunk must fail loudly instead of silently dropping command fragments");
    assert!(assemble_compat_sse(std::io::Cursor::new("data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"id\":\"c1\",\"function\":{\"name\":\"bash\",\"arguments\":\"{\\\"command\\\":\\\"a\\\"}\"}},{\"id\":\"c2\",\"function\":{\"name\":\"bash\",\"arguments\":\"{\\\"command\\\":\\\"b\\\"}\"}}]}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"function\":{\"arguments\":\"x\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n")).is_err(), "ambiguous unindexed fragment across 2 active calls must fail");
    let rd_sse = concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"reasoning_content\":\"\",\"reasoning\":\"real_thought\",\"reasoning_details\":[{\"index\":0,\"type\":\"reasoning.text\",\"text\":\"part1 \"}]}}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_details\":[{\"index\":0,\"type\":\"reasoning.text\",\"text\":\"part2\"}],\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n"
    );
    let rd_val = assemble_compat_sse(std::io::Cursor::new(rd_sse)).unwrap();
    assert_eq!(rd_val["choices"][0]["message"]["reasoning_content"], "real_thought");
    assert_eq!(rd_val["choices"][0]["message"]["reasoning_details"][0]["text"], "part1 part2");
    let wire_rd = to_compat_msg(&json!({"role": "assistant", "content": "", "reasoning": [{"reasoning_content": "real_thought"}, {"reasoning_details": [{"type": "reasoning.text", "text": "part1 part2"}]}]}));
    assert_eq!(wire_rd["content"], "");
    assert_eq!(wire_rd["reasoning_details"][0]["text"], "part1 part2");

    // Latched effort_fallback: max -> high on round 1, stays high on round 2 even with prior reasoning!
    let eff_seen: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let es2 = eff_seen.clone();
    let eff_url = spawn_mock_http(move |_, req| {
        let e = req.get("reasoning_effort").and_then(serde_json::Value::as_str).map(str::to_owned);
        es2.lock().unwrap().push(e.clone());
        if e.as_deref() == Some("max") {
            (400, json!({"error": {"message": "Invalid reasoning_effort: max not supported"}}))
        } else {
            (200, json!({"choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": "EFF_OK"}}], "usage": {"prompt_tokens": 10, "completion_tokens": 2}}))
        }
    });
    let eff_client = ModelClient::new(ProviderConfig { protocol: Protocol::OpenAiCompat, url: eff_url, api_key: "sk".into(), model: "m".into(), effort: Some("max".into()), context_window: None, pricing: Default::default(), agy_skip_permissions: false }).unwrap();
    let h_with_r = vec![json!({"role": "user", "content": "hi"}), json!({"role": "assistant", "content": "", "reasoning": [{"reasoning_content": "prior"}]}), json!({"role": "user", "content": "next"})];
    assert_eq!(eff_client.complete_with_workspace("s-eff", "sys", &h_with_r, None).unwrap().text, "EFF_OK");
    assert_eq!(eff_client.complete_with_workspace("s-eff", "sys", &h_with_r, None).unwrap().text, "EFF_OK");
    assert_eq!(*eff_seen.lock().unwrap(), vec![Some("max".into()), Some("high".into()), Some("high".into())]);

    // 5. P1-7 duplicate SSE provider ID across distinct indices stays isolated & batch call IDs are deduplicated:
    let dup_sse = concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_0\",\"function\":{\"name\":\"bash\",\"arguments\":\"{\\\"command\\\":\\\"echo \"}}]}}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":1,\"id\":\"call_0\",\"function\":{\"name\":\"bash\",\"arguments\":\"{\\\"command\\\":\\\"pwd\\\"}\"}}]}}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_0\",\"function\":{\"arguments\":\"one\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: [DONE]\n"
    );
    let dup_val = assemble_compat_sse(std::io::Cursor::new(dup_sse)).unwrap();
    let dcalls = dup_val["choices"][0]["message"]["tool_calls"].as_array().unwrap();
    assert_eq!(dcalls.len(), 2);
    assert_eq!(dcalls[0]["function"]["arguments"], "{\"command\":\"echo one\"}");
    assert_eq!(dcalls[1]["function"]["arguments"], "{\"command\":\"pwd\"}");

    // 6. P1-8 canonical `_order` replay uses redacted/canonical text & tool args (never stale unredacted copies):
    let ordered_msg = json!({
        "role": "assistant", "content": "REDACTED_TEXT",
        "tool_calls": [{"id": "c1", "name": "bash", "arguments": {"command": "echo [REDACTED]"}}],
        "reasoning": [{"_order": [{"k": "r", "v": {"type": "thinking", "thinking": "t1", "signature": "s1"}}, {"k": "c", "id": "c1"}, {"k": "t"}]}]
    });
    let ant_ordered = to_anthropic_msgs(&[json!({"role": "user", "content": "go"}), ordered_msg]);
    let blocks = ant_ordered[1]["content"].as_array().unwrap();
    assert_eq!(blocks.len(), 3);
    assert_eq!(blocks[0]["type"], "thinking");
    assert_eq!(blocks[1]["input"]["command"], "echo [REDACTED]");
    assert_eq!(blocks[2]["text"], "REDACTED_TEXT");

    // 7. P1-10 multiline SSE (LF & CRLF), P1-8 ambiguous ID-only SSE rejection, P1-7 positional dedup on [a, b, b], P1-6 response.incomplete provenance:
    let ml_lf = "data: {\"choices\":[{\"index\":0,\ndata: \"delta\":{\"content\":\"multi-lf\"},\ndata: \"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n";
    let ml_crlf = "\u{FEFF}data: {\"choices\":[{\"index\":0,\r\ndata: \"delta\":{\"content\":\"multi-crlf\"},\r\ndata: \"finish_reason\":\"stop\"}]}\r\n\r\ndata: [DONE]\r\n";
    assert_eq!(assemble_compat_sse(std::io::Cursor::new(ml_lf)).unwrap()["choices"][0]["message"]["content"], "multi-lf");
    assert_eq!(assemble_compat_sse(std::io::Cursor::new(ml_crlf)).unwrap()["choices"][0]["message"]["content"], "multi-crlf");
    let ambig_id_sse = concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"dup\",\"function\":{\"name\":\"bash\",\"arguments\":\"{\\\"command\\\":\\\"a\\\"}\"}}]}}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":1,\"id\":\"dup\",\"function\":{\"name\":\"bash\",\"arguments\":\"{\\\"command\\\":\\\"b\\\"}\"}}]}}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"id\":\"dup\",\"function\":{\"arguments\":\"x\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: [DONE]\n"
    );
    assert!(assemble_compat_sse(std::io::Cursor::new(ambig_id_sse)).is_err(), "ID-only fragment matching 2 slots must fail");
    let inc_resp = assemble_responses_sse(std::io::Cursor::new("data: {\"type\":\"response.incomplete\",\"response\":{\"output\":[{\"type\":\"function_call\",\"call_id\":\"c1\",\"name\":\"bash\",\"arguments\":\"{\\\"command\\\":\\\"ls\\\"}\"}]}}\n\n")).unwrap();
    assert_eq!(inc_resp["_sse_incomplete"], true);
    let mut b_calls = vec![
        ToolCall { id: "a".into(), name: "bash".into(), arguments: json!({}), parse_error: None },
        ToolCall { id: "b".into(), name: "bash".into(), arguments: json!({}), parse_error: None },
        ToolCall { id: "b".into(), name: "bash".into(), arguments: json!({}), parse_error: None },
    ];
    let mut b_reas = vec![json!({"_order": [{"k": "c", "_pos": 0, "id": "a"}, {"k": "c", "_pos": 1, "id": "b"}, {"k": "c", "_pos": 2, "id": "b"}]})];
    dedup_batch_call_ids(&mut b_calls, &mut b_reas);
    assert_eq!(b_calls.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), vec!["a", "b", "b-2"]);
    assert_eq!(b_reas[0]["_order"][2]["id"], "b-2");

    // 8. Astra Pass-3 P1-5: CR-only live SSE stream must dispatch immediately on \r\r without blocking for LF or EOF:
    struct LiveCrReader<'a> { chunks: &'a [&'a [u8]], idx: usize, pos: usize }
    impl<'a> std::io::Read for LiveCrReader<'a> {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> { unreachable!() }
    }
    impl<'a> std::io::BufRead for LiveCrReader<'a> {
        fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
            while self.idx < self.chunks.len() && self.pos >= self.chunks[self.idx].len() {
                self.idx += 1; self.pos = 0;
            }
            if self.idx >= self.chunks.len() {
                return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "must not read past CR terminal event"));
            }
            Ok(&self.chunks[self.idx][self.pos..])
        }
        fn consume(&mut self, amt: usize) { self.pos += amt; }
    }
    let cr_chunks: &[&[u8]] = &[
        b"data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"live-cr\"}]}]}}\r",
        b"\r",
    ];
    let live_resp = assemble_responses_sse(LiveCrReader { chunks: cr_chunks, idx: 0, pos: 0 }).unwrap();
    assert_eq!(live_resp["output"][0]["content"][0]["text"], "live-cr");
}

#[test]
fn retry_effort_ladder_and_override_safe_fallback() {
    use super::ModelClient;
    use crate::test_util::spawn_mock_http;
    use std::sync::{Arc, Mutex};

    let client_with = |effort: Option<&str>, url: String| {
        let mut cfg = crate::test_util::mock_provider(url, "mock-eff");
        cfg.effort = effort.map(str::to_owned);
        ModelClient::new(cfg).unwrap()
    };

    // 1. Ladder checks across all configured efforts & fallback modes.
    let dummy_url = "http://127.0.0.1:1".to_owned();
    assert_eq!(client_with(Some("max"), dummy_url.clone()).retry_effort(None), Some("high"));
    assert_eq!(client_with(Some("xhigh"), dummy_url.clone()).retry_effort(None), Some("high"));
    assert_eq!(client_with(Some("high"), dummy_url.clone()).retry_effort(None), Some("medium"));
    assert_eq!(client_with(Some("medium"), dummy_url.clone()).retry_effort(None), Some("low"));
    assert_eq!(client_with(Some("low"), dummy_url.clone()).retry_effort(None), Some("minimal"));
    assert_eq!(client_with(Some("low"), dummy_url.clone()).retry_effort(Some("minimal")), Some("minimal"));
    assert_eq!(client_with(Some("minimal"), dummy_url.clone()).retry_effort(None), None);
    assert_eq!(client_with(Some("none"), dummy_url.clone()).retry_effort(None), None);
    assert_eq!(client_with(None, dummy_url.clone()).retry_effort(None), None);

    // 2. Config=low, override=minimal rejected via fieldless 400 ("invalid value 'minimal'") AND isolated "expected one of" -> restores low, never poisons fallback!
    let effs1 = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
    let e1 = effs1.clone();
    let url1 = spawn_mock_http(move |step, req| {
        let e = req.get("reasoning_effort").and_then(|v| v.as_str()).map(str::to_owned);
        e1.lock().unwrap().push(e.clone());
        if e.as_deref() == Some("minimal") {
            if step == 0 { (400, json!({"error": {"message": "invalid value 'minimal'"}})) }
            else { (422, json!({"error": {"message": "effort: expected one of 'low', 'medium', 'high'"}})) }
        } else {
            (200, json!({"choices": [{"message": {"role": "assistant", "content": "OK"}}], "usage": {"prompt_tokens": 10, "completion_tokens": 2}}))
        }
    });
    let c1 = client_with(Some("low"), url1);
    let msg = [json!({"role": "user", "content": "hi"})];
    assert_eq!(c1.complete_with_controls("s1", "sys", &msg, None, None, false, Some(Some("minimal")), true, None).unwrap().text, "OK");
    assert_eq!(c1.complete_with_controls("s1", "sys", &msg, None, None, false, Some(Some("minimal")), true, None).unwrap().text, "OK");
    // Subsequent normal call must still send "low" (fallback not poisoned to 2) and explicit Some(None) still omits effort.
    assert_eq!(c1.complete_with_controls("s1", "sys", &msg, None, None, false, None, true, None).unwrap().text, "OK");
    assert_eq!(c1.complete_with_controls("s1", "sys", &msg, None, None, false, Some(None), true, None).unwrap().text, "OK");
    assert_eq!(*effs1.lock().unwrap(), vec![Some("minimal".into()), Some("low".into()), Some("minimal".into()), Some("low".into()), Some("low".into()), None]);

    // 3. Config=max, override=medium rejected AND max rejected -> falls back to high (fb_mode=1), retry_effort skips high -> medium!
    let effs2 = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
    let e2 = effs2.clone();
    let url2 = spawn_mock_http(move |_, req| {
        let e = req.get("reasoning_effort").and_then(|v| v.as_str()).map(str::to_owned);
        e2.lock().unwrap().push(e.clone());
        if matches!(e.as_deref(), Some("medium" | "max")) {
            (400, json!({"error": {"message": "unsupported reasoning_effort"}}))
        } else {
            (200, json!({"choices": [{"message": {"role": "assistant", "content": "HIGH_OK"}}], "usage": {"prompt_tokens": 10, "completion_tokens": 2}}))
        }
    });
    let c2 = client_with(Some("max"), url2);
    assert_eq!(c2.complete_with_controls("s2", "sys", &msg, None, None, false, Some(Some("medium")), true, None).unwrap().text, "HIGH_OK");
    assert_eq!(c2.retry_effort(None), Some("medium"), "fb_mode=1 must step max directly below high");
    assert_eq!(*effs2.lock().unwrap(), vec![Some("medium".into()), Some("max".into()), Some("high".into())]);

    // 4. Config=max/xhigh with rejected override=high AND rejected configured effort must NOT duplicate "high": high -> max/xhigh -> None!
    for cfg_eff in ["max", "xhigh"] {
        let effs_d = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
        let ed = effs_d.clone();
        let url_d = spawn_mock_http(move |_, req| {
            let e = req.get("reasoning_effort").and_then(|v| v.as_str()).map(str::to_owned);
            ed.lock().unwrap().push(e.clone());
            if e.is_some() { (400, json!({"error": {"message": "reasoning_effort not supported"}})) }
            else { (200, json!({"choices": [{"message": {"role": "assistant", "content": "NO_DUP"}}], "usage": {"prompt_tokens": 10, "completion_tokens": 2}})) }
        });
        let cd = client_with(Some(cfg_eff), url_d);
        assert_eq!(cd.complete_with_controls("sd", "sys", &msg, None, None, false, Some(Some("high")), true, None).unwrap().text, "NO_DUP");
        assert_eq!(cd.retry_effort(None), None);
        assert_eq!(cd.complete_with_controls("sd", "sys", &msg, None, None, false, Some(Some("low")), true, None).unwrap().text, "NO_DUP");
        assert_eq!(*effs_d.lock().unwrap(), vec![Some("high".into()), Some(cfg_eff.into()), None, None]);
    }

    // 5. Config=None, wrap-up override=low rejected -> restores None cleanly without poisoning fallback.
    let effs4 = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
    let e4 = effs4.clone();
    let url4 = spawn_mock_http(move |_, req| {
        let e = req.get("reasoning_effort").and_then(|v| v.as_str()).map(str::to_owned);
        e4.lock().unwrap().push(e.clone());
        if e.is_some() { (400, json!({"error": {"message": "invalid value 'low'"}})) }
        else { (200, json!({"choices": [{"message": {"role": "assistant", "content": "WRAP_OK"}}], "usage": {"prompt_tokens": 10, "completion_tokens": 2}})) }
    });
    let c4 = client_with(None, url4);
    assert_eq!(c4.complete_with_controls("s4", "sys", &msg, None, None, false, Some(Some("low")), false, None).unwrap().text, "WRAP_OK");
    assert_eq!(*effs4.lock().unwrap(), vec![Some("low".into()), None]);

    // 6. Default OpenAiCompat output cap (24,576) handles symbolic <=, pydantic 422, TGI max_new_tokens, and vLLM completion overflow cleanly.
    for (status, err_msg) in [
        (400, "max_tokens: must be <= 8192"),
        (422, "max_tokens: Input should be less than or equal to 8192"),
        (422, "`inputs` tokens + `max_new_tokens` must be <= 8193"),
    ] {
        let seen_caps = Arc::new(Mutex::new(Vec::<Option<u64>>::new()));
        let sc = seen_caps.clone();
        let em = err_msg.to_owned();
        let url5 = spawn_mock_http(move |_, req| {
            let cap = req.get("max_tokens").and_then(|v| v.as_u64());
            sc.lock().unwrap().push(cap);
            if cap == Some(24_576) { (status, json!({"error": {"message": em}})) }
            else { (200, json!({"choices": [{"message": {"role": "assistant", "content": "CAP_OK"}}], "usage": {"prompt_tokens": 10, "completion_tokens": 2}})) }
        });
        let c5 = client_with(None, url5);
        assert_eq!(c5.complete_with_controls("s5", "sys", &msg, None, None, false, None, true, None).unwrap().text, "CAP_OK");
        assert_eq!(c5.complete_with_controls("s5", "sys", &msg, None, None, false, None, true, None).unwrap().text, "CAP_OK");
        assert_eq!(*seen_caps.lock().unwrap(), vec![Some(24_576), None, None], "case: {err_msg}");
    }

    // Context-specific completion overflow (vLLM style without naming max_tokens) strips cap for that call WITHOUT permanently disabling it!
    let seen_ctx = Arc::new(Mutex::new(Vec::<Option<u64>>::new()));
    let sctx = seen_ctx.clone();
    let url6 = spawn_mock_http(move |step, req| {
        let cap = req.get("max_tokens").and_then(|v| v.as_u64());
        sctx.lock().unwrap().push(cap);
        if step == 0 && cap == Some(24_576) { (400, json!({"error": {"message": "This model's maximum context length is 32768 tokens. However, you requested 40000 tokens (15424 in the messages, 24576 in the completion)."}})) }
        else { (200, json!({"choices": [{"message": {"role": "assistant", "content": "CTX_CAP_OK"}}], "usage": {"prompt_tokens": 10, "completion_tokens": 2}})) }
    });
    let c6 = client_with(None, url6);
    assert_eq!(c6.complete_with_controls("s6", "sys", &msg, None, None, false, None, true, None).unwrap().text, "CTX_CAP_OK");
    assert_eq!(c6.complete_with_controls("s6", "sys", &msg, None, None, false, None, true, None).unwrap().text, "CTX_CAP_OK");
    assert_eq!(*seen_ctx.lock().unwrap(), vec![Some(24_576), None, Some(24_576)]);
}

#[test]
fn agy_profile_config_effort_normalization_and_prompt_handoff() {
    use super::{agy::{agy_model_and_effort, build_agy_prompt}, profiles::{build_profile_env_lines, save_provider_profile, summarize_provider_profiles}};
    assert!(build_profile_env_lines("agy", Some("test-agy-high"), None, Some("https://example.com"), None).is_err());
    let mut lines = build_profile_env_lines("agy", Some("test-agy-high"), None, None, Some("xhigh")).unwrap();
    lines.push("YOHAKU_AGY_PERMISSIONS=skip".into());
    let dir = TempDir::new("yh-agy-prof");
    save_provider_profile(&dir, "agy", &lines).unwrap();
    let s = ProviderConfig::resolve_saved_profile_strict("agy", &dir, |_| None).unwrap();
    assert_eq!((s.protocol, s.url.as_str(), s.model.as_str(), s.effort.as_deref(), s.agy_skip_permissions), (Protocol::Agy, "agy", "test-agy-high", Some("xhigh"), true));
    let sum = summarize_provider_profiles(&dir);
    assert!(sum.len() == 1 && sum[0].1.contains("agy") && sum[0].1.contains("test-agy-high") && sum[0].1.contains("skip-perms"));
    assert_eq!(agy_model_and_effort("test-m-high", None), ("test-m-high", None));
    assert_eq!(agy_model_and_effort("test-m-low", Some("high")), ("test-m", Some("high")));
    assert_eq!(agy_model_and_effort("test-m-xhigh", Some("minimal")), ("test-m", Some("low")));
    assert_eq!(agy_model_and_effort("test-m", Some("default")), ("test-m", None));
    let paths = crate::session::SessionPaths::from_root(&dir, "handoff");
    let hist = vec![json!({"role":"user","content":"u1"}), json!({"role":"assistant","content":"a1"}), json!({"role":"user","content":"u2"}), json!({"role":"assistant","content":"a2"}), json!({"role":"user","content":"u3"})];
    assert!(build_agy_prompt(&paths, &hist, false, 0).contains("u1") && build_agy_prompt(&paths, &hist, false, 0).ends_with("u3"));
    assert_eq!(build_agy_prompt(&paths, &hist, true, 4), "u3");
    let d = build_agy_prompt(&paths, &hist, true, 2);
    assert!(!d.contains("u1") && d.contains("u2") && d.contains("a2") && d.ends_with("u3"));
}

#[cfg(unix)]
#[test]
fn agy_cli_runner_streams_resumes_computes_usage_delta_strips_env_and_cancels() {
    use super::agy::{agy_state_path, run_agy_turn};
    use std::{os::unix::fs::PermissionsExt, sync::{atomic::{AtomicBool, Ordering}, Arc}, time::{Duration, Instant}};
    let dir = TempDir::new("yh-agy-run");
    let paths = crate::session::SessionPaths::from_root(&dir, "agy-ut");
    paths.ensure_dirs().unwrap();
    let (log, bin) = (dir.join("agy.log"), dir.join("fake-agy.sh"));
    fs::write(&bin, format!(r#"#!/bin/sh
printf 'ARGS:%s|ENV:%s:%s:%s\n' "$*" "${{OPENAI_API_KEY:-NONE}}" "${{YOHAKU_SECRET_FOO:-NONE}}" "${{YOHAKU_WORKSPACE:-NONE}}" >> "{}"
case "$*" in
  *SLEEP_CANCEL*) sleep 10; exit 0 ;;
  *QUOTA_ERR*) printf '%s\n' '{{"event":"result","result":{{"conversation_id":"c-err","status":"ERROR","error":"quota exceeded"}}}}'; exit 1 ;;
  *"--conversation stale-cid"*) printf '%s\n' '{{"event":"result","result":{{"conversation_id":"stale-cid","status":"ERROR","error":"conversation stale-cid not found"}}}}'; exit 1 ;;
  *"--conversation agy-1"*) printf '%s\n%s\n' '{{"event":"init","conversation_id":"agy-1"}}' '{{"event":"result","result":{{"conversation_id":"agy-1","status":"SUCCESS","response":"T2\n","usage":{{"input_tokens":300,"cache_read_tokens":90,"output_tokens":50}}}}}}' ;;
  *) printf '%s\n%s\n%s\n' '{{"event":"init","conversation_id":"agy-1"}}' '{{"event":"step_update","step_update":{{"step_type":"tool_call","state":"ACTIVE"}}}}' '{{"event":"result","result":{{"conversation_id":"agy-1","status":"SUCCESS","response":"T1\n","usage":{{"input_tokens":100,"cache_read_tokens":20,"output_tokens":15}}}}}}' ;;
esac"#, log.display())).unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();

    let cfg = ProviderConfig { protocol: Protocol::Agy, url: bin.display().to_string(), api_key: String::new(), model: "test-m-low".into(), effort: Some("high".into()), context_window: None, pricing: Default::default(), agy_skip_permissions: true };
    let (cancel, mut evs, h1) = (AtomicBool::new(false), Vec::new(), vec![json!({"role":"user","content":"hi 1"})]);
    let r1 = run_agy_turn(&cfg, &paths, &h1, cfg.effort.as_deref(), &cancel, &mut |e| evs.push(e.to_owned())).unwrap();
    assert_eq!((r1.text.as_str(), r1.usage.input_tokens, r1.usage.cached_tokens, r1.usage.output_tokens), ("T1", 120, 20, 15));
    assert!(evs.iter().any(|e| e == "agy: tool_call") && agy_state_path(&paths.session_dir).is_file());

    let h2 = vec![json!({"role":"user","content":"hi 1"}), json!({"role":"assistant","content":"T1"}), json!({"role":"user","content":"hi 2"})];
    let r2 = run_agy_turn(&cfg, &paths, &h2, cfg.effort.as_deref(), &cancel, &mut |_| {}).unwrap();
    assert_eq!((r2.text.as_str(), r2.usage.input_tokens, r2.usage.cached_tokens, r2.usage.output_tokens), ("T2", 270, 70, 35));
    let calls = fs::read_to_string(&log).unwrap();
    assert!(calls.contains("--model test-m --effort high") && calls.contains("--dangerously-skip-permissions") && calls.contains("--conversation agy-1") && calls.contains("ENV:NONE:NONE:"));

    fs::write(agy_state_path(&paths.session_dir), r#"{"conversation_id":"stale-cid","synced_history_len":1,"input_tokens":50,"cached_tokens":0,"output_tokens":5}"#).unwrap();
    assert_eq!(run_agy_turn(&cfg, &paths, &h1, None, &cancel, &mut |_| {}).unwrap().text, "T1");
    let q = run_agy_turn(&cfg, &paths, &[json!({"role":"user","content":"QUOTA_ERR"})], None, &cancel, &mut |_| {}).unwrap_err();
    assert!(q.downcast_ref::<super::ModelApiError>().is_some_and(|e| e.status == 402 && e.is_failover_eligible()));

    let c = Arc::new(AtomicBool::new(false));
    let c2 = c.clone();
    std::thread::spawn(move || { std::thread::sleep(Duration::from_millis(120)); c2.store(true, Ordering::Relaxed); });
    let t0 = Instant::now();
    let ce = run_agy_turn(&cfg, &paths, &[json!({"role":"user","content":"SLEEP_CANCEL"})], None, &c, &mut |_| {}).unwrap_err();
    assert!(format!("{ce:#}").contains("cancelled") && t0.elapsed().as_secs() < 4);
}
