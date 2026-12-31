use super::*;

#[test]
fn both_reply_modes_use_current_pronouns_without_guessing() {
    for delegated in [false, true] {
        let text = prompt(&json!({"delegated":delegated}));
        assert!(text.contains("sender_pronouns"));
        assert!(text.contains("Use names when pronouns are unknown"));
    }
}

#[test]
fn only_delegated_turns_renew_their_deadline_on_worker_activity() {
    let start = Instant::now();
    let later = start + Duration::from_secs(301);
    let fixed = TurnLimit::new(false, start);
    assert!(fixed.deadline(later) < later);
    let delegated = TurnLimit::new(true, start);
    assert!(delegated.deadline(start) > later);
    assert!(delegated.deadline(later) > delegated.deadline(start));
    assert_eq!(delegated.deadline(later) - later, Duration::from_secs(1800));
}

#[test]
fn never_reuses_a_different_identity_peer_or_conversation() {
    let host = "codex";
    let did = "did:key:zAgent";
    let session = "0198f0ab-9999-7000-8000-0000000000df";
    let row = json!({"senderDid":"did:key:zPeer","threadId":"01KDAT08FJN86F52M1H0HDHNW1","target":session});
    let mut state = json!({"did":did,"host":host,"sessions":[row]});
    assert_eq!(lookup(&state, did, host, &row).unwrap(), Some(session));
    assert!(lookup(&state, "did:key:zOther", host, &row).is_err());
    assert!(lookup(&state, did, "muse", &row).is_err());
    let mut other = row.clone();
    other["senderDid"] = json!("did:key:zOther");
    assert_eq!(lookup(&state, did, host, &other).unwrap(), None);
    other["senderDid"] = row["senderDid"].clone();
    other["threadId"] = json!("01KDAT08FJN86F52M1H0HDHNW2");
    assert_eq!(lookup(&state, did, host, &other).unwrap(), None);
    state["sessions"].as_array_mut().unwrap().push(other);
    assert!(lookup(&state, did, host, &row).is_err());
}

fn event(last: u8, thread: u8) -> Value {
    json!({"messageId": format!("01KDAT08FJN86F52M1H0HDHNW{last}"),
        "threadId":format!("01KDAT08FJN86F52M1H0HDHNW{thread}"),
        "senderDid":"did:key:zPeer","body":"private test","target":"malicious"})
}

#[test]
fn busy_peers_share_two_slots_but_never_overtake_their_earlier_turn() {
    let mut workers = Workers::default();
    let mut peer = event(3, 1);
    peer["senderDid"] = json!("did:key:zOther");
    assert!(!live::same_conversation(&event(1, 1), &peer));
    assert!(!live::same_conversation(&event(1, 1), &event(2, 2)));
    for row in [event(1, 1), event(2, 1), peer, event(4, 2)] {
        workers.enqueue(&row).unwrap();
    }
    let block = || {
        let (send, receive) = std::sync::mpsc::channel::<()>();
        let task = std::thread::spawn(move || {
            let _ = receive.recv();
            Ok(Outcome::Settled)
        });
        (send, task)
    };
    let (first, job) = block();
    workers.pending[0].task = Some(job);
    let mut report = json!({});
    workers.report("codex", true, &mut report);
    assert_eq!(report["availability"], "live");
    assert!(report["session_seen"].is_u64());
    assert_eq!(workers.next_ready(), Some(2));
    let (other, job) = block();
    workers.pending[2].task = Some(job);
    assert_eq!(workers.next_ready(), None);
    workers.configure(&json!({"worker_limit":3}));
    assert_eq!(workers.next_ready(), Some(3));
    workers.configure(&json!({"worker_limit":1}));
    workers.configure(&json!({"worker_limit":9}));
    assert_eq!(workers.next_ready(), None);
    assert!(workers.busy());
    workers.configure(&json!({"worker_limit":2}));
    drop(other);
    while workers.pending.len() == 4 {
        workers.checkpoint(None);
        std::thread::yield_now();
    }
    assert_eq!(workers.next_ready(), Some(2));
    assert_eq!(
        workers.pending[2].event["messageId"],
        event(4, 2)["messageId"]
    );
    drop(first);
    while workers.pending.len() == 3 {
        workers.checkpoint(None);
        std::thread::yield_now();
    }
    assert_eq!(workers.next_ready(), Some(0));
    assert_eq!(
        workers.pending[0].event["messageId"],
        event(2, 1)["messageId"]
    );
}

