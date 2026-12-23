use super::{Job, Process, Scope};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs::{self, DirBuilder, Permissions};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt, symlink};
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::time::Instant;
use uuid::Uuid;

fn command_id() -> String {
    Uuid::now_v7().to_string()
}

pub(super) struct Settings {
    dir: PathBuf,
    auth: PathBuf,
}

impl Settings {
    fn new(home: &Path, auth: PathBuf) -> Result<Self> {
        let uid = home.metadata()?.uid();
        let source = auth
            .symlink_metadata()
            .context("Muse sign-in unavailable")?;
        ensure!(
            auth.is_absolute()
                && source.is_file()
                && source.uid() == uid
                && source.mode() & 0o077 == 0
                && source.nlink() == 1,
            "Muse login must be private"
        );
        let root = home.join(".config/neutron-orbit");
        let meta = root.symlink_metadata()?;
        ensure!(
            meta.is_dir() && meta.uid() == uid && meta.mode() & 0o077 == 0,
            "unsafe Orbit config"
        );
        let dir = root.join(format!(".muse-{}", Uuid::new_v4()));
        DirBuilder::new().mode(0o700).create(&dir)?;
        let settings = Self { dir, auth };
        let muse = settings.dir.join("muse");
        DirBuilder::new().mode(0o700).create(&muse)?;
        symlink(&settings.auth, muse.join("auth.json"))?;
        // Muse owns the login. Prevent replacement of its link by a second credential file.
        fs::set_permissions(muse, Permissions::from_mode(0o500))?;
        Ok(settings)
    }

    pub fn check(&self) -> Result<()> {
        let path = self.dir.join("muse/auth.json");
        ensure!(fs::read_link(path)? == self.auth, "Muse login changed");
        Ok(())
    }
}

impl Drop for Settings {
    fn drop(&mut self) {
        let muse = self.dir.join("muse");
        if muse.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            let _ = fs::set_permissions(&muse, Permissions::from_mode(0o700));
            if self.check().is_ok() {
                let _ = fs::remove_file(muse.join("auth.json"));
            }
            let _ = fs::remove_dir(muse);
        }
        let _ = fs::remove_dir(&self.dir);
    }
}

fn settings() -> Result<Settings> {
    let home = PathBuf::from(std::env::var_os("HOME").context("missing HOME")?);
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|s| !s.is_empty())
        .map_or_else(|| home.join(".config"), PathBuf::from);
    let path = std::env::var_os("MUSE_AUTH_PATH")
        .filter(|s| !s.is_empty())
        .map_or_else(|| config.join("muse/auth.json"), PathBuf::from);
    Settings::new(&home, path)
}

fn open(scope: &Scope<'_>, session: Option<&str>) -> Result<Value> {
    let env = scope.env().into_iter().collect::<BTreeMap<_, _>>();
    let mut params = json!({
        "commandId": command_id(),
        "config":{"mcpServers":{"orbit":{
            "transport":"stdio","command":crate::update::executable()?,"args":["mcp","muse"],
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

fn supports_bridge(handshake: &Value) -> bool {
    handshake["sessionDurability"] == "durable"
        && handshake["grantedCapabilities"]
            .as_array()
            .is_some_and(|caps| caps.iter().any(|cap| cap == "sessionMcp"))
}

pub(super) fn wake(scope: &Scope<'_>, session: Option<&str>, deadline: Instant) -> Result<Job> {
    let mut cmd = Command::new("muse");
    let settings = settings()?;
    cmd.env("MUSE_NO_AUTO_UPDATE", "1")
        .env("XDG_CONFIG_HOME", &settings.dir)
        .env("MUSE_AUTH_PATH", &settings.auth)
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
            "clientInfo":{"name":"orbit","version":env!("CARGO_PKG_VERSION")},
            "capabilities":{"requestedCapabilities":["sessionMcp"],"userInputDialogs":false}
        }}),
    )?;
    if !supports_bridge(&worker.result(1, deadline)?) {
        eprintln!("Muse must support durable sessions and grant the sessionMcp capability.");
        bail!("unsupported Muse session host");
    }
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
    settings.check()?;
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
        settings: Some(settings),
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
    fn a_durable_host_must_also_grant_the_session_bridge() {
        let mut reply = json!({"sessionDurability":"durable"});
        assert!(!supports_bridge(&reply));
        reply["grantedCapabilities"] = json!(["sessionRename"]);
        assert!(!supports_bridge(&reply));
        reply["grantedCapabilities"] = json!(["sessionMcp"]);
        assert!(supports_bridge(&reply));
        reply["sessionDurability"] = json!("memory");
        assert!(!supports_bridge(&reply));
    }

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
