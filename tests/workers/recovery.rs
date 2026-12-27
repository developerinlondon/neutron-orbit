use super::*;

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
