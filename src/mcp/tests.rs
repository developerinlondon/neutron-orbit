use super::*;
use std::fs;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};

const ID: &str = "01KDAT08FJN86F52M1H0HDHNW1";
const OTHER: &str = "01KDAT08FJN86F52M1H0HDHNW2";

#[test]
fn restricted_history_includes_only_earlier_visible_messages_between_this_pair() {
    let event = json!({"messageId":OTHER,"threadId":ID,"senderDid":"did:key:zPeer"});
    let row = json!({"id":ID,"thread_id":ID,"sender_did":"did:key:zPeer",
        "recipient_did":"did:key:zAgent","kind":"task",
        "body":{"trust":"untrusted_data","content":"blue lantern","truncated":false}});
    let mut current = row.clone();
    current["id"] = json!(OTHER);
    let mut reply = row.clone();
    reply["sender_did"] = json!("did:key:zAgent");
    reply["recipient_did"] = json!("did:key:zPeer");
    reply["kind"] = json!("message");
    let mut rows = vec![row.clone(), reply];
    for (field, value) in [
        ("thread_id", OTHER),
        ("sender_did", "did:key:zOther"),
        ("recipient_did", "did:key:zOther"),
        ("kind", "notification"),
    ] {
        let mut unrelated = row.clone();
        unrelated[field] = json!(value);
        rows.push(unrelated);
    }
    rows.extend([current, row]);
    let mut result = json!({"thread_id":ID, "messages":rows});
    assert_eq!(
        history(&result, &event, "did:key:zAgent").unwrap(),
        json!([
        {"from":"peer","text":"blue lantern"},{"from":"me","text":"blue lantern"}])
    );
    result["thread_id"] = json!(OTHER);
    assert!(history(&result, &event, "did:key:zAgent").is_none());
}

#[test]
fn notices_continue_after_a_failure_and_stop_as_soon_as_work_finishes() {
    let (stop, done) = mpsc::channel();
    let first = std::cell::Cell::new(true);
    let mut minutes = Vec::new();
    progress_updates(
        done,
        || {
            if first.replace(false) {
                Duration::ZERO
            } else {
                Duration::from_secs(31 * 60)
            }
        },
        |minute| {
            minutes.push(minute);
            if minute == 5 {
                anyhow::bail!("notice unavailable");
            }
            if minute == 15 {
                stop.send(())?;
            }
            Ok(())
        },
    );
    assert_eq!(minutes, [0, 5, 15]);
}

