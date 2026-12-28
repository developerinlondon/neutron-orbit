use super::{Incoming, Notice, key, locked, read, save, timestamp};
use crate::routes::Execution;
use anyhow::{Context, Result};
use serde_json::{Value, json};

pub(super) fn subject(text: &str) -> Option<(&'static str, &str)> {
    text.strip_prefix("Changes requested on ")
        .map(|body| ("changes", body))
        .or_else(|| {
            text.strip_prefix("Reviewed release approved for production on ")
                .map(|body| ("production", body))
        })
}

fn current(result: &Value, item: &Value, kind: &str, round: u64) -> bool {
    let flow = &result["flow"];
    let notice = &result["notice"];
    let Some(index) = flow["index"].as_u64().and_then(|n| usize::try_from(n).ok()) else {
        return false;
    };
    let steps = &flow["template"]["steps"];
    let stage = if kind == "production" {
        flow["approved"] == true
            && steps[index]["kind"] == "review"
            && steps[index + 1]["kind"] == "production"
    } else {
        round > 1
            && flow.get("approved").is_none_or(|v| v == false)
            && index == 0
            && steps[0]["kind"] == "claimed"
    };
    stage
        && flow["round"] == round
        && flow["version"].as_u64().is_some_and(|v| v > 0)
        && item["review_flow"] == *flow
        && notice["kind"] == kind
        && matches!(
            notice["state"].as_str(),
            Some("pending" | "unconfirmed" | "delivered" | "acknowledged")
        )
        && notice.get("resumed_at") == Some(&Value::Null)
}

fn tracked(saved: &str, id: &str, route: &Value) -> Option<String> {
    let record: Value = serde_json::from_str(saved).ok()?;
    if record["id"] != id
        || record["owner"]["did"] != route["did"]
        || record["owner"]["service_did"] != route["service_did"]
        || !record["at"].as_str().is_some_and(timestamp)
    {
        return None;
    }
    Some(record["target"].as_str()?.to_owned())
}

fn header(body: &str) -> Option<(&str, u64, &str)> {
    let mut lines = body.lines();
    let (name, number) = lines.next()?.strip_suffix('.')?.split_once(", round ")?;
    let round: u64 = number.parse().ok()?;
    if !key(name) || round == 0 || number != round.to_string() {
        return None;
    }
    Some((name, round, lines.next()?))
}

pub(super) fn prepare(
    incoming: &Incoming,
    event: &Value,
    bound: &str,
    explicit: Option<&str>,
    kind: &str,
    body: &str,
) -> Result<Notice> {
    let profile = &incoming.profile;
    let Some((name, round, reference)) = header(body) else {
        return Ok(Notice::Ignore);
    };
    if incoming.is_reply || incoming.delegation.is_some() || profile.execution != Execution::Reply {
        return Ok(Notice::Ignore);
    }
    let dir = profile.helper.parent().context("missing profile")?;
    let path = dir.join(format!("orbit-peg-{name}.json"));
    let old = read(&path, true)?;
    let lookup = profile.call("peg", &json!({"action":"by_key","id":name}))?;
    let item = &lookup["result"];
    let Some(id) = item["id"].as_str().filter(|id| {
        id.starts_with("item_")
            && id.len() <= 80
            && id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
    }) else {
        return Ok(Notice::Ignore);
    };
    let expected = format!(
        r#"Check the current assignee, round and version with peg {{"action":"review_flow","id":"{id}"}}."#
    );
    if lookup["untrusted"] != true
        || item["key"] != name
        || item["status"] != "claimed"
        || !item["blocked_reason"].is_null()
        || item["review_flow"]["round"] != round
        || reference != expected
    {
        return Ok(Notice::Ignore);
    }
    let response = profile.call("peg", &json!({"action":"review_flow","id":id}))?;
    let result = &response["result"];
    let route = &result["routing"];
    let Some(original) = route["original_assignee"].as_bool() else {
        return Ok(Notice::Ignore);
    };
    if response["untrusted"] != true
        || route["key"] != name
        || route["item_id"] != id
        || route["did"] != profile.did
        || route["service_did"] != event["senderDid"]
        || !current(result, item, kind, round)
    {
        return Ok(Notice::Ignore);
    }

    // Review decisions advance progress time. Only the original assignee can
    // reuse the existing binding, never a replacement with an older checkpoint.
    let target = if let Some(saved) = old.as_deref().filter(|_| original) {
        let Some(target) = tracked(saved, id, route) else {
            return Ok(Notice::Ignore);
        };
        target
    } else {
        bound.to_owned()
    };
    if explicit.is_some_and(|target_id| target_id != target)
        || crate::validate("codex", &target).is_err()
    {
        return Ok(Notice::Ignore);
    }
    let _guard = locked(dir)?;
    incoming.unchanged()?;
    let receipt = dir.join(format!("orbit-peg-review-{id}-{round}-{kind}.json"));
    if read(&path, true)? != old || read(&receipt, true)?.is_some() {
        return Ok(Notice::Ignore);
    }
    // Reserve before queuing. Ambiguous failures leave the original inbox notice.
    save(&receipt, "true", None)?;
    let decision = if kind == "changes" {
        "changes requested"
    } else {
        "production review approved"
    };
    Ok(Notice::Review(
        target,
        format!(
            "PEG {name} round {round}, {decision}. Show this notice only. No work or permissions are granted. Do not start work, deploy, acknowledge or reply."
        ),
    ))
}
