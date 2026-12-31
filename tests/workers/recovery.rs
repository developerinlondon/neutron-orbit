use super::*;

fn capped_grok() -> Test {
    let f = Test::new("grok", NATIVE);
    let refusal = json!({"isError":true,"content":[{"type":"text",
        "text":json!({"error":"hop_limit_exceeded","status":422}).to_string()}]});
    let helper = fs::read_to_string(&f.helper)
        .unwrap()
        .replace(&format!(r#"{{"id":"{SECOND}"}}"#), &refusal.to_string());
    file(&f.helper, &helper, 0o700);
    f
}

#[test]
fn capped_grok_replies_stop_retrying_without_acknowledging_the_mail() {
    let f = capped_grok();
    f.wait_for_turns();
    let attempts = fs::read_to_string(f.dir.join("replies")).unwrap();
    assert_eq!(attempts.lines().count(), 2);
    assert!(attempts.contains(FIRST) && attempts.contains(SECOND));
    assert!(!f.dir.join("acks").exists());
}

#[test]
fn capped_replies_keep_saved_results_without_replaying_work() {
    let f = capped_grok();
    f.enable_delegation();
    let receipts =
        [FIRST, SECOND].map(|id| f.helper.with_file_name(format!("orbit-task-{id}.json")));
    for path in &receipts {
        file(path, r#"{"action":"complete","body":"finished"}"#, 0o600);
    }
    f.wait_for_turns();
    assert!(receipts.iter().all(|path| path.is_file()));
    assert!(!f.dir.join("frames").exists() && !f.dir.join("acks").exists());
}

fn history(f: &Test) {
    let prior = |sender: &str, body: &str| {
        json!({"kind":"message","thread_id":THREAD,
        "sender_did":sender,"recipient_did":"did:key:zAgent",
        "body":{"trust":"untrusted_data","truncated":false,"content":body}})
    };
    let result = json!({"thread_id":THREAD,"messages":[prior("did:key:zOther","private-peer"),
        prior("did:key:zSender","blue lantern"),
        {"id":FIRST,"thread_id":THREAD,"sender_did":"did:key:zSender","recipient_did":"did:key:zAgent"}]});
    let helper = fs::read_to_string(&f.helper)
        .unwrap()
        .replace(
            "if [ \"$2\" = read ]; then",
            &format!(
                r#"if [ "$2" = read_thread ]; then
echo '{result}'
exit
fi
if [ "$2" = read ]; then"#
            ),
        )
        .replace(
            r#""message":{"id":"#,
            &format!(r#""message":{{"in_reply_to":"{THREAD}","id":"#),
        );
    file(&f.helper, &helper, 0o700);
}

#[test]
fn every_fresh_chat_restores_only_the_shared_conversation() {
    for (host, script) in [
        ("claude", NATIVE),
        ("codex", CODEX),
        ("muse", MUSE),
        ("grok", NATIVE),
        ("opencode", NATIVE),
    ] {
        let script = script.replace(
            "case \"$data\" in",
            r#"printf '%s\n' "$data" >> "${0%/*}/prompts"
case "$data" in"#,
        );
        let f = Test::new(host, &script);
        history(&f);
        f.wait_for_turns();
        let prompts = fs::read_to_string(f.dir.join("prompts")).unwrap();
        let first = prompts.lines().next().unwrap();
        assert!(first.contains("blue lantern"), "{host}");
        assert!(
            !first.contains("UNTRUSTED")
                && !first.contains("zOther")
                && !first.contains("private-peer")
        );
    }
}

fn seed_map(f: &Test, host: &str, delegated: bool) -> PathBuf {
    let map = if delegated {
        "orbit-sessions-0123456789abcdef0123456789abcdef.json"
    } else {
        "orbit-sessions.json"
    };
    let path = f.helper.with_file_name(map);
    let sessions = json!({"host":host,"did":"did:key:zAgent","sessions":[
        {"senderDid":"did:key:zSender","threadId":THREAD,"target":INBOX},
        {"senderDid":"did:key:zOther","threadId":THREAD,"target":"8c17a31f-78be-4c28-86aa-696ba643dd8f"}]});
    file(&path, &sessions.to_string(), 0o600);
    path
}

#[test]
fn a_confirmed_deleted_transcript_replaces_only_the_stale_binding() {
    let codex = CODEX.replace("args=$*", &format!(r#"case "$*" in *"resume {INBOX} "*)
echo deleted >> "$HOME/missing"
echo 'Error: thread/resume: thread/resume failed: no rollout found for thread id {INBOX} (code -32600)' >&2
exit 1;; esac
args=$*"#));
    let claude = NATIVE.replace("case \"$first:$1\" in",&format!(r#"if [ "$1" = --resume ] && [ "$2" = "{INBOX}" ]; then
echo deleted >> "$HOME/missing"
echo '{{"type":"result","is_error":true,"num_turns":0,"session_id":"{INBOX}","startup_failure_reason":"resume_target_not_found"}}'
exit 1
fi
case "$first:$1" in"#));
    for (host, script) in [("claude", claude), ("codex", codex)] {
        let f = Test::new(host, &script);
        let path = seed_map(&f, host, false);
        f.wait_for_turns();
        assert_eq!(
            fs::read_to_string(f.dir.join("missing")).unwrap(),
            "deleted\n"
        );
        let saved: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        let rows = saved["sessions"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["senderDid"], "did:key:zOther");
        assert_eq!(rows[0]["target"], "8c17a31f-78be-4c28-86aa-696ba643dd8f");
        assert_eq!(rows[1]["senderDid"], "did:key:zSender");
        assert_ne!(rows[1]["target"], INBOX);
        assert_eq!(
            fs::read_to_string(f.dir.join("acks"))
                .unwrap()
                .lines()
                .count(),
            2
        );
    }
}

fn stalled_grok_session(delegated: bool) -> (Test, PathBuf) {
    let script = NATIVE.replace(
        "case \"$*\" in",
        &format!(
            r#"case "$*" in *--resume\ {INBOX}) exec /bin/sleep 65;; esac
case "$*" in"#
        ),
    );
    let f = Test::new("grok", &script);
    if delegated {
        f.enable_delegation();
        let helper = fs::read_to_string(&f.helper)
            .unwrap()
            .replace("auto=false; body=SECOND", "auto=true; body=SECOND");
        file(&f.helper, &helper, 0o700);
    } else {
        history(&f);
    }
    let path = seed_map(&f, "grok", delegated);
    // Exercise the real 45 second startup deadline plus the usual delivery allowance.
    f.wait_for_turns_within(Duration::from_secs(57));
    (f, path)
}

#[test]
fn stalled_grok_resume_reopens_tool_free_chat_only() {
    let (f, path) = stalled_grok_session(false);
    let saved: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(saved["sessions"][0]["senderDid"], "did:key:zOther");
    assert_ne!(saved["sessions"][1]["target"], INBOX);
    assert_eq!(
        fs::read_to_string(f.dir.join("acks"))
            .unwrap()
            .lines()
            .count(),
        2
    );
}

#[test]
fn stalled_grok_resume_requests_review_without_restarting_delegated_work() {
    let (f, path) = stalled_grok_session(true);
    let saved: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(saved["sessions"][0]["target"], INBOX);
    assert!(!f.dir.join("acks").exists());
    assert!(!f.dir.join("frames").exists());
    let reply: Value = serde_json::from_slice(&fs::read(f.dir.join("replies")).unwrap()).unwrap();
    assert_eq!(reply["id"], FIRST);
    assert_eq!(reply["input_required"], true);
    assert_eq!(reply["kind"], "approval");
}
