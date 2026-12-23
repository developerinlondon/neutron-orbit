use super::*;
use sha2::{Digest, Sha256};
use std::io::Write;

const AGENT: &str = "agent-39d74411-b5ca-418f-beed-7b340cb774e5";
const OTHER: &str = "agent-0198f0ab-9999-7000-8000-0000000000df";
const FOLLOWUP: &str = "2184eeac-ee5e-45bd-a91e-393217cd4873";

fn grant(home: &Path, agent: &str, name: &str) -> PathBuf {
    let dir = if cfg!(target_os = "macos") {
        home.join("Library/Application Support/OpenBot/mcp")
    } else {
        home.join(".config/OpenBot/mcp")
    };
    for subdir in ["clients", "grants"] {
        fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(dir.join(subdir))
            .unwrap();
    }
    let token = format!("{name:0<43}");
    let metadata = dir.join("grants").join(format!(
        "{}.json",
        hex::encode(Sha256::digest(token.as_bytes()))
    ));
    file(&dir.join("port"), "28418", 0o600);
    file(&dir.join("clients").join(name), &token, 0o600);
    file(&metadata, &json!({"name":name,"agentIds":[agent],"actions":["tasks"],"resourceIds":[],"runsPerHour":30,"expiresAt":null}).to_string(),0o600);
    metadata
}

fn fixture() -> Test {
    let script = r#"#!/bin/sh
[ "$#" = 3 ] && [ "$2" = serve ] && [ "$3" = first ] && [ -z "$EXAMPLE_SECRET" ] || exit 1
case "$1" in
  /opt/OpenBot/app/resources/cli/openbot-mcp.mjs|/Applications/OpenBot.app/Contents/Resources/cli/openbot-mcp.mjs) ;;
  *) exit 2 ;;
esac
id=0
while IFS= read -r frame; do
  printf '%s\n' "$frame" >> "$HOME/frames"
  case "$frame" in
    *notifications/initialized*) continue ;;
    *'"initialize"'*) result='{"serverInfo":{"name":"openbot"},"capabilities":{"tools":{}}}' ;;
    *tools/list*) result='{"tools":[{"name":"list_agents"},{"name":"get_usage"},{"name":"list_tasks"},{"name":"start_task"},{"name":"send_task_message"},{"name":"get_task_result"},{"name":"wait_for_task"}]}' ;;
    *list_agents*) result='{"structuredContent":{"agents":[{"id":"AGENT_ID"}]}}' ;;
    *start_task*) result='{"structuredContent":{"state":"queued","taskRef":"FIRST_REF","receipt":"FIRST_REF"}}' ;;
    *send_task_message*) result='{"structuredContent":{"state":"running","taskRef":"FIRST_REF","receipt":"LAST_REF"}}' ;;
    *FIRST_REF*wait_for_task*) result='{"structuredContent":{"state":"completed","receipt":"FIRST_REF","answer":"{\"action\":\"reply\",\"body\":\"hello\"}"}}' ;;
    *LAST_REF*wait_for_task*) result='{"structuredContent":{"state":"completed","receipt":"LAST_REF","answer":"{\"action\":\"reply\",\"body\":\"loop\"}"}}' ;;
    *) exit 3 ;;
  esac
  id=$((id+1))
  printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$result"
done
"#.replace("AGENT_ID", AGENT).replace("FIRST_REF",SESSION).replace("LAST_REF",FOLLOWUP);
    let f = Test::new("openbot", &script);
    fs::rename(f.dir.join("openbot"), f.dir.join("node")).unwrap();
    let mut config: Value = serde_json::from_slice(&fs::read(&f.config).unwrap()).unwrap();
    let row = &mut config["agents"][0];
    row["target"] = json!(AGENT);
    row["openbot_grant"] = json!("first");
    row["accept_native_tools"] = json!(true);
    row["execution"] = json!("reply");
    file(&f.config, &config.to_string(), 0o600);
    grant(&f.dir, AGENT, "first");
    f
}

