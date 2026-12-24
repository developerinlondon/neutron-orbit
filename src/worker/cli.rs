//! Headless CLI turns use the native transcript, never a foreground chat.
//! Only Orbit can read the assigned envelope or act on the returned intent.
use super::{Intent, Job, Process, Scope, conversation_key, intent, message_input};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::env;
use std::fs::DirBuilder;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;
use uuid::Uuid;

pub(super) fn validate(host: &str, id: &str) -> Result<()> {
    let valid = match host {
        "opencode" => id
            .strip_prefix("ses_")
            .is_some_and(|s| s.len() == 26 && s.bytes().all(|b| b.is_ascii_alphanumeric())),
        "claude" | "grok" => Uuid::parse_str(id).is_ok_and(|s| !s.is_nil() && s.to_string() == id),
        _ => false,
    };
    ensure!(valid, "invalid native session ID");
    Ok(())
}

pub(super) fn executable(host: &str) -> Result<PathBuf> {
    ensure!(crate::machine::cli(host), "unsupported CLI");
    let paths = env::var_os("PATH").context("missing PATH")?;
    let home = PathBuf::from(env::var_os("HOME").context("missing home")?);
    let fallback = match host {
        "grok" => Some(home.join(".grok/bin")),
        "opencode" => Some(home.join(".opencode/bin")),
        _ => None,
    };
    env::split_paths(&paths)
        .chain(fallback)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(host))
        .find(|path| {
            path.metadata()
                .is_ok_and(|m| m.is_file() && m.mode() & 0o111 != 0)
        })
        .context("CLI not installed")
}

fn private_login(path: &Path, uid: u32) -> Result<()> {
    let meta = path.symlink_metadata().context("missing CLI login")?;
    ensure!(
        path.is_absolute()
            && meta.is_file()
            && meta.uid() == uid
            && meta.mode() & 0o077 == 0
            && meta.nlink() == 1,
        "unsafe CLI login"
    );
    Ok(())
}

fn workspace(scope: &Scope<'_>, event: &Value) -> Result<PathBuf> {
    let path = scope.dir.join(conversation_key(scope.did, event)?);
    DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&path)?;
    let meta = path.symlink_metadata()?;
    ensure!(
        meta.is_dir() && meta.uid() == scope.dir.metadata()?.uid() && meta.mode() & 0o077 == 0,
        "unsafe CLI worker directory"
    );
    Ok(path)
}

fn claude(cmd: &mut Command, home: &Path) {
    // Safe mode keeps the native login while dropping personal instructions,
    // settings and hooks. Reject an init advertising tools or MCP servers too.
    cmd.env("HOME", home)
        .env("DISABLE_AUTOUPDATER", "1")
        .env("CLAUDE_CODE_DISABLE_AUTO_MEMORY", "1")
        .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1")
        .args([
            "--print",
            "--safe-mode",
            "--restricted",
            "--disable-slash-commands",
            "--no-chrome",
            "--strict-mcp-config",
            "--tools",
            "",
            "--permission-mode",
            "dontAsk",
            "--max-turns",
            "1",
            "--verbose",
            "--output-format",
            "stream-json",
        ]);
}

fn location(key: &str, default: PathBuf) -> PathBuf {
    env::var_os(key)
        .filter(|v| !v.is_empty())
        .map_or(default, PathBuf::from)
}

fn grok(cmd: &mut Command, home: &Path, dir: &Path) -> Result<()> {
    let native = location("GROK_HOME", home.join(".grok"));
    let auth = location("GROK_AUTH_PATH", native.join("auth.json"));
    private_login(&auth, home.metadata()?.uid())?;
    // Grok treats an empty allowlist as unset. Select one known tool and
    // remove it along with the otherwise always-on MCP meta-tools.
    cmd.env("GROK_HOME", dir.join(".grok"))
        .env("GROK_AUTH_PATH", auth)
        .args([
            "--single",
            "--verbatim",
            "--permission-mode",
            "dontAsk",
            "--no-memory",
            "--no-subagents",
            "--no-plan",
            "--disable-web-search",
            "--tools",
            "read_file",
            "--disallowed-tools",
            "read_file,search_tool,use_tool,Agent",
            "--deny",
            "Read",
            "--deny",
            "Bash",
            "--deny",
            "MCPTool",
            "--max-turns",
            "1",
            "--output-format",
            "streaming-messages-json",
        ]);
    Ok(())
}

