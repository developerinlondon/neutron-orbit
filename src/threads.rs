//! Last interactive harness session observed for each Core conversation.
//! Rows are keyed by (senderDid, threadId) within one DID+host profile and
//! learned from successful interactive sends and local notice delivery.

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::path::Path;

use crate::routes;

const FILE: &str = "orbit-threads.json";
const MAX_ROWS: usize = 256;

pub(crate) struct Registry {
    did: String,
    host: String,
    // (senderDid, threadId, target), oldest first; re-learning moves a row
    // to the newest end so trimming drops the stalest conversation.
    rows: Vec<(String, String, String)>,
    changed: bool,
}

impl Registry {
    pub(crate) fn new(did: &str, host: &str) -> Self {
        Self {
            did: did.to_owned(),
            host: host.to_owned(),
            rows: Vec::new(),
            changed: false,
        }
    }

    pub fn load(dir: &Path, did: &str, host: &str) -> Result<Self> {
        let Some(text) = crate::setup::read(&dir.join(FILE), true)? else {
            return Ok(Self::new(did, host));
        };
        let saved: Value = serde_json::from_str(&text)?;
        ensure!(
            saved["did"] == did && saved["host"] == host,
            "thread registry belongs to another identity"
        );
        let rows = saved["threads"]
            .as_array()
            .context("missing thread registry rows")?;
        ensure!(rows.len() <= MAX_ROWS, "thread registry has too many rows");
        let mut registry = Self::new(did, host);
        let mut seen = HashSet::new();
        for row in rows {
            ensure!(
                row.as_object().is_some_and(|obj| obj.len() == 3),
                "unexpected thread registry field"
            );
            let (sender, thread) = routes::conversation(row)?;
            let target = row["target"].as_str().context("missing recorded session")?;
            crate::validate(host, target).context("invalid recorded session")?;
            ensure!(
                seen.insert((sender.to_owned(), thread.to_owned())),
                "ambiguous thread registry"
            );
            registry
                .rows
                .push((sender.to_owned(), thread.to_owned(), target.to_owned()));
        }
        Ok(registry)
    }

    // The listener and multiple interactive MCP bridges can all be running.
    // Serialize the entire read/modify/write, not just the final rename.
    pub fn record(dir: &Path, did: &str, host: &str, event: &Value, target: &str) -> Result<()> {
        let guard = std::fs::File::open(dir)?;
        guard.lock()?;
        let mut registry = Self::load(dir, did, host)?;
        registry.learn(event, target)?;
        registry.save(dir)
    }

    pub fn lookup(&self, event: &Value) -> Option<&str> {
        let (sender, thread) = routes::conversation(event).ok()?;
        self.rows
            .iter()
            .find(|(row_sender, row_thread, _)| row_sender == sender && row_thread == thread)
            .map(|(_, _, target)| target.as_str())
    }

    fn learn(&mut self, event: &Value, target: &str) -> Result<()> {
        let (sender, thread) = routes::conversation(event)?;
        crate::validate(&self.host, target).context("invalid delivering session")?;
        let row = (sender.to_owned(), thread.to_owned(), target.to_owned());
        if self.rows.contains(&row) {
            return Ok(());
        }
        self.rows
            .retain(|existing| !(existing.0 == row.0 && existing.1 == row.1));
        self.rows.push(row);
        while self.rows.len() > MAX_ROWS {
            self.rows.remove(0);
        }
        self.changed = true;
        Ok(())
    }