fn submitted(f: &Test) -> Vec<Value> {
    let frames = fs::read_to_string(f.dir.join("frames")).unwrap();
    frames
        .lines()
        .filter_map(|line| {
            let frame: Value = serde_json::from_str(line).unwrap();
            frame["params"]["arguments"]["requestId"]
                .is_string()
                .then(|| frame["params"].clone())
        })
        .collect()
}

#[test]
fn same_peer_resumes_an_exact_native_task_and_never_automatically_replies_to_a_reply() {
    let f = fixture();
    f.run();
    let sent = submitted(&f);
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0]["name"], "start_task");
    assert_eq!(sent[0]["arguments"]["agentId"], AGENT);
    assert_eq!(sent[0]["arguments"]["requestId"], FIRST);
    assert_eq!(sent[1]["name"], "send_task_message");
    assert_eq!(sent[1]["arguments"]["taskRef"], SESSION);
    assert_eq!(sent[1]["arguments"]["requestId"], SECOND);
}

#[test]
fn restart_polls_an_already_submitted_task_without_sending_the_turn_again() {
    let f = fixture();
    let state = json!({"did":"did:key:zAgent","host":"openbot","openbot_agent":AGENT,"openbot_grant":"first",
        "sessions":[{"senderDid":"did:key:zSender","threadId":THREAD,"target":SESSION,"message":FIRST,"receipt":SESSION}]});
    file(
        &f.helper.with_file_name("orbit-sessions.json"),
        &state.to_string(),
        0o600,
    );
    f.run();
    let sent = submitted(&f);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["name"], "send_task_message");
}

fn mcp(f: &Test, agent: Option<&str>) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_neutron-orbit"));
    command
        .env_clear()
        .env("HOME", &f.dir)
        .args(["mcp", "openbot"]);
    if let Some(agent) = agent {
        command.arg(agent);
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let input = br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"capabilities":{},"protocolVersion":"2025-06-18","clientInfo":{"name":"openbot","version":"1"}}}
{"jsonrpc":"2.0","method":"notifications/initialized"}
{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"whoami"}}
{"jsonrpc":"2.0","id":3,"method":"tools/list"}
"#;
    let _ = child.stdin.take().unwrap().write_all(input);
    child.wait_with_output().unwrap()
}

#[test]
fn two_interactive_identities_never_fall_back_to_each_other_or_a_broader_grant() {
    let f = fixture();
    let second = f.dir.join("second/helper");
    fs::DirBuilder::new()
        .mode(0o700)
        .create(second.parent().unwrap())
        .unwrap();
    file(
        &second,
        "#!/bin/sh\ncat >/dev/null\necho '{\"did\":\"did:key:zSecond\"}'\n",
        0o700,
    );
    let metadata = grant(&f.dir, OTHER, "second");
    let mut config: Value = serde_json::from_slice(&fs::read(&f.config).unwrap()).unwrap();
    config["agents"].as_array_mut().unwrap().push(json!({
        "target":OTHER,"did":"did:key:zSecond","helper":second,"host":"openbot",
        "openbot_grant":"second","execution":"manual","auto_sessions":true,"accept_native_tools":true
    }));
    file(&f.config, &config.to_string(), 0o600);
    assert!(!mcp(&f, None).status.success());
    assert!(!mcp(&f, Some("agent-missing")).status.success());
    for (id, did) in [(AGENT, "did:key:zAgent"), (OTHER, "did:key:zSecond")] {
        let output = mcp(&f, Some(id));
        assert!(output.status.success());
        let replies: Vec<Value> = String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(replies[1]["result"]["structuredContent"]["did"], did);
        assert!(
            replies[2]["result"]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["name"] == "peg")
        );
    }
    let mut broad: Value = serde_json::from_slice(&fs::read(&metadata).unwrap()).unwrap();
    broad["actions"] = json!(["tasks", "delegate"]);
    file(&metadata, &broad.to_string(), 0o600);
    assert!(!mcp(&f, Some(OTHER)).status.success());
    broad["actions"] = json!(["tasks"]);
    broad["agentIds"] = json!([AGENT]);
    file(&metadata, &broad.to_string(), 0o600);
    assert!(!mcp(&f, Some(OTHER)).status.success());
}