fn opencode(cmd: &mut Command, model: &str) -> Result<()> {
    ensure!(crate::machine::valid_model(model), "missing approved model");
    let (provider, _) = model.split_once('/').context("missing provider")?;
    let config = json!({
        "autoupdate":false, "share":"disabled", "permission":{"*":"deny"},
        "model":model, "small_model":model, "enabled_providers":[provider],
        "agent":{"orbit":{"mode":"primary","permission":{"*":"deny"}}}
    });
    cmd.env("OPENCODE_DISABLE_AUTOUPDATE", "1")
        .env("OPENCODE_DISABLE_MODELS_FETCH", "1")
        .env("OPENCODE_DISABLE_CLAUDE_CODE", "1")
        .env("OPENCODE_DISABLE_PROJECT_CONFIG", "1")
        .env("OPENCODE_DISABLE_EXTERNAL_SKILLS", "1")
        .env("OPENCODE_CONFIG_CONTENT", config.to_string())
        .args([
            "run", "--pure", "--format", "json", "--agent", "orbit", "--model", model,
        ]);
    Ok(())
}

pub(super) enum Turn {
    Messages,
    OpenCode(String),
}

pub(super) fn wake(
    host: &str,
    scope: &Scope<'_>,
    event: &Value,
    session: Option<&str>,
    deadline: Instant,
) -> Result<Option<Job>> {
    let home = PathBuf::from(env::var_os("HOME").context("missing home")?);
    let dir = workspace(scope, event)?;
    let mut cmd = Command::new(executable(host)?);
    cmd.env_clear()
        .env("HOME", &dir)
        .env("PATH", env::var_os("PATH").context("missing PATH")?)
        .env("RAYON_NUM_THREADS", "2")
        .env("TOKIO_WORKER_THREADS", "2")
        .current_dir(&dir);
    match host {
        "claude" => claude(&mut cmd, &home),
        "grok" => grok(&mut cmd, &home, &dir)?,
        "opencode" => {
            let data = location("XDG_DATA_HOME", home.join(".local/share"));
            private_login(&data.join("opencode/auth.json"), home.metadata()?.uid())?;
            cmd.env("XDG_DATA_HOME", data)
                .env("OPENCODE_DB", dir.join("session.db"));
        }
        _ => bail!("unsupported automatic listener"),
    }
    let Some((incoming, data)) = crate::mcp::Incoming::read(host, scope.did, event)? else {
        return Ok(None);
    };
    let mut expected = session.map(str::to_owned);
    match host {
        "claude" | "grok" => {
            if let Some(id) = &expected {
                cmd.args(["--resume", id]);
            } else {
                let id = Uuid::new_v4().to_string();
                cmd.args(["--session-id", &id]);
                expected = Some(id);
            }
        }
        "opencode" => {
            let model = incoming.model().context("missing approved model")?;
            opencode(&mut cmd, model)?;
            if let Some(id) = session {
                cmd.args(["--session", id]);
            } else {
                cmd.args(["--title", "Orbit inbox"]);
            }
        }
        _ => bail!("unsupported automatic listener"),
    }
    let worker = Process::spawn(cmd.stdin(message_input(&dir, &data)?))?;
    let mut frame = worker.next(deadline)?;
    // Claude may invalidate its session list before publishing init.
    if host == "claude" && frame["type"] == "system" && frame["subtype"] == "ui_invalidate" {
        ensure!(
            frame["session_id"].as_str() == expected.as_deref(),
            "unexpected Claude prelude"
        );
        frame = worker.next(deadline)?;
    }
    let (turn, id) = Turn::start(host, &frame, expected.as_deref())?;
    Ok(Some(Job {
        worker,
        incoming,
        session: id,
        turn: super::Turn::Cli(turn),
    }))
}

impl Turn {
    fn start(host: &str, frame: &Value, expected: Option<&str>) -> Result<(Self, String)> {
        let (turn, key) = if host == "opencode" {
            let part = &frame["part"];
            let message = part["messageID"]
                .as_str()
                .filter(|s| !s.is_empty())
                .context("missing OpenCode message")?;
            ensure!(
                frame["type"] == "step_start"
                    && part["type"] == "step-start"
                    && part["sessionID"] == frame["sessionID"],
                "unexpected OpenCode turn"
            );
            (Self::OpenCode(message.into()), "sessionID")
        } else {
            ensure!(
                frame["type"] == "system"
                    && frame["subtype"] == "init"
                    && frame["tools"] == json!([])
                    && frame["mcp_servers"] == json!([])
                    && frame["permissionMode"] == "dontAsk",
                "unexpected CLI capabilities"
            );
            (Self::Messages, "session_id")
        };
        let id = frame[key].as_str().context("missing native session")?;
        validate(host, id)?;
        ensure!(expected.is_none_or(|s| s == id), "wrong CLI session");
        Ok((turn, id.into()))
    }

