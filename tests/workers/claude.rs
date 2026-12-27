use super::*;

// The first turn cannot finish before it sees the second user frame.
pub(super) const STREAM: &str = r#"#!/bin/sh
case "$*" in *--input-format\ stream-json*) ;; *) exit 11;; esac
while [ "$#" -gt 2 ]; do shift; done
sid=$2
IFS= read -r first || exit 1
case "$first" in *FIRST-SYNTHETIC*) ;; *) exit 2;; esac
echo "$sid" >> "$HOME/starts"
echo '{"type":"command_lifecycle","session_id":"'"$sid"'"}'
echo '{"type":"system","subtype":"init","session_id":"'"$sid"'","tools":[],"mcp_servers":[],"permissionMode":"dontAsk"}'
IFS= read -r second || exit 3
case "$second" in *SECOND-SYNTHETIC*) ;; *) exit 4;; esac
printf '%s\n' "$second" >> "$HOME/injected"
uuid=${second##*\"uuid\":\"}
uuid=${uuid%%\"*}
printf '%s\n' '{"type":"result","subtype":"success","session_id":"'"$sid"'","user_message_uuids":["'"$uuid"'"],"is_error":false,"result":"{\"action\":\"reply\",\"body\":\"both\"}"}'
"#;

#[test]
fn live_follow_up_joins_the_running_turn_and_gets_one_combined_answer() {
    let f = Test::new("claude", STREAM);
    f.wait_for_turns();
    assert_eq!(
        fs::read_to_string(f.dir.join("starts"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    let frame: Value = serde_json::from_slice(&fs::read(f.dir.join("injected")).unwrap()).unwrap();
    assert_eq!(frame["type"], "user");
    assert_eq!(frame["message"]["role"], "user");
    assert!(!frame.to_string().contains("UNTRUSTED"));
    let replies = fs::read_to_string(f.dir.join("replies")).unwrap();
    assert_eq!(replies.lines().count(), 1);
    assert!(replies.contains("both"));
    let acks = fs::read_to_string(f.dir.join("acks")).unwrap();
    assert!(acks.contains(FIRST) && acks.contains(SECOND));
}

#[test]
fn a_second_authorized_task_can_join_the_same_delegation() {
    let script = STREAM
        .replace(r#""tools":[]"#, r#""tools":["Read"]"#)
        .replace("dontAsk", "bypassPermissions")
        .replace("reply", "complete");
    let f = Test::delegated_fixture("claude", &script);
    f.wait_for_turns();
    assert_eq!(
        fs::read_to_string(f.dir.join("starts"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    let acks = fs::read_to_string(f.dir.join("acks")).unwrap();
    assert!(acks.contains(FIRST) && acks.contains(SECOND));
    assert!(!f.helper.with_file_name("orbit-sessions.json").exists());
}

#[test]
fn live_follow_up_with_separate_result_replies_to_each_message_in_order() {
    let script = STREAM.replace("case \"$second\" in", r#"printf '%s\n' '{"type":"result","subtype":"success","session_id":"'"$sid"'","is_error":false,"result":"{\"action\":\"reply\",\"body\":\"first\"}"}'
echo '{"type":"command_lifecycle","session_id":"'"$sid"'"}'
echo '{"type":"system","subtype":"init","session_id":"'"$sid"'","tools":[],"mcp_servers":[],"permissionMode":"dontAsk"}'
case "$second" in"#);
    let f = Test::new("claude", &script);
    f.wait_for_turns();
    let replies = fs::read_to_string(f.dir.join("replies")).unwrap();
    let ids: Vec<_> = replies
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap()["id"].clone())
        .collect();
    assert_eq!(ids, vec![json!(FIRST), json!(SECOND)]);
}

#[test]
fn no_confirmation_resumes_the_follow_up_while_inbox_wait_is_open() {
    // The CLI consumed the input, but its result did not name the second UUID.
    let script = STREAM.replace("printf '%s\\n' '{", "uuid=wrong; printf '%s\\n' '{");
    let script = script.replace("case \"$first\" in", r#"case "$first" in *SECOND-SYNTHETIC*)
echo "$sid" >> "$HOME/starts"
echo '{"type":"system","subtype":"init","session_id":"'"$sid"'","tools":[],"mcp_servers":[],"permissionMode":"dontAsk"}'
printf '%s\n' '{"type":"result","subtype":"success","session_id":"'"$sid"'","is_error":false,"result":"{\"action\":\"reply\",\"body\":\"second\"}"}'
exit;;
esac
case "$first" in"#);
    let f = Test::new("claude", &script);
    let helper = fs::read_to_string(&f.helper).unwrap().replace(
        &format!("*{SECOND}*) echo"),
        &format!(
            r#"*{SECOND}*) for i in 1 2 3 4 5 6 7 8 9 10; do
            [ -s "$HOME/profile/orbit.json" ] && break
            /bin/sleep 0.5
        done
        echo"#
        ),
    );
    file(&f.helper, &helper, 0o700);
    let start = Instant::now();
    f.wait_for_turns();
    assert!(start.elapsed() < Duration::from_secs(4));
    let starts = fs::read_to_string(f.dir.join("starts")).unwrap();
    assert_eq!(starts.lines().count(), 2);
    assert_eq!(starts.lines().next(), starts.lines().last());
    assert!(
        fs::read_to_string(f.dir.join("replies"))
            .unwrap()
            .contains("second")
    );
}

#[test]
fn chat_after_delegation_sees_shared_history_but_never_enters_privileged_worker() {
    let script = r#"#!/bin/sh
mode=dontAsk
tools='[]'
case "$*" in *bypassPermissions*) mode=bypassPermissions; tools='["Read"]';; esac
while [ "$#" -gt 2 ]; do shift; done
sid=$2
IFS= read -r first || exit 1
echo "$sid" >> "$HOME/starts"
echo '{"type":"system","subtype":"init","session_id":"'"$sid"'","tools":'"$tools"',"mcp_servers":[],"permissionMode":"'"$mode"'"}'
if [ "$mode" = bypassPermissions ]; then
    for i in 1 2 3 4 5 6 7 8 9 10; do
        [ -f "$HOME/second-read" ] && break
        /bin/sleep 0.1
    done
    printf '%s\n' '{"type":"result","subtype":"success","session_id":"'"$sid"'","is_error":false,"result":"{\"action\":\"complete\",\"body\":\"ok\"}"}'
    if IFS= read -r unwanted; then echo failed > "$HOME/privileged"; fi
else
    case "$first" in *history*blue*lantern*SECOND-SYNTHETIC*) ;; *) exit 2;; esac
    printf '%s\n' '{"type":"result","subtype":"success","session_id":"'"$sid"'","is_error":false,"result":"{\"action\":\"reply\",\"body\":\"blue lantern\"}"}'
fi
"#;
    let f = Test::new("claude", script);
    let helper = fs::read_to_string(&f.helper).unwrap()
        .replace("if [ \"$2\" = read ]; then", &format!(r#"if [ "$2" = read_thread ]; then
echo '{{"thread_id":"{THREAD}","messages":[{{"id":"{FIRST}","kind":"task","thread_id":"{THREAD}","sender_did":"did:key:zSender","recipient_did":"did:key:zAgent","body":{{"trust":"untrusted_data","content":"blue lantern","truncated":false}}}},{{"id":"{SECOND}","thread_id":"{THREAD}","sender_did":"did:key:zSender","recipient_did":"did:key:zAgent"}}]}}'
exit
fi
if [ "$2" = read ]; then"#))
        .replace("auto=false; body=FIRST", "grant=true; auto=false; body=FIRST")
        .replace("auto=false; body=SECOND", "echo read > \"$HOME/second-read\"; grant=false; auto=false; body=SECOND")
        .replace(r#"{"message":{"id":"#, &format!(r#"{{"delegation":'"$grant"',"delegation_id":"0123456789abcdef0123456789abcdef","message":{{"in_reply_to":"{FIRST}","id":"#));
    file(&f.helper, &helper, 0o700);
    f.wait_for_turns();
    assert!(!f.dir.join("privileged").exists());
    let starts = fs::read_to_string(f.dir.join("starts")).unwrap();
    assert_ne!(starts.lines().next(), starts.lines().last());
    assert!(
        fs::read_to_string(f.dir.join("replies"))
            .unwrap()
            .contains("blue lantern")
    );
}
