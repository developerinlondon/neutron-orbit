use super::{Intent, Job, Process, Scope, intent, message_input};
use anyhow::{Result, bail, ensure};
use serde_json::Value;
use std::process::Command;
use std::time::Instant;

fn command(scope: &Scope<'_>, session: Option<&str>) -> Command {
    let mut cmd = Command::new("codex");
    cmd.current_dir(scope.dir).arg("exec");
    if scope.delegated {
        cmd.arg("--dangerously-bypass-approvals-and-sandbox");
    } else {
        cmd.args([
            "--ignore-user-config",
            "--sandbox",
            "read-only",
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
        ]);
    }
    cmd.args(["--json", "--skip-git-repo-check"]);
    if let Some(id) = session {
        // --no-subagents is only accepted for fresh exec prompts.
        if !scope.delegated {
            cmd.args(["--disable", "multi_agent", "--disable", "multi_agent_v2"]);
        }
        cmd.args(["resume", id]);
    } else if !scope.delegated {
        cmd.args(["--no-subagents", "--no-read-memories"]);
    }
    cmd.arg("-");
    cmd
}

fn start(worker: &Process, deadline: Instant) -> Result<Value> {
    loop {
        let frame = worker.next(deadline)?;
        if frame["type"] != "item.completed" || frame["item"]["type"] != "error" {
            return Ok(frame);
        }
        // Codex emits non-fatal configuration notices as error items.
    }
}

pub(super) fn wake(
    scope: &Scope<'_>,
    session: Option<&str>,
    deadline: Instant,
    input: (crate::mcp::Incoming, Value),
) -> Result<Option<Job>> {
    let (incoming, data) = input;
    let worker = Process::spawn(command(scope, session).stdin(message_input(scope.dir, &data)?))?;
    let started = start(&worker, deadline)?;
    let id = started["thread_id"].as_str().unwrap_or_default();
    ensure!(
        started["type"] == "thread.started" && session.is_none_or(|s| s == id),
        "unexpected Codex worker"
    );
    crate::validate("codex", id)?;
    ensure!(
        start(&worker, deadline)?["type"] == "turn.started",
        "Codex did not accept the turn"
    );
    Ok(Some(Job {
        worker,
        session: id.to_owned(),
        incoming,
        turn: super::Turn::Codex,
    }))
}

pub(super) fn finish(worker: &mut Process, limit: super::TurnLimit) -> Result<Intent> {
    let mut answer = Value::Null;
    loop {
        let frame = worker.next(limit.deadline(Instant::now()))?;
        match frame["type"].as_str() {
            Some("item.completed") if frame["item"]["type"] == "agent_message" => {
                answer = frame["item"]["text"].clone();
            }
            Some("turn.completed") => {
                worker.finish()?;
                return intent(&answer);
            }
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
    fn restricted_resumes_never_add_a_tool_bridge_or_use_an_unrelated_session() {
        let scope = Scope {
            dir: Path::new("/empty"),
            did: "did:key:zExample",
            delegated: false,
        };
        let target = "39d74411-b5ca-418f-beed-7b340cb774e5";
        let cmd = command(&scope, Some(target));
        let args: Vec<_> = cmd.get_args().map(|s| s.to_str().unwrap()).collect();
        assert!(args.contains(&"--ignore-user-config") && args.contains(&"read-only"));
        assert!(!args.iter().any(|arg| arg.contains("mcp_servers")));
        assert!(args.ends_with(&["resume", target, "-"]));
        assert!(!args.contains(&"--last") && !args.contains(&"--no-subagents"));
        assert!(args.contains(&"multi_agent") && args.contains(&"multi_agent_v2"));
    }
}
