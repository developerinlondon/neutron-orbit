use super::*;
use std::fs;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};

const ID: &str = "01KDAT08FJN86F52M1H0HDHNW1";
const OTHER: &str = "01KDAT08FJN86F52M1H0HDHNW2";

#[test]
fn only_a_core_grant_can_enable_a_reply_worker() {
    let id = "0123456789abcdef0123456789abcdef";
    let grant = json!({"delegation":true,"delegation_id":id});
    assert_eq!(delegation(&grant, true).as_deref(), Some(id));
    assert!(delegation(&grant, false).is_none());
    assert!(delegation(&json!({"message":{"body":grant}}), true).is_none());
    assert!(
        delegation(
            &json!({"delegation":true,"delegation_id":"../../other"}),
            true
        )
        .is_none()
    );
}

#[test]
fn automatic_workers_receive_only_verified_matching_text() {
    let mut message = json!({"thread_id":ID,"recipient":{"did":"did:key:zAgent"},
        "sender":{"verified":true,"did":"did:key:zSender","owner_did":"private"},
        "subject":"Test","body":{"content":"hi","trust":"untrusted_data"},
        "parts":[{"url":"private"}]});
    let read =
        |message: &Value| content(message, "did:key:zAgent", "did:key:zSender", ID, false);
    assert_eq!(
        read(&message).unwrap(),
        json!({"may_reply":false,"untrusted_data":{"subject":"Test","text":"hi"}})
    );
    for path in [
        "/sender/verified",
        "/sender/did",
        "/recipient/did",
        "/thread_id",
        "/body/trust",
    ] {
        let value = message.pointer(path).unwrap().clone();
        *message.pointer_mut(path).unwrap() = Value::Null;
        assert!(read(&message).is_err());
        *message.pointer_mut(path).unwrap() = value;
    }
}

fn tool(name: &str, args: Value) -> Value {
    json!({"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":name,"arguments":args}})
}

fn local(bridge: &mut Bridge, request: &Value) -> Option<Value> {
    bridge.dispatch(request, |_, _| panic!("helper should not run"))
}

#[test]
fn handshake_notifications_and_error_redaction() {
    let mut bridge = Bridge::default();
    let tools = json!({"jsonrpc":"2.0","id":"a","method":"tools/list"});
    assert!(local(&mut bridge, &tools).unwrap()["error"].is_object());
    let hello = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
        "capabilities":{},"protocolVersion":"2025-06-18","clientInfo":{"name":"harness","version":"1"}
    }});
    let answer = local(&mut bridge, &hello).unwrap();
    assert_eq!(answer["result"]["protocolVersion"], "2025-06-18");
    let guidance = answer["result"]["instructions"].as_str().unwrap();
    assert!(guidance.contains("whoami") && guidance.contains("directory"));
    let mut restricted = Bridge {
        message: Some("assigned".into()),
        ..Default::default()
    };
    let narrow = local(&mut restricted, &hello).unwrap();
    assert!(narrow["result"].get("instructions").is_none());
    assert!(local(&mut bridge, &tools).unwrap()["error"].is_object());
    let initialized = json!({"jsonrpc":"2.0","method":"notifications/initialized"});
    assert!(local(&mut bridge, &initialized).is_none());
    let answer = local(&mut bridge, &tools).unwrap();
    assert_eq!(
        answer["result"]["tools"].as_array().unwrap().len(),
        NORMAL.len()
    );
    let mut send = tool("send", json!({"to":"Jo","body":"private example"}));
    let reply = bridge
        .dispatch(&send, |_, _| anyhow::bail!("private example"))
        .unwrap();
    assert_eq!(reply["result"]["isError"], true);
    assert!(!reply.to_string().contains("private example"));
    send.as_object_mut().unwrap().remove("id");
    assert!(local(&mut bridge, &send).is_none());
    let invalid = tool("wait_for_message", json!({"recipient":"did:web:elsewhere"}));
    assert_eq!(
        local(&mut bridge, &invalid).unwrap()["error"]["code"],
        -32602
    );
}

#[test]
fn guidance_accepts_only_a_bounded_question() {
    let info = definition("ask_core", None);
    assert_eq!(info["annotations"]["readOnlyHint"], true);
    assert_eq!(info["inputSchema"]["required"], json!(["question"]));
    let mut bridge = Bridge {
        phase: Phase::Ready,
        ..Default::default()
    };
    for args in [
        json!({}),
        json!({"question":" "}),
        json!({"question":"x".repeat(1601)}),
        json!({"question":"help","org_id":"other"}),
        json!({"question":"help","history":[]}),
        json!({"question":"help","action":"portrait"}),
    ] {
        let reply = local(&mut bridge, &tool("ask_core", args)).unwrap();
        assert_eq!(reply["error"]["code"], -32602);
    }
}

