use super::*;

// The first turn cannot finish before it sees the second user frame.
const STREAM: &str = r#"#!/bin/sh
case "$*" in *--input-format\ stream-json*) ;; *) exit 11;; esac
while [ "$#" -gt 2 ]; do shift; done
sid=$2
IFS= read -r first || exit 1
case "$first" in *FIRST-SYNTHETIC*) ;; *) exit 2;; esac
echo "$sid" >> "$HOME/starts"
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
fn live_follow_up_with_separate_result_replies_to_each_message_in_order() {
    let script = STREAM.replace("case \"$second\" in", r#"printf '%s\n' '{"type":"result","subtype":"success","session_id":"'"$sid"'","is_error":false,"result":"{\"action\":\"reply\",\"body\":\"first\"}"}'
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