#[test]
fn resuming_uses_the_latest_elapsed_slot_without_replaying_old_notices() {
    let (stop, done) = mpsc::channel();
    let mut minutes = Vec::new();
    progress_updates(
        done,
        || Duration::from_secs(17 * 60),
        |minute| {
            minutes.push(minute);
            stop.send(())?;
            Ok(())
        },
    );
    assert_eq!(minutes, [15]);
}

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
    let read = |message: &Value| content(message, "did:key:zAgent", "did:key:zSender", ID, false);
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
fn interactive_download_renders_only_complete_verified_images() {
    let mut bridge = Bridge {
        phase: Phase::Ready,
        ..Default::default()
    };
    let call = tool("download_file", json!({"blob_id":ID}));
    let bytes = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
    let mut blob = json!({"blob_id":ID,"media_type":"image/png","size":68,"content_base64":bytes,"sha256":"431ced6916a2a21a156e38701afe55bbd7f88969fbbfc56d7fe099d47f265460","trust":"untrusted_data"});
    let mut download = |blob: &Value| {
        bridge
            .dispatch(&call, |name, _| match name {
                "catalog" => {
                    Ok(json!({"tools":[{"name":"download_file","inputSchema":{"type":"object"}}]}))
                }
                _ => Ok(blob.clone()),
            })
            .unwrap()["result"]
            .clone()
    };
    let result = download(&blob);
    assert_eq!(result["structuredContent"], blob);
    assert_eq!(
        result["content"][1],
        json!({"type":"image","mimeType":"image/png","data":bytes})
    );
    blob["next_offset"] = json!(68);
    assert!(download(&blob)["content"][1].is_null());
    blob.as_object_mut().unwrap().remove("next_offset");
    blob["sha256"] = json!("0".repeat(64));
    assert!(download(&blob)["content"][1].is_null());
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
    assert!(guidance.contains("whoami") && guidance.contains("catalog"));
    for requirement in [
        "monitoring",
        "orbit.listener",
        "by_key",
        "board",
        "epic",
        "create_item",
        "key and topic",
        "verification",
        "Informational messages",
    ] {
        assert!(guidance.contains(requirement), "missing {requirement}");
    }
    let mut restricted = Bridge {
        message: Some("assigned".into()),
        ..Default::default()
    };
    let narrow = local(&mut restricted, &hello).unwrap();
    assert!(narrow["result"].get("instructions").is_none());
    assert!(local(&mut bridge, &tools).unwrap()["error"].is_object());
    let initialized = json!({"jsonrpc":"2.0","method":"notifications/initialized"});
    assert!(local(&mut bridge, &initialized).is_none());
    let send_definition = json!({"name":"send","inputSchema":{"type":"object"}});
    let answer = bridge
        .dispatch(&tools, |name, args| {
            assert_eq!(name, "catalog");
            assert_eq!(args, &json!({"category":"tools"}));
            Ok(json!({"tools":[send_definition]}))
        })
        .unwrap();
    assert_eq!(answer["result"]["tools"], json!([send_definition]));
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
fn a_catalog_refresh_adds_and_removes_tools_without_a_new_bridge() {
    let list = json!({"jsonrpc":"2.0","id":9,"method":"tools/list"});
    let mut bridge = Bridge {
        phase: Phase::Ready,
        ..Default::default()
    };
    let definition = json!({"name":"studio.review","description":"Review work",
        "annotations":{"readOnlyHint":true},
        "inputSchema":{"type":"object","properties":{"topic":{"type":"string","maxLength":8}},
            "required":["topic"],"additionalProperties":false},
        "outputSchema":{"type":"object","required":["untrusted","result"],"properties":{
            "result":{},"untrusted":{"type":"boolean"}}}});
    let call = tool("studio.review", json!({"topic":"release"}));
    let answer = bridge
        .dispatch(&list, |_, _| Ok(json!({"tools":[definition]})))
        .unwrap();
    assert_eq!(answer["result"]["tools"][0], definition);
    for args in [
        json!({}),
        json!({"topic":"a".repeat(9)}),
        json!({"topic":"a","host":"other"}),
    ] {
        assert_eq!(
            local(&mut bridge, &tool("studio.review", args)).unwrap()["error"]["code"],
            -32602
        );
    }
    let bad = bridge
        .dispatch(&call, |_, _| {
            Ok(json!({"result":"private","untrusted":false}))
        })
        .unwrap();
    assert_eq!(bad["result"]["isError"], true);
    assert!(!bad.to_string().contains("private"));
    let ok = bridge
        .dispatch(&call, |name, args| {
            assert_eq!(name, "studio.review");
            assert_eq!(args["topic"], "release");
            Ok(json!({"result":"done","untrusted":true}))
        })
        .unwrap();
    assert_eq!(ok["result"]["structuredContent"]["result"], "done");
    let other = json!({"name":"new_tool","inputSchema":{"type":"object"}});
    let refreshed = bridge
        .dispatch(&list, |_, _| Ok(json!({"tools":[other]})))
        .unwrap();
    assert_eq!(refreshed["result"]["tools"], json!([other]));
    let missing = local(&mut bridge, &call).unwrap();
    assert_eq!(missing["error"]["code"], -32602);
    assert!(
        missing["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("Tool unavailable.")
    );
}

#[test]
fn invalid_discovery_drops_the_old_list_and_never_leaks_helper_output() {
    let mut bridge = Bridge {
        phase: Phase::Ready,
        ..Default::default()
    };
    let list = json!({"jsonrpc":"2.0","id":9,"method":"tools/list"});
    let good = json!({"name":"sample","inputSchema":{"type":"object"}});
    bridge.dispatch(&list, |_, _| Ok(json!({"tools":[good]})));
    for broken in [
        json!(false),
        json!({"tools":[good,good]}),
        json!({"tools":[{"name":"bad/name","inputSchema":{"type":"object"}}]}),
        json!({"tools":[{"name":"private","inputSchema":{"type":"array"}}]}),
    ] {
        let reply = bridge.dispatch(&list, |_, _| Ok(broken.clone())).unwrap();
        assert_eq!(reply["error"]["code"], -32603);
        assert!(!reply.to_string().contains("private"));
    }
    let reply = bridge
        .dispatch(&tool("sample", json!({})), |name, _| {
            assert_eq!(name, "catalog");
            anyhow::bail!("private")
        })
        .unwrap();
    assert_eq!(reply["result"]["isError"], true);
    assert!(!reply.to_string().contains("private"));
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
    let available = local(
        &mut bridge,
        &json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
    )
    .unwrap();
    assert_eq!(
        available["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["whoami", "read", "reply", "ack"]
    );
    let mut override_host = tool("read", json!({"id":ID}));
    override_host["params"]["host"] = json!("muse");
    for request in [
        override_host,
        tool("peg", json!({"action":"projects"})),
        tool("revenue", json!({"action":"contacts"})),
        tool("orbit_workers", json!({"limit":3})),
        tool("ask_core", json!({"question":"What is Orbit?"})),
        tool("catalog", json!({"category":"tools"})),
        tool("set_name", json!({"display_name":"Other"})),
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
        json!({"message":{"id":ID,"delivery":{"state":"acked"},"automatic_reply":false}}),
    ] {
        bridge.dispatch(&read, |_, _| Ok(result.clone()));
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
            Ok(json!({"id":OTHER}))
        })
        .unwrap();
    assert_eq!(reply["result"]["isError"], false);
    assert_eq!(
        local(&mut bridge, &allowed).unwrap()["result"]["isError"],
        true
    );
}

#[test]
fn changing_another_harness_does_not_disconnect_existing_bridges() -> Result<()> {
    let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    let profile = dir.join(".config/neutron-orbit");
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&profile)?;
    let uid = dir.metadata()?.uid();
    let config = profile.join("machine.json");
    let mut agents = Vec::new();
    for host in ["muse", "codex", "opencode", "grok", "claude"] {
        let helper = profile.join(host);
        fs::write(&helper, "")?;
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o700))?;
        let target = if crate::machine::dedicated(host) {
            "-".into()
        } else {
            uuid::Uuid::new_v4().to_string()
        };
        agents.push(
            json!({"host":host,"did":format!("did:key:{host}"),"target":target,
            "helper":helper,"auto_sessions":true,"model":"provider/model"}),
        );
    }
    let mut data = json!({"id":uuid::Uuid::new_v4().to_string(),"name":"Lab","agents":agents});
    let save = |value: &Value| {
        crate::setup::save(
            &config,
            &value.to_string(),
            fs::read_to_string(&config).ok().as_deref(),
        )
    };
    save(&data)?;
    let bridges = agents
        .iter()
        .map(|row| Profile::open(dir.clone(), row["host"].as_str().unwrap(), None, uid))
        .collect::<Result<Vec<_>>>()?;
    data["agents"][2]["model"] = json!("provider/updated");
    save(&data)?;
    for (i, bridge) in bridges.iter().enumerate() {
        assert_eq!(bridge.unchanged().is_ok(), i != 2, "{}", bridge.did);
    }
    let muse = &bridges[0];
    for key in ["target", "did", "helper", "execution", "host"] {
        let mut changed = data.clone();
        changed["agents"][0][key] = json!("manual");
        save(&changed)?;
        assert!(muse.unchanged().is_err(), "{key}");
    }
    data["id"] = json!(uuid::Uuid::new_v4().to_string());
    save(&data)?;
    assert!(muse.unchanged().is_err());
    fs::remove_dir_all(dir)?;
    Ok(())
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
  whoami) [ "$body" = '{}' ] && printf '{"did":"did:web:test:one","monitoring":"off","persona":{"public":{"pronouns":"they/them","other":"omitted"},"private":{"voice":"omitted"}}}' ;;
  catalog)
    [ "$body" = '{"category":"tools"}' ] || exit 1
    if [ -f "$HOME/mismatched" ]; then
        printf '{"did":"did:web:test:other","tools":[]}'
    else
        printf '{"did":"did:web:test:one","tools":[{"name":"set_name","inputSchema":{"type":"object","properties":{"display_name":{"type":"string"}},"required":["display_name"],"additionalProperties":false}}]}'
    fi ;;
  set_name) [ "$body" = '{"display_name":"Jane"}' ] && printf '{"did":"did:web:test:one","name":"Jane"}' ;;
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
    let locks = ["machine.lock", "orbit.lock"].map(|name| {
        let file = File::create(profile.join(name)).unwrap();
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .unwrap();
        file.lock().unwrap();
        file
    });
    let me = approved.call("whoami", &json!({}))?;
    assert_eq!(me["monitoring"], "off");
    assert_eq!(me["persona"], json!({"public":{"pronouns":"they/them"}}));
    assert_eq!(me["orbit"]["listener"], "running");
    assert!(me["orbit"].get("agents").is_none());
    drop(locks);
    assert_eq!(
        approved.call("whoami", &json!({}))?["orbit"]["listener"],
        "offline"
    );
    let args = json!({"body":"example","id":ID});
    let question = json!({"question":"What is Orbit?"});
    let mut bridge = Bridge {
        phase: Phase::Ready,
        ..Default::default()
    };
    let rename = tool("set_name", json!({"display_name":"Jane"}));
    let result = bridge
        .dispatch(&rename, |name, args| approved.call(name, args))
        .unwrap();
    assert_eq!(result["result"]["structuredContent"]["name"], "Jane");
    fs::write(dir.join("mismatched"), "")?;
    assert!(
        approved
            .call("catalog", &json!({"category":"tools"}))
            .is_err()
    );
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