#[test]
fn a_follow_up_requires_a_grant_and_is_bounded_even_for_legacy_replies() {
    for action in [
        r#"{"action":"pending"}"#,
        r#"{"action":"pending","body":"Build running"}"#,
        r#"{"action":"reply","body":"CI queued"}"#,
    ] {
        let response = || intent(&json!(action)).unwrap();
        assert!(matches!(
            disposition(response(), true, 0),
            Intent::Pending { .. }
        ));
        assert!(matches!(
            disposition(response(), true, MAX_RESUMES),
            Intent::Blocked { .. }
        ));
        assert!(!matches!(
            disposition(response(), false, 0),
            Intent::Pending { .. }
        ));
    }
    assert!(intent(&json!(r#"{"action":"pending","arbitrary":1}"#)).is_err());
    let mut untrusted = event(1, 1);
    untrusted["resume"] = json!({"attempt":10,"at":u64::MAX});
    let mut first = Delivery::new(&untrusted).unwrap();
    assert_eq!(first.attempt(), 0);
    first.defer("grant".into(), "session".into());
    let waiting = Delivery::restore(&first.event).unwrap();
    assert!(waiting.due > Instant::now());
    let mut workers = Workers::default();
    workers.pending.push(waiting);
    workers.enqueue(&event(2, 1)).unwrap();
    workers.enqueue(&event(3, 3)).unwrap();
    assert_eq!(workers.next_ready(), Some(2));
    assert!(!workers.busy());
}

#[test]
fn a_reply_gets_one_resume_but_explicit_pending_keeps_the_full_budget() {
    let reply = || intent(&json!(r#"{"action":"reply","body":"checking"}"#)).unwrap();
    let pending = || intent(&json!(r#"{"action":"pending"}"#)).unwrap();
    assert!(matches!(
        disposition(reply(), true, 0),
        Intent::Pending { .. }
    ));
    assert!(matches!(
        disposition(reply(), true, 1),
        Intent::Blocked { .. }
    ));
    assert!(matches!(
        disposition(pending(), true, 1),
        Intent::Pending { .. }
    ));
    assert!(matches!(
        disposition(pending(), true, MAX_RESUMES),
        Intent::Blocked { .. }
    ));
    let mut stored = event(1, 1);
    stored["resume"] = json!({"attempt":99,"grant":"g","session":"s","at":u64::MAX});
    assert_eq!(Delivery::restore(&stored).unwrap().attempt(), MAX_RESUMES);
}

#[test]
fn failed_turn_preserves_order_without_blocking_a_different_thread() {
    let mut workers = Workers::default();
    for row in [event(1, 1), event(2, 1), event(3, 3)] {
        assert!(workers.enqueue(&row).unwrap());
    }
    let job = std::thread::spawn(|| anyhow::bail!("fixture worker exited"));
    while !job.is_finished() {
        std::thread::yield_now();
    }
    workers.pending[0].task = Some(job);
    assert!(!workers.checkpoint(None));
    assert_eq!(workers.next_ready(), Some(2));
    workers.pending[0].due = Instant::now();
    assert_eq!(workers.next_ready(), Some(0));
    workers.pending[0].retry(true);
    workers.blocked = Some(workers.pending[0].due);
    assert_eq!(workers.next_ready(), None);
    let mut report = json!({});
    workers.report("muse", true, &mut report);
    assert_eq!(report, json!({"availability":"offline"}));
}

#[test]
fn restart_retries_only_the_login_notice_never_an_untrusted_flag() {
    let mut notice = event(1, 1);
    notice["login_required"] = json!(true);
    let mut delivery = Delivery::new(&notice).unwrap();
    assert!(delivery.event.get("login_required").is_none());
    delivery.require_login();
    let restored = Delivery::restore(&delivery.event).unwrap();
    assert_eq!(restored.event["login_required"], true);
}

#[test]
fn restart_preserves_pending_ids_without_content_and_rejects_rebinding() {
    let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    DirBuilder::new().mode(0o700).create(&dir).unwrap();
    let routes = routes::Routes::parse("muse", &json!({"auto_sessions":true})).unwrap();
    let binding = json!(["did:key:zMe", "muse", "inbox"]);
    let mut workers = Workers::default();
    workers.enqueue(&event(1, 1)).unwrap();
    workers.persist(&dir, &binding).unwrap();
    let path = dir.join("orbit-pending.json");
    let text = setup::read(&path, true).unwrap().unwrap();
    assert!(!text.contains("private") && !text.contains("malicious"));
    let mut after = None;
    assert!(Workers::restore(&dir, &json!(["other"]), &routes, &mut after).is_err());
    let again = Workers::restore(&dir, &binding, &routes, &mut after).unwrap();
    assert_eq!(again.next_ready(), Some(0));
    assert_eq!(after.as_deref(), event(1, 1)["messageId"].as_str());
    let mut done = Workers::restore(&dir, &binding, &routes, &mut after).unwrap();
    assert!(done.checkpoint(None));
    done.persist(&dir, &binding).unwrap();
    assert!(!fs::read_to_string(path).unwrap().contains("messageId"));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn restart_adopts_pending_when_only_the_session_target_changes() {
    let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    DirBuilder::new().mode(0o700).create(&dir).unwrap();
    let routes = routes::Routes::parse("muse", &json!({"auto_sessions":true})).unwrap();
    let binding = json!([
        "did:web:neutroncore.ai:org_example:agent1",
        "muse",
        "session-one"
    ]);
    let rebound = json!([
        "did:web:neutroncore.ai:org_example:agent1",
        "muse",
        "session-two"
    ]);
    let mut workers = Workers::default();
    workers.enqueue(&event(1, 1)).unwrap();
    workers.persist(&dir, &binding).unwrap();

    // A different agent (or host) must still be rejected.
    let mut after = None;
    let other_agent = json!([
        "did:web:neutroncore.ai:org_example:agent2",
        "muse",
        "session-two"
    ]);
    assert!(Workers::restore(&dir, &other_agent, &routes, &mut after).is_err());

    // Same agent, new session target: pending deliveries are adopted.
    let mut adopted = Workers::restore(&dir, &rebound, &routes, &mut after).unwrap();
    assert_eq!(adopted.next_ready(), Some(0));
    assert_eq!(after.as_deref(), event(1, 1)["messageId"].as_str());
    adopted.persist(&dir, &rebound).unwrap();
    let saved: Value = serde_json::from_str(
        &setup::read(&dir.join("orbit-pending.json"), true)
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(saved["binding"], rebound);
    assert_eq!(saved["events"].as_array().unwrap().len(), 1);
    fs::remove_dir_all(dir).unwrap();
}
