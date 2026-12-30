use super::{Intent, Job, Process, Scope, intent, message_input};
use anyhow::{Result, bail, ensure};
use serde_json::Value;
use std::io::Read;
use std::process::Command;
use std::time::Instant;

fn command(scope: &Scope<'_>, session: Option<&str>, images: &[std::path::PathBuf]) -> Command {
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
    for path in images {
        cmd.arg("--image").arg(path);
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

// exec reports a deleted transcript only on stderr. Never interpret a model
// event, timeout or generic authentication failure as permission to restart.
fn resume(cmd: &mut Command, id: &str, deadline: Instant) -> Result<(Process, Value)> {
    let (mut worker, mut stderr) = Process::spawn_with_stderr(cmd)?;
    let diagnostic = format!(
        "Error: thread/resume: thread/resume failed: no rollout found for thread id {id} (code -32600)"
    );
    let (send, missing) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let matched = stderr.by_ref().take(4096).read_to_end(&mut bytes).is_ok()
            && bytes.len() < 4096
            && std::str::from_utf8(&bytes).is_ok_and(|s| {
                s.strip_prefix("Reading additional input from stdin...\n")
                    .unwrap_or(s)
                    .trim()
                    == diagnostic
            });
        let _ = send.send(matched);
        let _ = std::io::copy(&mut stderr, &mut std::io::sink());
    });
    match worker.next(deadline) {
        Ok(mut frame) => {
            if frame["type"] == "item.completed" && frame["item"]["type"] == "error" {
                frame = start(&worker, deadline)?;
            }
            Ok((worker, frame))
        }
        Err(_)
            if missing.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                == Ok(true)
                && worker.exit()?.code().is_some_and(|code| code != 0) =>
        {
            Err(super::MissingSession.into())
        }
        Err(e) => Err(e),
    }
}

pub(super) fn wake(
    scope: &Scope<'_>,
    session: Option<&str>,
    deadline: Instant,
    input: (crate::mcp::Incoming, Value),
) -> Result<Option<Job>> {
    let (incoming, data) = input;
    if scope.delegated
        && let Some(server) = super::server::connect(scope, deadline)
    {
        return super::server::wake(server, scope, session, deadline, incoming, &data).map(Some);
    }
    let mut cmd = command(scope, session, &incoming.attachments.image_paths);
    cmd.stdin(message_input(scope.dir, &data)?);
    let (worker, started) = if let Some(id) = session {
        resume(&mut cmd, id, deadline)?
    } else {
        let worker = Process::spawn(&mut cmd)?;
        let started = start(&worker, deadline)?;
        (worker, started)
    };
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
                worker
                    .usage
                    .record(&Value::Null, &frame["model"], &frame["usage"], false);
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
        let cmd = command(&scope, Some(target), &[]);
        let args: Vec<_> = cmd.get_args().map(|s| s.to_str().unwrap()).collect();
        assert!(args.contains(&"--ignore-user-config") && args.contains(&"read-only"));
        assert!(!args.iter().any(|arg| arg.contains("mcp_servers")));
        assert!(args.ends_with(&["resume", target, "-"]));
        assert!(!args.contains(&"--last") && !args.contains(&"--no-subagents"));
        assert!(args.contains(&"multi_agent") && args.contains(&"multi_agent_v2"));
    }
}