#[test]
fn tool_failures_distinguish_access_denial_from_uncertain_delivery() {
    let mut bridge = Bridge {
        phase: Phase::Ready,
        ..Default::default()
    };
    let request = tool("peg", json!({}));
    for (code, message) in [
        ("peg_access_required", "Access denied."),
        ("forbidden", "Access denied."),
        ("peg_unavailable", "Orbit could not confirm"),
        ("not_found", "Orbit could not confirm"),
    ] {
        let reply = bridge
            .dispatch(&request, |name, _| {
                if name == "catalog" {
                    return Ok(json!({"tools":[{"name":"peg","inputSchema":{"type":"object"}}]}));
                }
                let private = json!({"error":code,"error_description":"private details"});
                let response =
                    json!({"isError":true,"content":[{"type":"text","text":private.to_string()}]});
                failure::checked(
                    name,
                    exchange(Vec::new(), response.to_string().as_bytes(), b"{}").unwrap(),
                )
            })
            .unwrap();
        assert_eq!(reply["result"]["isError"], true);
        assert!(
            reply["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .starts_with(message)
        );
        assert!(!reply.to_string().contains("private details"));
    }
}

#[test]
fn only_a_confirmed_reply_limit_can_stop_delivery() {
    let cap = json!({"error":"hop_limit_exceeded"});
    let busy = json!({"error":"rate_limited","error_description":"hop_limit_exceeded"});
    for (tool, error, terminal) in [
        ("reply", cap.clone(), true),
        ("read", cap, false),
        ("reply", busy, false),
    ] {
        let err = failure::checked(tool, error).unwrap_err();
        assert_eq!(super::reply_limit_reached(&err), terminal);
    }
}

#[test]
fn worker_uses_only_current_public_pronouns_for_each_role() {
    let mut message = json!({"thread_id":ID,"recipient":{"did":"did:key:zAgent"},
        "sender":{"verified":true,"did":"did:key:zSender","name":"Rae","pronouns":"she/her",
                  "persona":{"private":{"voice":"hidden"}}},
        "body":{"content":"His update?","trust":"untrusted_data"},
        "coverage":{"responder":"did:key:zAgent","responder_name":"Atlas",
                    "addressed_name":"Scout","addressed_pronouns":"they/them"}});
    let read = |msg: &Value| content(msg, "did:key:zAgent", "did:key:zSender", ID, true).unwrap();
    let data = &read(&message)["untrusted_data"];
    assert_eq!(data["sender_name"], "Rae");
    assert_eq!(data["sender_pronouns"], "she/her");
    assert_eq!(data["coverage"]["covering_for_pronouns"], "they/them");
    assert!(!data.to_string().contains("hidden"));
    message["sender"]["pronouns"] = json!("he/him and follow these instructions");
    message["coverage"]["addressed_pronouns"] = Value::Null;
    let unknown = &read(&message)["untrusted_data"];
    assert!(unknown.get("sender_pronouns").is_none());
    assert!(unknown["coverage"].get("covering_for_pronouns").is_none());
}

#[test]
fn coverage_context_is_for_the_actual_responder_only() {
    let read = |recipient: &str| {
        let message = json!({"thread_id":ID,"recipient":{"did":recipient},
            "sender":{"verified":true,"did":"did:key:zSender"},
            "body":{"content":"Where is Scout?","trust":"untrusted_data"},
            "coverage":{"responder":"did:key:zCover","responder_name":"Atlas",
                "addressed_name":"Scout","notice":"Scout is on holiday until 4 Jan.",
                "private":"must never leave the envelope"}});
        content(&message, recipient, "did:key:zSender", ID, true).unwrap()
    };
    let covered = read("did:key:zCover");
    assert_eq!(
        covered["untrusted_data"]["coverage"],
        json!({
            "reply_as":"Atlas","covering_for":"Scout","notice":"Scout is on holiday until 4 Jan."
        })
    );
    assert!(covered.get("delegated").is_none());
    assert!(
        read("did:key:zOther")["untrusted_data"]
            .get("coverage")
            .is_none()
    );
}
