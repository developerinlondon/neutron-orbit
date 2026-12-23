use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::collections::HashMap;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Execution {
    #[default]
    Manual,
    ReadOnly,
    Reply,
}

impl Execution {
    pub fn name(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::ReadOnly => "read-only",
            Self::Reply => "reply",
        }
    }

    fn parse(agent: &Value, automatic: bool) -> Result<Self> {
        let Some(value) = agent.get("execution") else {
            return Ok(if automatic { Self::Reply } else { Self::Manual });
        };
        ensure!(automatic, "execution requires automatic sessions");
        [Self::Manual, Self::ReadOnly, Self::Reply]
            .into_iter()
            .find(|mode| value == mode.name())
            .context("execution must be manual, read-only or reply")
    }
}

#[derive(Default)]
pub(crate) struct Routes {
    sessions: HashMap<String, HashMap<String, String>>,
    pub resume: bool,
    pub automatic: bool,
    pub execution: Execution,
}

pub(crate) fn ulid(id: &str) -> bool {
    id.len() == 26
        && id.as_bytes()[0] <= b'7'
        && id
            .bytes()
            .all(|b| b"0123456789ABCDEFGHJKMNPQRSTVWXYZ".contains(&b))
}

pub(crate) fn valid_did(value: &str) -> bool {
    let Some((method, id)) = value.strip_prefix("did:").and_then(|s| s.split_once(':')) else {
        return false;
    };
    if method.is_empty()
        || !method
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        || id.is_empty()
        || id.ends_with(':')
    {
        return false;
    }
    let mut bytes = id.bytes();
    while let Some(b) = bytes.next() {
        if b == b'%' {
            if !(0..2).all(|_| bytes.next().is_some_and(|c| c.is_ascii_hexdigit())) {
                return false;
            }
        } else if !b.is_ascii_alphanumeric() && !b".-_:".contains(&b) {
            return false;
        }
    }
    true
}

pub(crate) fn conversation(row: &Value) -> Result<(&str, &str)> {
    let sender = row["senderDid"]
        .as_str()
        .filter(|s| valid_did(s))
        .context("missing or invalid senderDid")?;
    let thread = row["threadId"]
        .as_str()
        .filter(|s| ulid(s))
        .context("missing or invalid threadId")?;
    Ok((sender, thread))
}

impl Routes {
    pub fn parse(host: &str, agent: &Value) -> Result<Self> {
        let resume = match agent.get("resume") {
            Some(value) => {
                ensure!(host == "codex", "only Codex supports resume");
                value.as_bool().context("resume must be true or false")?
            }
            None => host == "codex",
        };
        let automatic = match agent.get("auto_sessions") {
            None => false,
            Some(value) => {
                ensure!(
                    matches!(host, "codex" | "muse"),
                    "only CLI bindings support automatic sessions"
                );
                value
                    .as_bool()
                    .context("auto_sessions must be true or false")?
            }
        };
        let mut routes = Self {
            sessions: HashMap::new(),
            resume,
            automatic,
            execution: Execution::parse(agent, automatic)?,
        };
        if let Some(value) = agent.get("routes") {
            ensure!(
                matches!(host, "codex" | "muse"),
                "routes require Codex or Muse"
            );
            let rows = value.as_array().context("routes must be an array")?;
            for row in rows {
                let (sender, thread) = conversation(row)?;
                let target = row["target"].as_str().context("missing route target")?;
                crate::validate(host, target).context("invalid conversation target")?;
                ensure!(
                    row.as_object().is_some_and(|obj| obj.len() == 3),
                    "unexpected route field"
                );
                let peers = routes.sessions.entry(thread.into()).or_default();
                ensure!(
                    peers.insert(sender.into(), target.into()).is_none(),
                    "repeated conversation route"
                );
            }
        }
        Ok(routes)
    }

    pub fn ordered(&self) -> bool {
        self.automatic || !self.sessions.is_empty()
    }

    pub fn count(&self) -> usize {
        self.sessions.values().map(HashMap::len).sum()
    }

    /// Only a complete, validated conversation may fall through to the inbox.
    pub fn session(&self, event: &Value) -> Result<Option<&str>> {
        if !self.ordered() {
            return Ok(None);
        }
        if event["messageId"].is_null() {
            ensure!(
                ["threadId", "senderDid"]
                    .iter()
                    .all(|k| event.get(*k) == Some(&Value::Null)),
                "incomplete empty notification"
            );
            return Ok(None);
        }
        let (sender, thread) = conversation(event)?;
        Ok(self
            .sessions
            .get(thread)
            .and_then(|peers| peers.get(sender))
            .map(String::as_str))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn route() -> Value {
        json!({
            "senderDid": "did:key:zExample",
            "threadId": "01KDAT08FJN86F52M1H0HDHNW1",
            "target": "74aa4f65-1221-4376-8155-d68d5cb6e650"
        })
    }

    #[test]
    fn require_local_explicit_unambiguous_conversation_routes() {
        let defaults = Routes::parse("codex", &json!({})).unwrap();
        assert!(defaults.resume && !defaults.ordered());
        assert!(
            !Routes::parse("muse", &json!({"routes":[]}))
                .unwrap()
                .ordered()
        );
        let duplicate = json!({"routes":[route(),route()]});
        assert!(Routes::parse("codex", &duplicate).is_err());
        assert!(Routes::parse("desktop", &json!({"routes":[route()]})).is_err());
        assert!(Routes::parse("muse", &json!({"resume":true})).is_err());
        assert!(Routes::parse("codex", &json!({"resume":"false"})).is_err());
        for (field, bad) in [
            ("target", "--resume"),
            ("command", "other"),
            ("senderDid", "did:key:abc\ncommand"),
            ("senderDid", "did:key:%ZZ"),
            ("threadId", "81KDAT08FJN86F52M1H0HDHNW1"),
        ] {
            let mut item = route();
            item[field] = json!(bad);
            assert!(Routes::parse("codex", &json!({"routes":[item]})).is_err());
        }
    }

    #[test]
    fn no_inbox_fallback_for_partial_or_malformed_ordered_replies() {
        let routes = Routes::parse("muse", &json!({"routes":[route()]})).unwrap();
        let idle = json!({"messageId":null,"threadId":null,"senderDid":null});
        assert_eq!(routes.session(&idle).unwrap(), None);
        for field in ["threadId", "senderDid"] {
            let mut missing = idle.clone();
            missing.as_object_mut().unwrap().remove(field);
            assert!(routes.session(&missing).is_err());
            let mut message = route();
            message["messageId"] = json!("01KDAT08FJN86F52M1H0HDHNW2");
            message[field] = json!("--target");
            assert!(routes.session(&message).is_err());
            message[field] = Value::Null;
            assert!(routes.session(&message).is_err());
        }
    }
}
