//! OpenBot owns the task and its native permissions. Orbit binds one local
//! grant to one agent and keeps only opaque task and delivery references.
mod client;
mod grant;

use super::{Intent, Job, Process, intent, lookup, prompt};
use crate::{mcp, routes, setup};
use anyhow::{Context, Result, bail, ensure};
use client::Client;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use uuid::Uuid;

pub(crate) fn uuid(text: &str) -> bool {
    Uuid::parse_str(text).is_ok_and(|id| !id.is_nil() && id.to_string() == text)
}

pub(crate) fn valid_grant_name(name: &str) -> bool {
    (1..=48).contains(&name.len())
        && !name.starts_with("link-")
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

pub(crate) struct Approval {
    agent: String,
    pub grant: String,
    fingerprint: [u8; 32],
}

impl Approval {
    pub(crate) fn open(home: &Path, agent: String, grant: String) -> Result<Self> {
        let fingerprint = grant::check(home, &agent, &grant)?;
        Ok(Self {
            agent,
            grant,
            fingerprint,
        })
    }

    pub(crate) fn unchanged(&self, home: &Path) -> Result<()> {
        ensure!(
            self.fingerprint == grant::check(home, &self.agent, &self.grant)?,
            "OpenBot connection changed"
        );
        Ok(())
    }
}

fn home() -> Result<PathBuf> {
    Ok(PathBuf::from(
        std::env::var_os("HOME").context("missing HOME")?,
    ))
}

pub(super) fn installed() -> bool {
    Path::new(client::SCRIPT).is_file()
}

pub(crate) fn verify(agent: &str, grant: &str) -> Result<()> {
    let (client, mut process) = Client::connect(&home()?, agent, grant, Instant::now()+Duration::from_secs(30))
        .context("check OpenBot is running, Node is installed and the local connection shares only Tasks for this agent")?;
    drop(client);
    process.finish()
}

pub(super) struct Turn {
    client: Client,
    receipt: String,
}

impl Turn {
    pub(super) fn finish(
        mut self,
        worker: &mut Process,
        limit: super::TurnLimit,
    ) -> Result<Intent> {
        loop {
            let response = self.client.call(
                worker,
                limit.deadline(Instant::now()),
                "wait_for_task",
                json!({
                    "receipt":self.receipt,"seconds":25
                }),
            )?;
            ensure!(
                response["receipt"] == self.receipt,
                "unexpected OpenBot receipt"
            );
            match response["state"].as_str() {
                Some("completed") => {
                    let result = intent(&response["answer"])?;
                    drop(self.client);
                    worker.finish()?;
                    return Ok(result);
                }
                Some("queued" | "running" | "starting") => {}
                Some("waiting_for_person") => {
                    eprintln!("OpenBot is waiting for a person. Review the task in OpenBot.");
                    // OpenBot returns immediately while the approval is open.
                    std::thread::sleep(Duration::from_secs(15));
                }
                _ => bail!("OpenBot task did not complete"),
            }
        }
    }
}

fn submit(
    client: &mut Client,
    process: &Process,
    until: Instant,
    agent: &str,
    row: &mut Value,
    message: &Value,
    data: &Value,
) -> Result<()> {
    if row["message"] == *message {
        ensure!(
            row["receipt"].as_str().is_some_and(uuid),
            "invalid saved receipt"
        );
        return Ok(());
    }
    let text = prompt(data);
    ensure!(text.len() <= 100_000, "message too large for OpenBot");
    let mut args = json!({"requestId":message,"text":text});
    let new = row.get("target").is_none();
    let action = if new {
        args["agentId"] = json!(agent);
        "start_task"
    } else {
        args["taskRef"] = row["target"].clone();
        "send_task_message"
    };
    let reply = client.call(process, until, action, args)?;
    let task = &reply["taskRef"];
    let receipt = &reply["receipt"];
    ensure!(
        receipt.as_str().is_some_and(uuid)
            && if new {
                task == receipt
            } else {
                task == &row["target"] && receipt != task && receipt != &row["receipt"]
            },
        "unexpected OpenBot task"
    );
    row["target"] = task.clone();
    row["message"] = message.clone();
    row["receipt"] = receipt.clone();
    Ok(())
}

pub(super) fn wake(
    dir: &Path,
    did: &str,
    agent: &str,
    event: &Value,
    mut state: Value,
    previous: Option<&str>,
) -> Result<Option<Job>> {
    let (profile, grant) = mcp::openbot(agent, did, dir)?;
    let (sender, thread) = routes::conversation(event)?;
    let session = lookup(&state, did, "openbot", event)?.map(str::to_owned);
    if previous.is_none() {
        state["openbot_agent"] = json!(agent);
        state["openbot_grant"] = json!(grant);
    }
    ensure!(
        state["openbot_agent"] == agent && state["openbot_grant"] == grant,
        "different OpenBot binding"
    );
    let home = home()?;
    let (mut client, worker) = Client::connect(
        &home,
        agent,
        &grant,
        Instant::now() + Duration::from_secs(30),
    )?;
    let Some(input) = mcp::Incoming::read_bound(profile, did, event)? else {
        return Ok(None);
    };
    let Some((incoming, data)) = super::prepare(input, event, session.as_deref())? else {
        return Ok(None);
    };
    let rows = state["sessions"]
        .as_array_mut()
        .context("missing sessions")?;
    let row = if let Some(task) = session {
        rows.iter_mut()
            .find(|row| row["target"] == task)
            .context("missing task")?
    } else {
        rows.push(json!({"senderDid":sender,"threadId":thread}));
        rows.last_mut().context("missing task")?
    };
    incoming.unchanged()?;
    // Reconnects poll the existing receipt. Only a scheduled continuation
    // creates a new native turn on this same task.
    let request = match data["resume"].as_u64() {
        Some(attempt) => json!(format!(
            "{}-{attempt}",
            event["messageId"].as_str().context("missing message")?
        )),
        None => event["messageId"].clone(),
    };
    submit(
        &mut client,
        &worker,
        Instant::now() + Duration::from_secs(45),
        agent,
        row,
        &request,
        &data,
    )?;
    let receipt = row["receipt"]
        .as_str()
        .context("missing receipt")?
        .to_owned();
    let session = lookup(&state, did, "openbot", event)?
        .context("missing task")?
        .to_owned();
    let saved = state.to_string();
    if Some(saved.as_str()) != previous {
        setup::save(&dir.join("orbit-sessions.json"), &saved, previous)?;
    }
    Ok(Some(Job {
        worker,
        session,
        incoming,
        turn: super::Turn::OpenBot(Turn { client, receipt }),
    }))
}
