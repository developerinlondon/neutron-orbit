use super::{Job, Process, Scope};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;
use std::time::Instant;
use uuid::Uuid;

fn command_id() -> String {
    Uuid::now_v7().to_string()
}

fn auth_path() -> Result<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME").context("missing HOME")?);
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|s| !s.is_empty())
        .map_or_else(|| home.join(".config"), PathBuf::from);
    let path = std::env::var_os("MUSE_AUTH_PATH")
        .filter(|s| !s.is_empty())
        .map_or_else(|| config.join("muse/auth.json"), PathBuf::from);
    ensure!(path.is_absolute(), "invalid Muse login path");
    Ok(path)
}

fn open(scope: &Scope<'_>, session: Option<&str>) -> Result<Value> {
    let env = scope.env().into_iter().collect::<BTreeMap<_, _>>();
    let mut params = json!({
        "commandId": command_id(),
        "config":{"mcpServers":{"orbit":{
            "transport":"stdio","command":std::env::current_exe()?,"args":["mcp","muse"],
            "env":env,"framing":"lineDelimitedJson","mode":"required"
        }}}
    });
    let method = match session {
        None => {
            params["approvalMode"] = json!("promptUnmatched");
            "session/start"
        }
        Some(id) => {
            params["sessionId"] = json!(id);
            params["excludeItems"] = json!(true);
            "session/resume"
        }
    };
    Ok(json!({"jsonrpc":"2.0","id":2,"method":method,"params":params}))
}

pub(super) fn wake(scope: &Scope<'_>, session: Option<&str>, deadline: Instant) -> Result<Job> {
    let mut cmd = Command::new("muse");
    cmd.env("MUSE_NO_AUTO_UPDATE", "1")
        .env("XDG_CONFIG_HOME", scope.dir)
        .env("MUSE_AUTH_PATH", auth_path()?)
        .current_dir(scope.dir)
        .args([
            "serve",
            "--disable-shell",
            "--disable-write",
            "--disable-request-user-input",
        ]);
    let mut worker = Process::spawn(&mut cmd)?;
    worker.write(
        &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "clientInfo":{"name":"orbit","version":env!("CARGO_PKG_VERSION")}
        }}),
    )?;
    ensure!(
        worker.result(1, deadline)?["sessionDurability"] == "durable",
        "Muse sessions must be durable"
    );
    worker.write(&json!({"jsonrpc":"2.0","method":"initialized"}))?;
    worker.write(&open(scope, session)?)?;
    let result = worker.result(2, deadline)?;
    let saved = &result["session"];
    let id = saved["sessionId"]
        .as_str()
        .context("missing Muse session")?;
    crate::validate("muse", id)?;
    ensure!(
        session.is_none_or(|s| s == id)
            && saved["status"] == "idle"
            && saved["approvalMode"]["mode"] == "promptUnmatched"
            && result["pendingRequests"]
                .as_array()
                .is_none_or(|v| v.is_empty()),
        "Muse worker is not ready"
    );
    let turn = command_id();
    worker.write(&json!({"jsonrpc":"2.0","id":3,"method":"turn/start",
        "params":{"sessionId":id,"commandId":turn,"input":[{"type":"text","text":scope.reminder()}]}}))?;
    let result = worker.result(3, deadline)?;
    ensure!(
        result["status"] == "accepted"
            && result["disposition"] == "started"
            && result["commandId"] == turn
            && result["turnId"] == turn,
        "Muse did not start a dedicated turn"
    );
    Ok(Job {
        worker,
        session: id.to_owned(),
        turn: Some(turn),
    })
}

fn decision(params: &Value) -> Result<&str> {
    let name = params["toolName"].as_str().unwrap_or_default();
    let allowed = matches!(
        name,
        "mcp__orbit__whoami" | "mcp__orbit__read" | "mcp__orbit__reply" | "mcp__orbit__ack"
    ) && params["subject"]["kind"] == "tool"
        && params["subject"]["toolName"] == name
        && params["protectedWrite"] == false
        && params["subagentOrigin"].is_null()
        && params["judgeEscalated"] == false;
    let decision = if allowed { "approved" } else { "denied" };
    params["availableChoices"]
        .as_array()
        .context("missing approval choices")?
        .iter()
        .find(|row| row["scope"] == "once" && row["decision"] == decision)
        .and_then(|row| row["choiceId"].as_str())
        .context("no one-time decision available")
}

pub(super) fn finish(
    worker: &mut Process,
    session: &str,
    turn: &str,
    until: Instant,
) -> Result<()> {
    let mut request_id = 3;
    loop {
        let response = worker.next(until)?;
        let params = &response["params"];
        match response["method"].as_str() {
            Some("turn/completed") => {
                ensure!(
                    params["sessionId"] == session
                        && params["turnId"] == turn
                        && params["terminal"] == "completed",
                    "Muse worker stopped"
                );
                return Ok(());
            }
            Some("approval/request") => {
                ensure!(
                    params["sessionId"] == session
                        && params["turnId"] == turn
                        && response.get("id").is_some(),
                    "unexpected approval"
                );
                worker.write(&json!({"jsonrpc":"2.0","id":response["id"],"result":{}}))?;
                request_id += 1;
                worker.write(&json!({"jsonrpc":"2.0","id":request_id,"method":"approval/decide","params":{
                    "sessionId":session,"commandId":command_id(),"approvalId":params["approvalId"],
                    "requirementId":params["currentRequirementId"],"choiceId":decision(params)?
                }}))?;
            }
            _ if response.get("error").is_some()
                || response.get("id").is_some() && response.get("method").is_some() =>
            {
                bail!("unexpected Muse worker request")
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_the_restricted_bridge_can_get_one_time_permission() {
        let name = "mcp__orbit__reply";
        let mut p = json!({"toolName":name,"subject":{"kind":"tool","toolName":name},
        "protectedWrite":false,"judgeEscalated":false,"availableChoices":[
            {"decision":"approvedForSession","scope":"session","choiceId":"all"},
            {"decision":"approved","scope":"once","choiceId":"single"},
            {"decision":"denied","scope":"once","choiceId":"reject"}
        ]});
        assert_eq!(decision(&p).unwrap(), "single");
        p["subject"]["kind"] = json!("shell");
        assert_eq!(decision(&p).unwrap(), "reject");
        p["subject"]["kind"] = json!("tool");
        p["toolName"] = json!("mcp__another__reply");
        assert_eq!(decision(&p).unwrap(), "reject");
    }
}
