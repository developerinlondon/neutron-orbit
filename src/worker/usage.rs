//! Token counters only. A reporting error must never cause a message replay.
use super::Intent;
use crate::mcp::Incoming;
use anyhow::{Context, Result, ensure};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{DirBuilder, File};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::PathBuf;
use std::time::UNIX_EPOCH;
use uuid::Uuid;

#[derive(Default, Serialize)]
pub(super) struct Counts {
    calls: BTreeMap<String, Call>,
}

#[derive(Serialize)]
struct Call {
    model: Option<String>,
    input_tokens: u64,
    cache_read: Option<u64>,
    cache_write: Option<u64>,
    output_tokens: u64,
    reasoning: Option<u64>,
}

fn model(v: &Value) -> Option<String> {
    let name = v.as_str()?;
    (name.len() <= 128
        && !name.is_empty()
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_.:/".contains(&c)))
    .then(|| name.to_owned())
}

fn key(id: &str) -> String {
    hex::encode(Sha256::digest(id.as_bytes()))
}

impl Counts {
    pub fn record(&mut self, id: &Value, name: &Value, usage: &Value, fresh: bool) {
        let (Some(input), Some(output)) = (
            usage["input_tokens"].as_u64(),
            usage["output_tokens"].as_u64(),
        ) else {
            return;
        };
        let read = [
            "cache_read_input_tokens",
            "cached_input_tokens",
            "cache_read_tokens",
            "cached_tokens",
        ]
        .into_iter()
        .find_map(|k| usage[k].as_u64());
        let write = [
            "cache_creation_input_tokens",
            "cache_write_input_tokens",
            "cache_write_tokens",
        ]
        .into_iter()
        .find_map(|k| usage[k].as_u64());
        let Some(cached) = read
            .unwrap_or_default()
            .checked_add(write.unwrap_or_default())
        else {
            return;
        };
        let Some(total) = (if fresh {
            input.checked_add(cached)
        } else {
            Some(input)
        }) else {
            return;
        };
        if total < cached {
            return;
        }
        let call = Call {
            model: model(name),
            input_tokens: total,
            cache_read: read,
            cache_write: write,
            output_tokens: output,
            reasoning: usage["reasoning_tokens"]
                .as_u64()
                .or_else(|| usage["reasoning_output_tokens"].as_u64())
                .filter(|n| *n <= output),
        };
        let id = id
            .as_str()
            .map(key)
            .unwrap_or_else(|| Uuid::new_v4().simple().to_string());
        self.calls.insert(id, call);
    }

    pub fn cli(&mut self, frame: &Value) {
        match frame["type"].as_str() {
            Some("assistant") => {
                let m = &frame["message"];
                self.record(&m["id"], &m["model"], &m["usage"], true);
            }
            Some("result") if self.calls.is_empty() => {
                self.record(&Value::Null, &frame["model"], &frame["usage"], true);
            }
            Some("step_finish") => {
                let p = &frame["part"];
                let t = &p["tokens"];
                let usage = json!({"input_tokens":t["input"],"output_tokens":t["output"],
                    "cache_read_tokens":t["cache"]["read"],"cache_write_tokens":t["cache"]["write"],
                    "reasoning_tokens":t["reasoning"]});
                self.record(&p["id"], &p["modelID"], &usage, true);
            }
            _ => {}
        }
    }
}

pub(super) struct Ticket {
    host: String,
    agent: String,
    thread: String,
    message: String,
}

impl Ticket {
    pub fn new(host: &str, did: &str, event: &Value) -> Self {
        Self {
            host: host.to_owned(),
            agent: key(did),
            thread: event["threadId"].as_str().unwrap_or_default().to_owned(),
            message: event["messageId"].as_str().unwrap_or_default().to_owned(),
        }
    }

    pub fn finish(
        &self,
        incoming: &Incoming,
        session: &str,
        counts: &mut Counts,
        answer: &Result<Intent>,
        attempt: u64,
    ) {
        let outcome = match answer {
            Ok(Intent::Silent {}) => "silent",
            Ok(Intent::Pending { .. }) => "pending",
            Ok(Intent::Review {}) => "review",
            Ok(Intent::Reply { .. }) => "reply",
            Ok(Intent::Complete { .. }) => "complete",
            Ok(Intent::Blocked { .. }) => "blocked",
            Err(_) => "error",
        };
        let calls = std::mem::take(counts).calls;
        let reason = calls.is_empty().then_some("worker_did_not_report_usage");
        let row = json!({"version":1,"id":Uuid::new_v4().to_string(),"at":UNIX_EPOCH.elapsed().unwrap_or_default().as_secs(),
              "app":self.host,"agent":self.agent,"session_id":session,"thread_id":self.thread,"message_id":self.message,
              "task_id":incoming.task_id,"delegation_id":incoming.delegation,"attempt":attempt,"outcome":outcome,
              "model":incoming.model(),"calls":calls,"reason":reason});
        if self.append(row).is_err() {
            eprintln!("Orbit could not record worker usage.");
        }
    }

    pub fn next(&mut self, id: &str) {
        self.message = id.to_owned();
    }

    fn append(&self, row: Value) -> Result<()> {
        let home = PathBuf::from(std::env::var_os("HOME").context("missing HOME")?);
        let uid = home.metadata()?.uid();
        let dir = home
            .join(".local/share/neutron-orbit/workers")
            .join(&self.host)
            .join(&self.agent);
        DirBuilder::new().mode(0o700).recursive(true).create(&dir)?;
        let meta = dir.symlink_metadata()?;
        ensure!(
            meta.is_dir() && meta.uid() == uid && meta.mode() & 0o077 == 0,
            "unsafe accounting directory"
        );
        let path = dir.join("usage.jsonl");
        if let Ok(meta) = path.symlink_metadata() {
            ensure!(
                meta.is_file()
                    && meta.uid() == uid
                    && meta.nlink() == 1
                    && meta.mode() & 0o077 == 0,
                "unsafe accounting file"
            );
        }
        let mut file = File::options()
            .append(true)
            .create(true)
            .mode(0o600)
            .open(&path)?;
        let meta = file.metadata()?;
        let current = path.symlink_metadata()?;
        ensure!(
            current.is_file()
                && meta.dev() == current.dev()
                && meta.ino() == current.ino()
                && meta.nlink() == 1
                && meta.uid() == uid
                && meta.mode() & 0o077 == 0,
            "accounting file changed"
        );
        let mut line = serde_json::to_vec(&row)?;
        line.push(b'\n');
        file.lock()?;
        file.write_all(&line)?;
        Ok(())
    }
}
