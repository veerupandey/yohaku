use serde_json::json;
use std::sync::{mpsc, Arc};
use yohaku::ledger::{now_ms, Ledger, Phase, StartRequest};

fn fixture_request() -> StartRequest {
    StartRequest {
        task: "Create the fixture artifact".into(),
        input_sha256: "ab".repeat(32),
        deadline_unix_ms: now_ms().unwrap() + 60_000,
        max_model_calls: 4,
        artifact_sha256: Some("ba".repeat(32)),
        verifier_sha256: None,
        browser_grant: None,
        away_controls: false,
        network: false,
        input: None,
        repository_revision: None,
        repository_fingerprint: None,
        model_fingerprint: None,
        mcp_servers: Vec::new(),
        mcp_defaults: false,
        mcp_fingerprint: None,
        review_source: None,
        input_run: None,
        reference_images: Vec::new(),
    }
}

#[test]
fn admission_and_interrupted_effects_survive_reopening_the_ledger() {
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().join("state");
    let request = fixture_request();
    let ledger = Ledger::open(&state).unwrap();
    assert!(Ledger::open(&state).is_err());
    let run = ledger.admit("request-key", &request).unwrap();
    ledger.activate(&run.id).unwrap();
    let cursor = ledger
        .events_after(&run.id, 0)
        .unwrap()
        .last()
        .unwrap()
        .cursor;
    let intent = json!({"browser_action_id": "native-17"});
    let result = ledger.release::<()>(&run.id, &run.attempt_id, "action", &intent, || {
        anyhow::bail!("Lost transport after dispatch")
    });
    assert!(result.is_err());
    drop(ledger);

    let ledger = Ledger::open(&state).unwrap();
    assert_eq!(ledger.admit("request-key", &request).unwrap().id, run.id);
    let changed = StartRequest {
        max_model_calls: 5,
        ..request
    };
    assert!(ledger.admit("request-key", &changed).is_err());
    assert_eq!(
        ledger.unresolved_effects(&run.id).unwrap(),
        vec![("action".into(), intent.clone())]
    );
    assert!(ledger
        .release::<()>(&run.id, &run.attempt_id, "action", &intent, || panic!(
            "action was replayed"
        ))
        .is_err());
    let receipt = json!({"site_confirmation": "fixture-23"});
    ledger.record_receipt(&run.id, "action", &receipt).unwrap();
    ledger.record_receipt(&run.id, "action", &receipt).unwrap();
    assert!(ledger
        .record_receipt(&run.id, "action", &json!({"site_confirmation": "other"}))
        .is_err());
    assert!(ledger.unresolved_effects(&run.id).unwrap().is_empty());
    let kinds: Vec<_> = ledger
        .events_after(&run.id, cursor)
        .unwrap()
        .into_iter()
        .map(|event| event.kind)
        .collect();
    assert_eq!(kinds, ["effect_intent", "effect_receipt"]);
}

#[test]
fn stop_fences_release_and_only_publishes_after_verification() {
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().join("state");
    let ledger = Arc::new(Ledger::open(&state).unwrap());
    let run = ledger.admit("request-key", &fixture_request()).unwrap();
    ledger.activate(&run.id).unwrap();
    let (dispatch_started, dispatched) = mpsc::sync_channel(0);
    let (dispatch_finish, finish_dispatch) = mpsc::sync_channel(0);
    std::thread::scope(|scope| {
        let ledger = &ledger;
        let id = &run.id;
        let attempt = &run.attempt_id;
        let send = scope.spawn(move || {
            ledger
                .release(id, attempt, "started", &json!({}), move || {
                    dispatch_started.send(())?;
                    finish_dispatch.recv()?;
                    Ok(())
                })
                .unwrap();
        });
        dispatched.recv().unwrap();
        let stop = scope.spawn(|| ledger.request_stop(id).unwrap());
        dispatch_finish.send(()).unwrap();
        send.join().unwrap();
        assert_eq!(stop.join().unwrap().phase, Phase::StopRequested);
    });
    assert!(ledger
        .release::<()>(&run.id, &run.attempt_id, "late", &json!({}), || panic!(
            "late release"
        ))
        .is_err());
    assert!(ledger
        .confirm_stop(&run.id, || anyhow::bail!("scope still populated"))
        .is_err());
    drop(ledger);

    let reopened = Ledger::open(&state).unwrap();
    assert_eq!(
        reopened.status(&run.id).unwrap().phase,
        Phase::StopRequested
    );
    assert_eq!(
        reopened.confirm_stop(&run.id, || Ok(())).unwrap().phase,
        Phase::Stopped
    );
    assert_eq!(
        reopened.request_stop(&run.id).unwrap().phase,
        Phase::Stopped
    );
    assert_eq!(reopened.unresolved_effects(&run.id).unwrap().len(), 1);
}

