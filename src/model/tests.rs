use super::{profiles::CODEX_URL, wire::*, Protocol, ProviderConfig};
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
    let len_only = assemble_compat_sse(std::io::Cursor::new("data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"partial\"},\"finish_reason\":\"length\"}]}\n\ndata: [DONE]\n")).unwrap();
    assert_eq!(len_only["choices"][0]["finish_reason"], "length");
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

    let failed = "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"message\":\"boom\"}}}\n\n";
    assert!(assemble_responses_sse(std::io::Cursor::new(failed)).is_err());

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
        let cfg = ProviderConfig { protocol, url: format!("http://127.0.0.1:{port}{path}"), api_key: "k".into(), model: "m".into(), effort: None, context_window: None, pricing: Default::default() };
        ModelClient::new(cfg).unwrap().complete_with_workspace("tg_42", "sys", &[json!({"role": "user", "content": "hi"})], None).unwrap();
        assert_eq!(rx.recv().unwrap().as_deref(), Some("yohaku-tg_42"), "{path}");
    }
}