    fn save(&mut self, dir: &Path) -> Result<()> {
        if !self.changed {
            return Ok(());
        }
        let path = dir.join(FILE);
        let previous = crate::setup::read(&path, true)?;
        let threads: Vec<Value> = self
            .rows
            .iter()
            .map(|(sender, thread, target)| {
                json!({"senderDid":sender,"threadId":thread,"target":target})
            })
            .collect();
        let saved = json!({"did":self.did,"host":self.host,"threads":threads});
        crate::setup::save(&path, &saved.to_string(), previous.as_deref())?;
        self.changed = false;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const DID: &str = "did:key:zAgent";
    const THREAD: &str = "01KDAT08FJN86F52M1H0HDHNW1";
    const OTHER_THREAD: &str = "01KDAT08FJN86F52M1H0HDHNW2";
    const TARGET: &str = "0198f0ab-9999-7000-8000-0000000000df";
    const OTHER_TARGET: &str = "0198f0ab-9999-7000-8000-0000000000e0";

    fn event(sender: &str, thread: &str) -> Value {
        json!({"messageId":"01KDAT08FJN86F52M1H0HDHNW3","senderDid":sender,"threadId":thread})
    }

    #[test]
    fn records_are_scoped_to_one_conversation() {
        let mut registry = Registry::new(DID, "muse");
        let notice = event("did:key:zPeer", THREAD);
        registry.learn(&notice, TARGET).unwrap();
        assert_eq!(registry.lookup(&notice), Some(TARGET));
        assert_eq!(registry.lookup(&event("did:key:zOther", THREAD)), None);
        assert_eq!(registry.lookup(&event("did:key:zPeer", OTHER_THREAD)), None);
        assert_eq!(
            registry.lookup(&json!({"messageId":"01KDAT08FJN86F52M1H0HDHNW3"})),
            None
        );
        registry.learn(&notice, OTHER_TARGET).unwrap();
        assert_eq!(registry.lookup(&notice), Some(OTHER_TARGET));
        assert_eq!(registry.rows.len(), 1);
    }

    #[test]
    fn learning_rejects_a_session_the_harness_cannot_address() {
        let mut registry = Registry::new(DID, "muse");
        let notice = event("did:key:zPeer", THREAD);
        assert!(registry.learn(&notice, "--resume").is_err());
        assert_eq!(registry.lookup(&notice), None);
        let desktop = Registry::new(DID, "desktop");
        assert!(desktop.rows.is_empty());
        let mut desktop = desktop;
        assert!(desktop.learn(&notice, TARGET).is_err());
    }

    #[test]
    fn saved_records_round_trip_and_stay_bound_to_one_identity() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&dir).unwrap();
        let mut saved = Registry::new(DID, "muse");
        saved
            .learn(&event("did:key:zPeer", THREAD), TARGET)
            .unwrap();
        saved.save(&dir).unwrap();
        let loaded = Registry::load(&dir, DID, "muse").unwrap();
        assert_eq!(loaded.lookup(&event("did:key:zPeer", THREAD)), Some(TARGET));
        assert!(Registry::load(&dir, DID, "codex").is_err());
        assert!(Registry::load(&dir, "did:key:zOther", "muse").is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn simultaneous_sends_keep_both_conversations_across_restart() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&dir).unwrap();
        let cases = [(THREAD, TARGET), (OTHER_THREAD, OTHER_TARGET)];
        let start = std::sync::Barrier::new(cases.len());
        std::thread::scope(|scope| {
            let dir = &dir;
            let start = &start;
            for (thread, target) in cases {
                scope.spawn(move || {
                    start.wait();
                    Registry::record(dir, DID, "codex", &event("did:key:zPeer", thread), target)
                        .unwrap();
                });
            }
        });
        let loaded = Registry::load(&dir, DID, "codex").unwrap();
        for (thread, target) in cases {
            assert_eq!(loaded.lookup(&event("did:key:zPeer", thread)), Some(target));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn ambiguous_or_invalid_saved_rows_are_rejected() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join(FILE);
        let row = json!({"senderDid":"did:key:zPeer","threadId":THREAD,"target":TARGET});
        for rows in [
            json!([row.clone(), row.clone()]),
            json!([{"senderDid":"did:key:zPeer","threadId":THREAD,"target":"--target"}]),
            json!([{"senderDid":"did:key:zPeer","threadId":THREAD}]),
        ] {
            let saved = json!({"did":DID,"host":"muse","threads":rows});
            let previous = crate::setup::read(&path, true).unwrap();
            crate::setup::save(&path, &saved.to_string(), previous.as_deref()).unwrap();
            assert!(Registry::load(&dir, DID, "muse").is_err(), "{saved}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
