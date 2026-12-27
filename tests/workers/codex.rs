use super::*;

// Require the second input before producing a result. A serialized worker
// cannot accidentally pass the steering test by racing the inbox listener.
pub(super) const SERVER: &str = r#"#!/bin/sh
[ "$*" = "app-server --stdio" ] || exit 1
sid=0198f0ab-9999-7000-8000-0000000000df
IFS= read -r line || exit 2
case "$line" in *initialize*) ;; *) exit 3;; esac
echo '{"id":1,"result":{"userAgent":"fixture"}}'
IFS= read -r line || exit 4
case "$line" in *initialized*) ;; *) exit 5;; esac
IFS= read -r line || exit 6
printf '%s\n' "$line" >> "$HOME/starts"
case "$line" in
    *thread/start*) turn=first;;
    *thread/resume*"$sid"*) turn=second;;
    *) exit 7;;
esac
echo '{"id":2,"result":{"thread":{"id":"'"$sid"'"},"sandbox":{"type":"dangerFullAccess"},"approvalPolicy":"never"}}'
IFS= read -r line || exit 8
case "$turn:$line" in
    first:*turn/start*FIRST-SYNTHETIC*|second:*turn/start*SECOND-SYNTHETIC*) ;;
    *) exit 9;;
esac
echo '{"id":3,"result":{"turn":{"id":"'"$turn"'","status":"inProgress"}}}'
if [ "$turn" = first ]; then
    IFS= read -r line || exit 10
    printf '%s\n' "$line" >> "$HOME/injected"
    echo '{"id":4,"result":{"turnId":"first"}}'
    uuid=$(printf '%s\n' "$line" | /usr/bin/sed 's/.*"clientUserMessageId":"\([^"]*\)".*/\1/')
    echo '{"method":"item/completed","params":{"threadId":"'"$sid"'","turnId":"first","item":{"type":"userMessage","clientId":"'"$uuid"'"}}}'
fi
printf '%s\n' '{"method":"item/completed","params":{"threadId":"'"$sid"'","turnId":"'"$turn"'","item":{"type":"agentMessage","phase":"final_answer","text":"{\"action\":\"complete\",\"body\":\"done\"}"}}}'
echo '{"method":"turn/completed","params":{"threadId":"'"$sid"'","turn":{"id":"'"$turn"'","status":"completed"}}}'
"#;

#[test]
fn steer_only_the_running_delegated_turn_and_ack_both_after_one_answer() {
    let f = Test::delegated_fixture("codex", SERVER);
    f.wait_for_turns();
    let frame: Value = serde_json::from_slice(&fs::read(f.dir.join("injected")).unwrap()).unwrap();
    assert_eq!(frame["method"], "turn/steer");
    assert_eq!(frame["params"]["threadId"], SESSION);
    assert_eq!(frame["params"]["expectedTurnId"], "first");
    let input = &frame["params"]["input"][0];
    assert_eq!(input["type"], "text");
    assert!(input["text"].as_str().unwrap().contains("SECOND-SYNTHETIC"));
    assert!(!frame.to_string().contains("UNTRUSTED"));
    for path in ["starts", "replies"] {
        assert_eq!(
            fs::read_to_string(f.dir.join(path))
                .unwrap()
                .lines()
                .count(),
            1
        );
    }
    let acks = fs::read_to_string(f.dir.join("acks")).unwrap();
    assert!(acks.contains(FIRST) && acks.contains(SECOND));
}

#[test]
fn rejected_or_unconfirmed_steering_leaves_a_second_delivery_for_the_same_thread() {
    for response in [
        r#"{"id":4,"error":{"code":-32600,"message":"turn closed"}}"#,
        r#"{"id":4,"result":{"turnId":"wrong"}}"#,
        r#"{"method":"unrelated"}"#,
    ] {
        let script = SERVER.replace(r#"{"id":4,"result":{"turnId":"first"}}"#, response);
        let f = Test::delegated_fixture("codex", &script);
        f.wait_for_turns();
        let starts = fs::read_to_string(f.dir.join("starts")).unwrap();
        assert_eq!(starts.lines().count(), 2);
        let resume = starts.lines().last().unwrap();
        assert!(resume.contains("thread/resume") && resume.contains(SESSION));
        let replies = fs::read_to_string(f.dir.join("replies")).unwrap();
        assert_eq!(replies.lines().count(), 2);
        assert!(replies.lines().last().unwrap().contains(SECOND));
    }
}

#[test]
fn matching_turn_without_the_consumed_message_id_cannot_acknowledge_the_follow_up() {
    let f = Test::delegated_fixture("codex", &SERVER.replace("$uuid", "different"));
    f.wait_for_turns();
    assert_eq!(
        fs::read_to_string(f.dir.join("replies"))
            .unwrap()
            .lines()
            .count(),
        2
    );
}

#[test]
fn lost_deferred_task_requests_review_and_never_resubmits_work() {
    let script = SERVER.replace(r#"\"complete\",\"body\":\"done\""#, r#"\"pending\""#);
    let f = Test::delegated_fixture("codex", &script);
    f.stop_after_deferral();
    let helper = fs::read_to_string(&f.helper)
        .unwrap()
        .replace("auto=false; body=SECOND", "auto=true; body=SECOND");
    file(&f.helper, &helper, 0o700);
    let script=SERVER.replace("case \"$line\" in\n    *thread/start*", &format!(r#"echo '{{"id":2,"error":{{"code":-32600,"message":"no rollout found for thread id {SESSION}"}}}}'
if IFS= read -r more; then echo unexpected >> "$HOME/replayed"; fi
exit
case "$line" in
    *thread/start*"#));
    file(&f.dir.join("codex"), &script, 0o700);
    f.wait_for_turns();
    let starts = fs::read_to_string(f.dir.join("starts")).unwrap();
    assert_eq!(starts.lines().count(), 2);
    assert!(starts.lines().last().unwrap().contains("thread/resume"));
    assert!(!f.dir.join("replayed").exists() && !f.dir.join("acks").exists());
    let reply: Value = serde_json::from_slice(&fs::read(f.dir.join("replies")).unwrap()).unwrap();
    assert_eq!(reply["input_required"], true);
    assert_eq!(reply["id"], FIRST);
}