    fn finish_frame(&self, frame: &Value, id: &str, text: &mut String) -> Result<Option<Intent>> {
        match self {
            Self::Messages => {
                ensure!(frame["session_id"] == id, "unexpected worker session");
                match frame["type"].as_str() {
                    Some("rate_limit_event") => {}
                    Some("assistant") => {
                        let parts = frame["message"]["content"]
                            .as_array()
                            .context("invalid assistant message")?;
                        ensure!(
                            parts.iter().all(|part| matches!(
                                part["type"].as_str(),
                                Some("text" | "thinking" | "redacted_thinking")
                            )),
                            "unexpected worker action"
                        );
                    }
                    Some("result") => {
                        ensure!(
                            frame["subtype"] == "success" && frame["is_error"] == false,
                            "CLI turn failed"
                        );
                        return Ok(Some(intent(&frame["result"])?));
                    }
                    _ => bail!("unexpected CLI event"),
                }
            }
            Self::OpenCode(message) => {
                let part = &frame["part"];
                ensure!(
                    frame["sessionID"] == id
                        && part["sessionID"] == id
                        && part["messageID"] == *message,
                    "unexpected OpenCode message"
                );
                match frame["type"].as_str() {
                    Some("text") if part["type"] == "text" => {
                        text.push_str(part["text"].as_str().context("missing text")?);
                        ensure!(text.len() <= 65536, "oversized worker result");
                    }
                    Some("step_finish")
                        if part["type"] == "step-finish" && part["reason"] == "stop" =>
                    {
                        return Ok(Some(intent(&json!(text))?));
                    }
                    _ => bail!("unexpected OpenCode event"),
                }
            }
        }
        Ok(None)
    }

    pub(super) fn finish(self, worker: &mut Process, id: &str, until: Instant) -> Result<Intent> {
        let mut text = String::new();
        loop {
            let frame = worker.next(until)?;
            if let Some(result) = self.finish_frame(&frame, id, &mut text)? {
                worker.finish()?;
                return Ok(result);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workers_refuse_different_sessions_tools_and_unverified_terminal_results() {
        let session = Uuid::new_v4().to_string();
        let init = json!({
            "type":"system","subtype":"init","session_id":session,
            "permissionMode":"dontAsk","tools":[],"mcp_servers":[]
        });
        let (turn, _) = Turn::start("grok", &init, Some(&session)).unwrap();
        assert!(Turn::start("grok", &init, Some("other")).is_err());
        for (key, bad) in [
            ("permissionMode", json!("bypassPermissions")),
            ("tools", json!(["shell"])),
            ("mcp_servers", json!(["foreign"])),
            ("session_id", json!("--continue")),
        ] {
            let mut changed = init.clone();
            changed[key] = bad;
            assert!(Turn::start("claude", &changed, None).is_err());
        }
        let mut result = json!({"session_id":session,"type":"result","subtype":"success",
            "is_error":false,"result":r#"{"action":"reply","body":"hello"}"#});
        let finish = |event: &Value| turn.finish_frame(event, &session, &mut String::new());
        assert!(matches!(finish(&result), Ok(Some(Intent::Reply { .. }))));
        result["is_error"] = json!(true);
        assert!(finish(&result).is_err());
        result["is_error"] = json!(false);
        result["session_id"] = json!(Uuid::new_v4().to_string());
        assert!(finish(&result).is_err());
    }

    #[test]
    fn opencode_ties_every_frame_to_the_accepted_turn_and_never_uses_a_title() {
        let id = "ses_0123456789abcdefghijklmnop";
        let part = json!({"type":"step-start","messageID":"m1","sessionID":id});
        let mut event = json!({"type":"step_start","sessionID":id,"part":part});
        let (turn, _) = Turn::start("opencode", &event, None).unwrap();
        assert!(Turn::start("opencode", &event, Some("other")).is_err());
        assert!(validate("opencode", "ses_../../other").is_err());
        let mut text = r#"{"action":"silent"}"#.to_string();
        event["type"] = json!("step_finish");
        event["part"]["type"] = json!("step-finish");
        event["part"]["reason"] = json!("tool-calls");
        assert!(turn.finish_frame(&event, id, &mut text).is_err());
        event["part"]["reason"] = json!("stop");
        event["part"]["messageID"] = json!("m2");
        assert!(turn.finish_frame(&event, id, &mut text).is_err());
    }
}
