use super::{Job, Process, Scope};
use anyhow::{Result, bail, ensure};
use std::process::{Command, Stdio};
use std::time::Instant;

fn command(scope: &Scope<'_>, session: Option<&str>) -> Result<Command> {
    let mut cmd = Command::new("codex");
    cmd.current_dir(scope.dir).args([
        "exec",
        "--ignore-user-config",
        "--sandbox",
        "read-only",
        "--no-subagents",
        "--web-search",
        "disabled",
        "--disable",
        "shell_tool",
        "--disable",
        "unified_exec",
        "--disable",
        "plugins",
        "--disable",
        "apps",
        "--json",
        "--skip-git-repo-check",
    ]);
    let executable = crate::update::executable()?;
    cmd.args([
        "-c",
        &format!(
            "mcp_servers.neutron-core.command={}",
            serde_json::to_string(&executable)?
        ),
    ]);
    cmd.args([
        "-c",
        r#"mcp_servers.neutron-core.args=["mcp","codex"]"#,
        "-c",
        "mcp_servers.neutron-core.required=true",
        "-c",
        r#"mcp_servers.neutron-core.enabled_tools=["whoami","read","reply","ack"]"#,
    ]);
    for (key, value) in scope.env() {
        cmd.args([
            "-c",
            &format!(
                "mcp_servers.neutron-core.env.{key}={}",
                serde_json::to_string(value)?
            ),
        ]);
    }
    if let Some(id) = session {
        cmd.args(["resume", id]);
    } else {
        cmd.arg("--no-read-memories");
    }
    cmd.arg("-").stdin(Stdio::piped());
    Ok(cmd)
}

pub(super) fn wake(scope: &Scope<'_>, session: Option<&str>, deadline: Instant) -> Result<Job> {
    let mut worker = Process::spawn(&mut command(scope, session)?)?;
    worker.prompt(&scope.reminder())?;
    let started = worker.next(deadline)?;
    let id = started["thread_id"].as_str().unwrap_or_default();
    ensure!(
        started["type"] == "thread.started" && session.is_none_or(|s| s == id),
        "unexpected Codex worker"
    );
    crate::validate("codex", id)?;
    let first = worker.next(deadline)?;
    ensure!(
        first["type"] == "turn.started",
        "Codex did not accept the turn"
    );
    Ok(Job {
        worker,
        session: id.to_owned(),
        muse: None,
    })
}

pub(super) fn finish(worker: &Process, timeout: Instant) -> Result<()> {
    loop {
        let frame = worker.next(timeout)?;
        match frame["type"].as_str() {
            Some("turn.completed") => return Ok(()),
            Some("error" | "turn.failed") => bail!("Codex worker failed"),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    #[test]
    fn restricts_the_bridge_for_every_resume() {
        let scope = Scope {
            dir: Path::new("/empty"),
            did: "did:key:zExample",
            id: "01KDAT08FJN86F52M1H0HDHNW1",
        };
        let target = "39d74411-b5ca-418f-beed-7b340cb774e5";
        let cmd = command(&scope, Some(target)).unwrap();
        let args: Vec<_> = cmd.get_args().map(|s| s.to_str().unwrap()).collect();
        assert!(args.contains(&"--ignore-user-config") && args.contains(&"read-only"));
        assert!(
            args.iter()
                .any(|arg| arg.contains("NEUTRON_ORBIT_RESTRICTED"))
        );
        assert!(args.ends_with(&["resume", target, "-"]));
        assert!(!args.contains(&"--last"));
    }
}