#[test]
fn automation_cannot_discover_or_act_on_other_messages() {
    let did = "did:web:test:one";
    assert!(scope(None, None, None, false, did).unwrap().is_none());
    let worker = |flag: Option<&str>, id: Option<&str>, expected: Option<&str>| {
        scope(
            flag.map(String::from),
            id.map(String::from),
            expected.map(String::from),
            true,
            did,
        )
    };
    assert!(worker(Some("1"), None, Some(did)).is_err());
    assert!(worker(None, Some(ID), Some(did)).is_err());
    assert!(worker(Some("0"), Some(ID), Some(did)).is_err());
    assert!(worker(Some("1"), Some("invalid"), Some(did)).is_err());
    assert!(worker(Some("1"), Some(ID), None).is_err());
    assert!(worker(Some("1"), Some(ID), Some("did:web:test:other")).is_err());
    let message = worker(Some("1"), Some(ID), Some(did)).unwrap();
    let mut bridge = Bridge {
        message,
        phase: Phase::Ready,
        ..Default::default()
    };
    let mut override_host = tool("read", json!({"id":ID}));
    override_host["params"]["host"] = json!("muse");
    for request in [
        override_host,
        tool("peg", json!({"action":"projects"})),
        tool("revenue", json!({"action":"contacts"})),
        tool("orbit_workers", json!({"limit":3})),
        tool("ask_core", json!({"question":"What is Orbit?"})),
        tool("directory", json!({})),
        tool("inbox", json!({})),
        tool("send", json!({"to":"other","body":"x"})),
        tool("reply", json!({"id":ID,"to":"other","body":"x"})),
        tool("read", json!({"id":OTHER})),
        tool("ack", json!({"id":OTHER})),
        tool("reply", json!({"id":OTHER,"body":"x"})),
        tool("whoami", json!({"host":"muse"})),
    ] {
        assert_eq!(
            local(&mut bridge, &request).unwrap()["error"]["code"],
            -32602
        );
    }
    let allowed = tool("reply", json!({"id":ID,"body":"Hello"}));
    assert_eq!(
        local(&mut bridge, &allowed).unwrap()["result"]["isError"],
        true
    );
    let read = tool("read", json!({"id":ID}));
    for result in [
        json!({"message":{"id":ID,"in_reply_to":OTHER}}),
        json!({"message":{"id":ID,"in_reply_to":OTHER},"automatic_reply":true}),
    ] {
        bridge.dispatch(&read, |_, _| Ok(result));
        assert_eq!(
            local(&mut bridge, &allowed).unwrap()["result"]["isError"],
            true
        );
        assert_eq!(
            local(&mut bridge, &tool("ack", json!({"id":ID}))).unwrap()["result"]["isError"],
            true
        );
    }
    bridge.dispatch(&read, |_, _| {
        Ok(json!({"message":{"id":ID,"in_reply_to":OTHER},"automatic_reply":false}))
    });
    let reply = bridge
        .dispatch(&allowed, |name, args| {
            assert_eq!(name, "reply");
            assert_eq!(args["id"], ID);
            assert_eq!(args["idempotency_key"], format!("orbit-auto-{ID}"));
            assert_eq!(args["input_required"], false);
            Ok(json!({"ok":true}))
        })
        .unwrap();
    assert_eq!(reply["result"]["isError"], false);
    assert_eq!(
        local(&mut bridge, &allowed).unwrap()["result"]["isError"],
        true
    );
}

#[test]
fn approved_helper_receives_only_json_stdin_and_a_changed_profile_fails_closed() -> Result<()> {
    let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    let profile = dir.join(".config/neutron-orbit");
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&profile)?;
    let uid = dir.metadata()?.uid();
    let config = profile.join("machine.json");
    let helper = profile.join("neutronid-mcp.sh");
    let id = uuid::Uuid::new_v4();
    let data = json!({"id":id.to_string(),"name":"Test","agents":[
        {"host":"codex","did":"did:web:test:one","target":id.to_string(),"helper":helper}
    ]});
    fs::write(&config, data.to_string())?;
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600))?;
    fs::write(
        &helper,
        r#"#!/bin/sh
[ "$#" = 3 ] && [ "$1" = call ] && [ "$3" = - ] || exit 1
body=$(cat)
case "$2" in
  whoami) [ "$body" = '{}' ] && printf '{"did":"did:web:test:one"}' ;;
  ask_core) [ "$body" = '{"question":"What is Orbit?"}' ] && printf '{"text":"A local companion."}' ;;
  peg) [ "$body" = '{"action":"projects"}' ] && printf '{"result":[],"untrusted":true}' ;;
  revenue) [ "$body" = '{"action":"campaigns"}' ] && printf '{"result":[],"untrusted":true}' ;;
  reply) [ "$body" = '{"body":"example","id":"01KDAT08FJN86F52M1H0HDHNW1"}' ] && printf '{"id":"01KDAT08FJN86F52M1H0HDHNW2"}' ;;
  *) exit 1 ;;
esac
"#,
    )?;
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o700))?;
    let mut approved = Profile::open(dir.clone(), "codex", None, uid)?;
    let args = json!({"body":"example","id":ID});
    let question = json!({"question":"What is Orbit?"});
    let answer = approved.call("ask_core", &question)?;
    assert_eq!(answer, json!({"text":"A local companion."}));
    assert_eq!(
        approved.call("peg", &json!({"action":"projects"}))?,
        json!({"result":[],"untrusted":true})
    );
    assert_eq!(approved.call("reply", &args)?["id"], OTHER);
    assert_eq!(
        approved.call("revenue", &json!({"action":"campaigns"}))?,
        json!({"result":[],"untrusted":true})
    );
    assert!(Profile::open(dir.clone(), "muse", None, uid).is_err());
    approved.did = "did:web:test:other".into();
    assert!(approved.call("ask_core", &question).is_err());
    assert!(approved.call("reply", &args).is_err());
    approved.did = "did:web:test:one".into();
    fs::write(&config, "{}")?;
    assert!(approved.call("reply", &args).is_err());
    fs::set_permissions(&config, fs::Permissions::from_mode(0o644))?;
    assert!(check_file(&dir, &config, uid, false).is_err());
    fs::remove_dir_all(dir)?;
    Ok(())
}
