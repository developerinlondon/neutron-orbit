//! Keep both deliveries on disk until the running worker confirms the follow-up.
use super::{Delivery, Intent, deliver, disposition, prompt};
use crate::mcp::Incoming;
use serde_json::{Value, json};
use std::io::Write;
use std::process::ChildStdin;
use std::sync::{Arc, Mutex, mpsc};
use uuid::Uuid;

pub(super) struct Follow {
    id: String,
    pub(super) uuid: String,
    incoming: Incoming,
}

impl Follow {
    pub fn confirmed(&self, frame: &Value) -> bool {
        frame["user_message_uuid"] == self.uuid
            || frame["user_message_uuids"]
                .as_array()
                .is_some_and(|ids| ids.iter().any(|id| id == &self.uuid))
    }

    pub fn settle(
        self,
        worker: &mut super::Process,
        session: &str,
        combined: bool,
        ticket: &mut super::usage::Ticket,
    ) -> Option<String> {
        let result = if !combined {
            let delegated = self.incoming.delegation.is_some();
            let answer = super::cli::Turn::second(worker, session, &self, delegated)
                .map(|answer| disposition(answer, delegated, 0));
            ticket.next(&self.id);
            ticket.finish(&self.incoming, session, &mut worker.usage, &answer, 0);
            let answer = answer.ok()?;
            if matches!(answer, Intent::Pending { .. }) {
                return None;
            }
            if let Some(path) = self.incoming.receipt() {
                crate::setup::save(&path, &serde_json::to_string(&answer).ok()?, None).ok()?;
            }
            deliver(self.incoming, answer)
        } else {
            self.incoming.ack()
        };
        if result.is_err() {
            eprintln!("Orbit could not settle the follow-up. Keeping it queued.");
            return None;
        }
        Some(self.id)
    }
}

struct Slot {
    input: mpsc::Sender<String>,
    follow: Option<Follow>,
}

#[derive(Clone)]
pub(super) struct Stream {
    session: String,
    codex_turn: Option<String>,
    grant: Option<String>,
    profile: Arc<crate::mcp::Profile>,
    slot: Arc<Mutex<Option<Slot>>>,
}

fn frame(session: &str, data: &Value, uuid: &str, incoming: &Incoming) -> String {
    let content = if incoming.attachments.images.is_empty() {
        Value::String(prompt(data))
    } else {
        let mut blocks = vec![json!({"type":"text","text":prompt(data)})];
        blocks.extend(incoming.attachments.images.iter().map(|(mime,bytes)|json!({"type":"image","source":{"type":"base64","media_type":mime,"data":bytes}})));
        Value::Array(blocks)
    };
    json!({"type":"user","uuid":uuid,"session_id":session,"parent_tool_use_id":null,
        "message":{"role":"user","content":content}})
    .to_string()
}

impl Stream {
    pub fn start(pipe: ChildStdin, session: &str, incoming: &Incoming, data: &Value) -> Self {
        let first = frame(session, data, &Uuid::new_v4().to_string(), incoming);
        Self::open(pipe, session, incoming, Some(first), None)
    }

    pub fn codex(pipe: ChildStdin, session: &str, incoming: &Incoming, turn: &str) -> Self {
        Self::open(pipe, session, incoming, None, Some(turn.into()))
    }

    fn open(
        mut pipe: ChildStdin,
        session: &str,
        incoming: &Incoming,
        first: Option<String>,
        codex_turn: Option<String>,
    ) -> Self {
        let (input, messages) = mpsc::channel::<String>();
        // A full pipe must never block the inbox or the worker's deadline.
        std::thread::spawn(move || {
            for line in first.into_iter().chain(messages) {
                if writeln!(pipe, "{line}").is_err() {
                    break;
                }
            }
        });
        Self {
            session: session.into(),
            codex_turn,
            grant: incoming.delegation.clone(),
            profile: incoming.profile.clone(),
            slot: Arc::new(Mutex::new(Some(Slot {
                input,
                follow: None,
            }))),
        }
    }

    pub fn close(self) -> Option<Follow> {
        self.slot.lock().ok()?.take()?.follow
    }

    fn send(self, did: &str, event: &Value) -> anyhow::Result<()> {
        if self.slot.lock().is_ok_and(|s| s.is_none()) {
            return Ok(());
        }
        let Some((mut incoming, mut data)) = Incoming::read_scoped(self.profile, did, event)?
        else {
            return Ok(());
        };
        if data["may_reply"] != true
            || self.grant != incoming.delegation
            || incoming
                .receipt()
                .is_some_and(|p| p.try_exists().unwrap_or(true))
        {
            return Ok(());
        }
        incoming.prepare_parts(&mut data)?;
        incoming.unchanged()?;
        let uuid = Uuid::new_v4().to_string();
        let line = match self.codex_turn {
            Some(turn) => super::server::steer(&self.session, &turn, &data, &uuid, &incoming),
            None => frame(&self.session, &data, &uuid, &incoming),
        };
        if let Ok(mut state) = self.slot.lock()
            && let Some(slot) = state.as_mut()
            && slot.follow.is_none()
            && slot.input.send(line).is_ok()
        {
            slot.follow = Some(Follow {
                id: event["messageId"].as_str().unwrap_or_default().into(),
                uuid,
                incoming,
            });
        }
        Ok(())
    }
}

pub(super) fn same_conversation(a: &Value, b: &Value) -> bool {
    a["senderDid"] == b["senderDid"] && a["threadId"] == b["threadId"]
}

pub(super) fn forward(queue: &mut [Delivery], did: &str) {
    for i in 0..queue.len() {
        let (earlier, later) = queue.split_at_mut(i);
        let row = &later[0];
        if row.task.is_some()
            || row.attempt() != 0
            || row.delay != 0
            || row.event["login_required"] == true
        {
            continue;
        }
        if let Some(active) = earlier
            .iter_mut()
            .rev()
            .find(|r| same_conversation(&r.event, &row.event))
            && let Some(stream) = active.live.take()
            && stream.send(did, &row.event).is_err()
        {
            eprintln!("Orbit could not verify the follow-up. Keeping it queued.");
        }
    }
}