#[test]
fn replacement_attempt_owns_dispatch_before_kageha_workers_can_release() {
    let temp = tempfile::tempdir().unwrap();
    let ledger = Arc::new(Ledger::open(&temp.path().join("worker")).unwrap());
    let run = ledger.admit("continuation", &fixture_request()).unwrap();
    ledger.activate(&run.id).unwrap();
    let (activated, pending) = mpsc::channel();
    std::thread::scope(|scope| {
        let worker = &ledger;
        let id = &run.id;
        let replacement = scope.spawn(move || {
            pending.recv().unwrap();
            worker
                .release(id, "second", "new-effect", &json!({}), || Ok(()))
                .unwrap();
        });
        ledger
            .adopt_attempt(&run.id, &run.attempt_id, || {
                activated.send(()).unwrap();
                Ok::<_, std::convert::Infallible>("second".to_owned())
            })
            .unwrap()
            .unwrap();
        replacement.join().unwrap();
    });
    assert!(ledger
        .release::<()>(
            &run.id,
            &run.attempt_id,
            "stale-effect",
            &json!({}),
            || panic!("superseded attempt crossed the release fence")
        )
        .is_err());
}

#[test]
fn chat_run_admission_commits_one_run_with_its_turn() {
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().join("state");
    let request = fixture_request();
    let ledger = Ledger::open(&state).unwrap();
    let session = ledger.chat_session(None, true).unwrap();
    let id = &session.id;
    ledger
        .begin_chat_turn(id, "question", "How does the worker work?", &[])
        .unwrap();
    assert!(ledger
        .admit_for_turn("unauthorized", &request, id, "question")
        .is_err());
    assert!(ledger.admitted("unauthorized").unwrap().is_none());
    assert!(ledger.chat_turn(id, "question").unwrap().pending());
    ledger
        .finish_chat_turn(id, "question", Ok("With tools.".into()))
        .unwrap();

    for turn in ["canceled", "accepted"] {
        assert!(ledger
            .begin_chat_turn_with_execution(id, turn, &request.task, &[], Some(&request))
            .unwrap());
        assert!(ledger
            .begin_chat_turn(id, turn, &request.task, &[])
            .is_err());
        assert!(!ledger
            .begin_chat_turn_with_execution(id, turn, &request.task, &[], Some(&request))
            .unwrap());
        if turn == "canceled" {
            ledger
                .finish_chat_turn(id, turn, Err(anyhow::anyhow!("Reply canceled")))
                .unwrap();
            assert!(ledger.admit_for_turn(turn, &request, id, turn).is_err());
            assert!(ledger.admitted(turn).unwrap().is_none());
        }
    }
    let run = ledger
        .admit_for_turn("accepted", &request, id, "accepted")
        .unwrap();
    drop(ledger);

    let reopened = Ledger::open(&state).unwrap();
    let saved = reopened.chat_session(Some(id.clone()), false).unwrap();
    assert_eq!(saved.run_id.as_deref(), Some(run.id.as_str()));
    assert_eq!(
        saved.turns.last().unwrap().run_id.as_deref(),
        Some(run.id.as_str())
    );
    assert_eq!(
        reopened
            .admit_for_turn("accepted", &request, id, "accepted")
            .unwrap()
            .id,
        run.id
    );
}
