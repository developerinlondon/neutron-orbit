//! Exercise the real CLI with a loopback Responses fixture and an empty HOME.
use super::*;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};

fn respond(mut stream: TcpStream) -> bool {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut buf = BufReader::new(&stream);
    let mut length = 0;
    for line in (&mut buf).lines().map_while(Result::ok) {
        if line.is_empty() {
            break;
        }
        if let Some(size) = line.to_lowercase().strip_prefix("content-length: ") {
            length = size.parse().unwrap();
        }
    }
    assert!((1..=1024 * 1024).contains(&length));
    let mut bytes = vec![0; length];
    buf.read_exact(&mut bytes).unwrap();
    let request = String::from_utf8(bytes).unwrap();
    assert!(request.contains("FIRST-SYNTHETIC"));
    let both = request.contains("SECOND-SYNTHETIC");
    let payload: Value = serde_json::from_str(&request).unwrap();
    let images = payload["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["content"].as_array())
        .flatten()
        .filter(|part| {
            part["type"] == "input_image"
                && part["image_url"]
                    .as_str()
                    .is_some_and(|url| url.starts_with("data:image/"))
        })
        .count();
    assert_eq!(images, if both { 2 } else { 1 });
    let answer = json!({"action":"complete","body":if both {"both"} else {"first"}});
    let item = json!({"id":"msg1","type":"message","role":"assistant","phase":"final_answer",
        "content":[{"type":"output_text","text":answer.to_string()}]});
    let events = [
        json!({"type":"response.created","response":{"id":"r1"}}),
        json!({"type":"response.output_item.added","output_index":0,"item":item}),
        json!({"type":"response.output_item.done","output_index":0,"item":item}),
        json!({"type":"response.completed","response":{"id":"r1","status":"completed","output":[item]}}),
    ];
    let body = events
        .iter()
        .map(|j| format!("data: {j}\n\n"))
        .collect::<String>();
    // The first HTTP request may be cancelled when the CLI receives the steer.
    if !both {
        std::thread::sleep(Duration::from_millis(500));
    }
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    both
}

#[test]
#[ignore = "requires ORBIT_CODEX_TEST_BIN pointing to a native Codex executable"]
fn real_cli_consumes_both_inputs_in_one_process() {
    let bin =
        PathBuf::from(std::env::var_os("ORBIT_CODEX_TEST_BIN").expect("missing Codex executable"));
    assert!(bin.is_absolute() && bin.is_file());
    let http = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", http.local_addr().unwrap());
    let script = format!(
        r#"#!/bin/sh
echo "$*" >> "$HOME/starts"
export CODEX_HOME="$HOME" TOKIO_WORKER_THREADS=1 RAYON_NUM_THREADS=1 PATH=/usr/bin:/bin
export OPENAI_BASE_URL={url}
exec "$HOME/client/codex" "$@"
"#
    );
    let f = Test::delegated_fixture("codex", &script);
    parts::attach(&f, json!([parts::image()]));
    fs::create_dir(f.dir.join("client")).unwrap();
    std::os::unix::fs::symlink(bin, f.dir.join("client/codex")).unwrap();
    file(
        &f.dir.join("config.toml"),
        &format!(
            r#"model = "gpt-5.4"
model_provider = "fake"
[model_providers.fake]
name="fake"
base_url="{url}"
wire_api="responses"
requires_openai_auth=false
"#
        ),
        0o600,
    );
    http.set_nonblocking(true).unwrap();
    let server = std::thread::spawn(move || {
        let end = Instant::now() + Duration::from_secs(12);
        while Instant::now() < end {
            if let Ok((stream, _)) = http.accept() {
                stream.set_nonblocking(false).unwrap();
                if respond(stream) {
                    return;
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("no model request contained both inputs");
    });
    f.wait_for_turns();
    server.join().unwrap();
    assert_eq!(
        fs::read_to_string(f.dir.join("starts")).unwrap().trim(),
        "app-server --stdio"
    );
    let reply: Value = serde_json::from_slice(&fs::read(f.dir.join("replies")).unwrap()).unwrap();
    assert_eq!(reply["body"], "both");
    let acks = fs::read_to_string(f.dir.join("acks")).unwrap();
    assert!(acks.contains(FIRST) && acks.contains(SECOND));
}
