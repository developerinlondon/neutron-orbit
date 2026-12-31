use anyhow::Result;
use serde_json::Value;

#[derive(Debug)]
pub(super) enum Failure {
    Denied,
    HopLimit,
    Missing,
    Invalid,
    Unconfirmed,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(match self {
            Self::Denied => "Access denied. Check this identity’s grants for the requested action.",
            Self::HopLimit => "This conversation reached its reply limit. Start a new conversation to continue.",
            Self::Missing => "Tool unavailable. Refresh the tool list for this session.",
            Self::Invalid => "Invalid arguments. Check the tool’s input fields.",
            Self::Unconfirmed => "Orbit could not confirm the result. Check the connection and verify any changes before retrying.",
        })
    }
}

impl std::error::Error for Failure {}

// The helper can return a structured error or an MCP text envelope. Only
// classify known codes. Never forward arbitrary helper text or sender data.
pub(super) fn checked(tool: &str, value: Value) -> Result<Value> {
    let envelope = value["isError"] == true;
    if !envelope && value.get("error").is_none() && value.get("code").is_none() {
        return Ok(value);
    }
    let nested: Option<Value> = envelope
        .then(|| value["content"][0]["text"].as_str())
        .flatten()
        .and_then(|text| serde_json::from_str(text).ok());
    let error = nested.as_ref().unwrap_or(&value);
    let code = error["error"].as_str().or_else(|| error["code"].as_str());
    let failure = match code {
        Some(
            "forbidden"
            | "access_denied"
            | "unauthorized"
            | "insufficient_scope"
            | "access_required"
            | "peg_access_required"
            | "revenue_access_required"
            | "knowledge_access_required"
            | "files_access_required"
            | "lists_access_required",
        ) => Failure::Denied,
        Some("hop_limit_exceeded") if tool == "reply" => Failure::HopLimit,
        Some("unknown_tool" | "tool_not_found") => Failure::Missing,
        Some("invalid_arguments") => Failure::Invalid,
        _ => Failure::Unconfirmed,
    };
    Err(failure.into())
}
