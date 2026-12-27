//! A single verified interjection can share a running Claude process.
//! Keep both deliveries on disk until Claude confirms the input UUID.
use super::{Delivery, Intent, deliver, disposition, prompt};
use crate::mcp::Incoming;
use serde_json::{Value, json};
use std::io::Write;
use std::process::ChildStdin;
use std::sync::{Arc, Mutex, mpsc};
use uuid::Uuid;

pub(super) struct Follow {
    id: String,
    uuid: String,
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
    ) -> Option<String> {
        let result = if !combined {
            let delegated = self.incoming.delegation.is_some();
            let answer = super::cli::Turn::second(worker, session, &self, delegated).ok()?;
            let answer = disposition(answer, delegated, 0);
            if matches!(answer, Intent::Pending {}) {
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
    grant: Option<String>,
    profile: Arc<crate::mcp::Profile>,
    slot: Arc<Mutex<Option<Slot>>>,
}

fn frame(session: &str, data: &Value, uuid: &str) -> String {
    json!({"type":"user","uuid":uuid,"session_id":session,"parent_tool_use_id":null,
        "message":{"role":"user","content":prompt(data)}})
    .to_string()
}

impl Stream {
    pub fn start(mut pipe: ChildStdin, session: &str, incoming: &Incoming, data: &Value) -> Self {
        let first = frame(session, data, &Uuid::new_v4().to_string());
        let (input, messages) = mpsc::channel::<String>();
        // A full pipe must never block the inbox or the worker's deadline.
        std::thread::spawn(move || {
            for line in std::iter::once(first).chain(messages) {
                if writeln!(pipe, "{line}").is_err() {
                    break;
                }
            }
        });
        Self {
            session: session.into(),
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
        let Some((incoming, data)) = Incoming::read_scoped(self.profile, did, event)? else {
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
        incoming.unchanged()?;
        let uuid = Uuid::new_v4().to_string();
        let line = frame(&self.session, &data, &uuid);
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
