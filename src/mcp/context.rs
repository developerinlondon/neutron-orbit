use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

pub(super) fn pronouns(value: &Value) -> Option<&str> {
    value
        .as_str()
        .filter(|s| matches!(*s, "he/him" | "she/her" | "it/its" | "they/them"))
}

pub(super) fn content(
    message: &Value,
    did: &str,
    sender: &str,
    thread: &str,
    may_reply: bool,
) -> Result<Value> {
    ensure!(
        message["recipient"]["did"] == did
            && message["thread_id"] == thread
            && message["sender"]["did"] == sender
            && message["sender"]["verified"] == true
            && message["body"]["trust"] == "untrusted_data",
        "message does not match the delivery"
    );
    let subject = message["subject"].as_str().unwrap_or_default();
    let body = message["body"]["content"]
        .as_str()
        .context("missing body")?;
    ensure!(
        subject.len() + body.len() <= 65536,
        "message too large for automatic response"
    );
    let mut data = json!({"may_reply":may_reply,"untrusted_data":{"subject":subject,"text":body}});
    if let Some(name) = message["sender"]["name"].as_str() {
        data["untrusted_data"]["sender_name"] = json!(name);
    }
    if let Some(value) = pronouns(&message["sender"]["pronouns"]) {
        data["untrusted_data"]["sender_pronouns"] = json!(value);
    }
    let coverage = &message["coverage"];
    if coverage["responder"] == did {
        data["untrusted_data"]["coverage"] = json!({
            "reply_as":coverage["responder_name"].as_str(),
            "covering_for":coverage["addressed_name"].as_str(),
            "notice":coverage["notice"].as_str().filter(|s| !s.is_empty() && s.len() <= 1024),
        });
        if let Some(value) = pronouns(&coverage["addressed_pronouns"]) {
            data["untrusted_data"]["coverage"]["covering_for_pronouns"] = json!(value);
        }
    }
    Ok(data)
}
