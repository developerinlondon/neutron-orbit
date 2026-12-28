use super::*;
use std::io::Write;

const CAPTURE: &str = r#"#!/bin/sh
echo "$*" >> "$HOME/frames"
echo '{"status":"accepted"}'
"#;

fn fixture(host: &str) -> Test {
    let test = Test::new(host, CAPTURE);
    file(&test.dir.join("task-reply"), "yes", 0o600);
    let helper = fs::read_to_string(&test.helper)
        .unwrap()
        .replace("first_tool", "send")
        .replace(
            "if [ \"$2\" = read ]; then",
            r#"if [ "$2" = send ]; then cat "$HOME/receipt"; exit; fi
if [ "$2" = read ]; then"#,
        )
        .replace(
            "task=false",
            r#"while [ ! -f "$HOME/ready" ]; do /bin/sleep 0.02; done
task=false"#,
        );
    file(&test.helper, &helper, 0o700);
    test
}

fn send(test: &Test, host: &str, meta: Value, duplicate: bool) {
    let receipt = json!({"recipient_did":"did:key:zSender","id":THREAD,
        "thread_id":THREAD,"state":"queued","duplicate":duplicate});
    file(&test.dir.join("receipt"), &receipt.to_string(), 0o600);
    let mut child = Command::new(env!("CARGO_BIN_EXE_neutron-orbit"))
        .env_clear()
        .env("HOME", &test.dir)
        .args(["mcp", host])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    for mut frame in [
        json!({"id":1,"method":"initialize","params":{"capabilities":{},"protocolVersion":"2025-06-18","clientInfo":{"name":host,"version":"1"}}}),
        json!({"method":"notifications/initialized"}),
        json!({"id":2,"method":"tools/call","params":{"name":"send","_meta":meta,
            "arguments":{"to":"Peer","kind":"task","body":INBOX}}}),
    ] {
        frame["jsonrpc"] = json!("2.0");
        writeln!(input, "{frame}").unwrap();
    }
    drop(input);
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    let last = out
        .stdout
        .split(|b| *b == b'\n')
        .filter(|s| !s.is_empty())
        .next_back()
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(last).unwrap()["result"]["structuredContent"],
        receipt
    );
}

#[test]
fn live_listener_routes_first_reply_to_sender_and_duplicate_send_cannot_move_it() {
    let test = fixture("codex");
    std::thread::scope(|threads| {
        threads.spawn(|| test.wait_for_turns());
        let deadline = Instant::now() + Duration::from_secs(8);
        while !test.dir.join("waits").exists() {
            assert!(Instant::now() < deadline, "listener did not start");
            std::thread::sleep(Duration::from_millis(20));
        }
        send(&test, "codex", json!({"threadId":SESSION}), false);
        send(&test, "codex", json!({"threadId":INBOX}), true);
        file(&test.dir.join("ready"), "yes", 0o600);
    });
    let frames = fs::read_to_string(test.dir.join("frames")).unwrap();
    assert_eq!(frames.matches(SESSION).count(), 2);
    assert!(!frames.contains(INBOX));
    assert!(frames.contains(FIRST) && frames.contains(SECOND));
    assert!(!test.dir.join("reads").exists());
}

#[test]
fn missing_or_invalid_origin_leaves_replies_unread_and_never_opens_a_worker() {
    for host in ["codex", "muse"] {
        let test = fixture(host);
        send(&test, host, json!({}), false);
        send(&test, host, json!({"threadId":"invalid"}), false);
        file(&test.dir.join("ready"), "yes", 0o600);
        test.wait_for_turns();
        for name in [
            "frames",
            "reads",
            "acks",
            "replies",
            "profile/orbit-threads.json",
        ] {
            assert!(!test.dir.join(name).exists(), "{host} created {name}");
        }
    }
}
