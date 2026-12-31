//! One private app-server per delegated Codex turn. No foreground threads.
use super::{Intent, Job, Process, Scope, Turn, TurnLimit, intent, live::Stream, prompt};
use crate::mcp::Incoming;
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::io::Write;
use std::process::{ChildStdin, Command, Stdio};
use std::time::{Duration, Instant};

pub(super) struct Server {
    worker: Process,
    pipe: ChildStdin,
}

fn response(worker: &Process, id: u64, deadline: Instant) -> Result<Value> {
    loop {
        let frame = worker.next(deadline)?;
        if frame.get("id").is_some() {
            ensure!(
                frame["id"] == id && frame.get("method").is_none(),
                "unexpected Codex request"
            );
            return Ok(frame);
        }
    }
}

// Older clients can still use exec if initialization fails before any
// conversation or message is supplied. Never fall back after submission.
pub(super) fn connect(scope: &Scope<'_>, deadline: Instant) -> Option<Server> {
    initialize(scope.dir, deadline)
}

pub(super) fn weekly_limits(dir: &std::path::Path, deadline: Instant) -> Option<Value> {
    let mut server = initialize(dir, deadline)?;
    let request = json!({"method":"account/rateLimits/read","id":2,"params":{}});
    writeln!(server.pipe, "{request}").ok()?;
    let mut reply = response(&server.worker, 2, deadline).ok()?;
    Some(reply["result"]["rateLimits"].take())
}

fn initialize(dir: &std::path::Path, deadline: Instant) -> Option<Server> {
    let mut worker = Process::spawn(
        Command::new("codex")
            .current_dir(dir)
            .args(["app-server", "--stdio"])
            .stdin(Stdio::piped()),
    )
    .ok()?;
    let mut pipe = worker.take_input().ok()?;
    let init = json!({"method":"initialize","id":1,"params":{"clientInfo":{
        "name":"neutron-orbit","version":env!("CARGO_PKG_VERSION")}}});
    writeln!(pipe, "{init}").ok()?;
    let end = deadline.min(Instant::now() + Duration::from_secs(5));
    response(&worker, 1, end).ok()?["result"]["userAgent"].as_str()?;
    writeln!(pipe, "{}", json!({"method":"initialized"})).ok()?;
    Some(Server { worker, pipe })
}

fn request(session: &str, data: &Value, incoming: &Incoming) -> Value {
    let mut input = vec![json!({"type":"text","text":prompt(data)})];
    input.extend(
        incoming.attachments.images.iter().map(
            |(mime, bytes)| json!({"type":"image","url":format!("data:{mime};base64,{bytes}")}),
        ),
    );
    json!({"threadId":session,"input":input})
}

pub(super) fn steer(
    session: &str,
    turn: &str,
    data: &Value,
    uuid: &str,
    incoming: &Incoming,
) -> String {
    let mut params = request(session, data, incoming);
    params["expectedTurnId"] = json!(turn);
    params["clientUserMessageId"] = json!(uuid);
    json!({"id":4,"method":"turn/steer","params":params}).to_string()
}

pub(super) fn wake(
    Server {
        mut worker,
        mut pipe,
    }: Server,
    scope: &Scope<'_>,
    session: Option<&str>,
    deadline: Instant,
    incoming: Incoming,
    data: &Value,
) -> Result<Job> {
    let mut params =
        json!({"cwd":scope.dir,"approvalPolicy":"never","sandbox":"danger-full-access"});
    let method = if let Some(id) = session {
        params["threadId"] = json!(id);
        params["excludeTurns"] = json!(true);
        "thread/resume"
    } else {
        "thread/start"
    };
    writeln!(pipe, "{}", json!({"id":2,"method":method,"params":params}))?;
    let frame = response(&worker, 2, deadline)?;
    if let Some(id) = session
        && frame["error"]["code"] == -32600
        && frame["error"]["message"] == format!("no rollout found for thread id {id}")
    {
        return Err(super::MissingSession.into());
    }
    let result = &frame["result"];
    let id = result["thread"]["id"]
        .as_str()
        .context("missing Codex thread")?;
    crate::validate("codex", id)?;
    ensure!(
        session.is_none_or(|s| s == id)
            && result["sandbox"]["type"] == "dangerFullAccess"
            && result["approvalPolicy"] == "never",
        "unexpected Codex thread"
    );
    incoming.unchanged()?;
    let start = json!({"id":3,"method":"turn/start","params":request(id, data,&incoming)});
    // A large prompt can fill the pipe. Keep the startup deadline effective.
    let (writer, sent) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        if writeln!(pipe, "{start}").is_ok() {
            let _ = writer.send(pipe);
        }
    });
    let started = response(&worker, 3, deadline)?;
    let turn = started["result"]["turn"]["id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .context("no Codex turn")?;
    let pipe = sent.recv_timeout(deadline.saturating_duration_since(Instant::now()))?;
    worker.live = Some(Stream::codex(pipe, id, &incoming, turn));
    Ok(Job {
        worker,
        session: id.into(),
        incoming,
        turn: Turn::CodexServer(turn.into()),
    })
}

pub(super) fn finish(
    worker: &mut Process,
    session: &str,
    turn: &str,
    limit: TurnLimit,
) -> Result<Intent> {
    let mut answer = Value::Null;
    let mut accepted = false;
    let mut received = Value::Null;
    let mut answered = Value::Null;
    loop {
        let frame = worker.next(limit.deadline(Instant::now()))?;
        if frame.get("id").is_some() {
            ensure!(
                frame["id"] == 4 && frame.get("method").is_none(),
                "unexpected Codex request"
            );
            accepted = frame["result"]["turnId"] == turn && frame.get("error").is_none();
            continue;
        }
        let p = &frame["params"];
        if p["threadId"] != session {
            continue;
        }
        match frame["method"].as_str() {
            Some("thread/tokenUsage/updated") if p["turnId"] == turn => {
                let u = &p["tokenUsage"]["last"];
                let counts = json!({"input_tokens":u["inputTokens"],"output_tokens":u["outputTokens"],
                    "cached_input_tokens":u["cachedInputTokens"],"reasoning_output_tokens":u["reasoningOutputTokens"]});
                let total = &p["tokenUsage"]["total"];
                let id = json!(format!(
                    "{turn}/{}/{}",
                    total["inputTokens"], total["outputTokens"]
                ));
                worker.usage.record(&id, &p["model"], &counts, false);
            }
            Some("item/completed") if p["turnId"] == turn && p["item"]["type"] == "userMessage" => {
                received = p["item"]["clientId"].clone();
            }
            Some("item/completed")
                if p["turnId"] == turn
                    && p["item"]["type"] == "agentMessage"
                    && (p["item"]["phase"].is_null() || p["item"]["phase"] == "final_answer") =>
            {
                answer = p["item"]["text"].clone();
                answered = received.clone();
            }
            Some("turn/completed") if p["turn"]["id"] == turn => {
                ensure!(p["turn"]["status"] == "completed", "Codex turn failed");
                let follow = worker.live.take().and_then(Stream::close);
                if accepted
                    && let Some(f) = follow
                    && answered == f.uuid
                {
                    worker.follow = Some((f, true));
                }
                return intent(&answer);
            }
            _ => {}
        }
    }
}
