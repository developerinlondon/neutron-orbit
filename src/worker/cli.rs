//! Headless CLI turns use the native transcript, never a foreground chat.
//! Only a verified delegation enables native tools. Orbit handles the reply.
use super::{Intent, Job, Process, Scope, conversation_key, intent, message_input};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::env;
use std::fs::DirBuilder;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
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

fn claude(cmd: &mut Command, home: &Path, delegated: bool) {
    // Claude Code looks up its macOS Keychain account by USER.
    #[cfg(target_os = "macos")]
    if let Some(user) = env::var_os("USER").filter(|user| !user.is_empty()) {
        cmd.env("USER", user);
    }
    // Safe mode skips customisations and hooks while retaining native tools.
    cmd.env("HOME", home)
        .env("DISABLE_AUTOUPDATER", "1")
        .env("CLAUDE_CODE_DISABLE_AUTO_MEMORY", "1")
        .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1")
        .args(["--print", "--safe-mode"]);
    if !delegated {
        cmd.arg("--restricted");
    }
    cmd.args([
        "--disable-slash-commands",
        "--no-chrome",
        "--strict-mcp-config",
    ]);
    if delegated {
        cmd.args(["--permission-mode", "bypassPermissions"]);
    } else {
        cmd.args([
            "--tools",
            "",
            "--permission-mode",
            "dontAsk",
            "--max-turns",
            "1",
        ]);
    }
    cmd.args([
        "--verbose",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
    ]);
}

fn location(key: &str, default: PathBuf) -> PathBuf {
    env::var_os(key)
        .filter(|v| !v.is_empty())
        .map_or(default, PathBuf::from)
}

// The private working directory doubles as HOME. Retain native session
// state across turns, but do not load startup files left by a previous task.
fn check_workspace_config(dir: &Path, paths: &[&str]) -> Result<()> {
    for path in paths {
        let file = dir.join(path);
        ensure!(
            !file.is_symlink() && !file.try_exists()?,
            "unexpected CLI workspace configuration"
        );
    }
    Ok(())
}

fn check_grok_config(dir: &Path) -> Result<()> {
    // Grok writes its stock marketplace list on first launch, even with no plugins.
    const STOCK: &str = include_str!("grok-default.toml");
    let native = dir.join(".grok");
    ensure!(!native.is_symlink(), "unexpected Grok home");
    let file = native.join("config.toml");
    if file.try_exists()? || file.is_symlink() {
        let meta = file.symlink_metadata()?;
        ensure!(
            meta.is_file()
                && meta.len() == STOCK.len() as u64
                && meta.uid() == dir.metadata()?.uid()
                && crate::setup::read(&file, true)?.as_deref() == Some(STOCK),
            "unexpected Grok configuration"
        );
    }
    Ok(())
}

fn grok(cmd: &mut Command, home: &Path, dir: &Path, delegated: bool) -> Result<()> {
    let native = location("GROK_HOME", home.join(".grok"));
    let auth = location("GROK_AUTH_PATH", native.join("auth.json"));
    private_login(&auth, home.metadata()?.uid())?;
    check_grok_config(dir)?;
    check_workspace_config(
        dir,
        &[
            ".grok/managed_config.toml",
            ".grok/requirements.toml",
            ".grok/hooks",
            ".grok/lsp.json",
            ".grok/agents",
            ".grok/skills",
            ".grok/plugins",
            ".grok/rules",
            ".agents",
            ".claude",
            ".claude.json",
            ".cursor",
            ".mcp.json",
            "AGENTS.md",
            "GROK.md",
            "CLAUDE.md",
        ],
    )?;
    cmd.env("GROK_HOME", dir.join(".grok"))
        .env("GROK_AUTH_PATH", auth);
    grok_flags(cmd, delegated);
    Ok(())
}

fn grok_flags(cmd: &mut Command, delegated: bool) {
    cmd.args(["--single", "--verbatim", "--no-memory", "--no-plan"]);
    if delegated {
        cmd.args([
            "--permission-mode",
            "bypassPermissions",
            "--sandbox",
            "disabled",
        ]);
    } else {
        // Grok treats an empty allowlist as unset. Select one known tool and
        // remove it along with the otherwise always-on MCP meta-tools.
        cmd.args([
            "--no-subagents",
            "--permission-mode",
            "dontAsk",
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
        ]);
    }
    cmd.args(["--output-format", "streaming-messages-json"]);
}

fn opencode_mode(cmd: &Command, dir: &Path, deadline: Instant) -> Result<&'static str> {
    let mut probe = Command::new(cmd.get_program())
        .env_clear()
        .env("HOME", dir)
        .env("PATH", env::var_os("PATH").context("missing PATH")?)
        .env("OPENCODE_DISABLE_AUTOUPDATE", "1")
        .env("OPENCODE_DISABLE_MODELS_FETCH", "1")
        .current_dir(dir)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    while probe.try_wait()?.is_none() {
        if Instant::now() >= deadline {
            let _ = probe.kill();
            let _ = probe.wait();
            bail!("OpenCode version check timed out");
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let output = probe.wait_with_output()?;
    ensure!(output.status.success(), "OpenCode version check failed");
    let version = std::str::from_utf8(&output.stdout)?.trim();
    match version
        .strip_prefix("opencode v")
        .unwrap_or(version)
        .split('.')
        .next()
    {
        Some("1") => Ok("--pure"),
        Some("2") => Ok("--standalone"),
        _ => bail!("unsupported OpenCode version"),
    }
}

fn opencode(
    cmd: &mut Command,
    model: &str,
    delegated: bool,
    mode: &str,
    data: &Path,
) -> Result<()> {
    ensure!(crate::machine::valid_model(model), "missing approved model");
    let (provider, id) = model.split_once('/').context("missing provider")?;
    let permission = if delegated { "allow" } else { "deny" };
    let mut config = json!({
        "autoupdate":false, "share":"disabled", "permission":{"*":permission},
        "model":model, "small_model":model, "enabled_providers":[provider],
        "agent":{"orbit":{"mode":"primary","permission":{"*":permission}}}
    });
    if mode == "--standalone" {
        // A fresh v2 database imports every login from XDG_DATA_HOME. Keep
        // that directory private and resolve just the approved API login.
        let auth: Value = serde_json::from_slice(&std::fs::read(data.join("opencode/auth.json"))?)?;
        let login = &auth[provider];
        ensure!(login["type"] == "api", "OpenCode 2 requires an API login");
        let key = login["key"]
            .as_str()
            .filter(|s| !s.is_empty())
            .context("missing OpenCode API login")?;
        cmd.env("ORBIT_PROVIDER_KEY", key);
        config["provider"][provider]["options"]["apiKey"] = json!("{env:ORBIT_PROVIDER_KEY}");
    } else {
        cmd.env("XDG_DATA_HOME", data);
    }
    if provider == "openscale" {
        let entry = &mut config["provider"][provider];
        entry["npm"] = json!("@ai-sdk/openai-compatible");
        entry["name"] = json!("OpenScale");
        entry["options"]["baseURL"] = json!("https://api.openscale.so/v1");
        entry["models"][id] = json!({"name":id});
    }
    cmd.env("OPENCODE_DISABLE_AUTOUPDATE", "1")
        .env("OPENCODE_DISABLE_MODELS_FETCH", "1")
        .env("OPENCODE_DISABLE_CLAUDE_CODE", "1")
        .env("OPENCODE_DISABLE_PROJECT_CONFIG", "1")
        .env("OPENCODE_CONFIG_PROJECT_DISABLE", "1")
        .env("OPENCODE_DISABLE_EXTERNAL_SKILLS", "1")
        .env("OPENCODE_CONFIG_CONTENT", config.to_string())
        .args([
            "run", mode, "--format", "json", "--agent", "orbit", "--model", model,
        ]);
    if delegated {
        cmd.arg("--auto");
    }
    Ok(())
}

pub(super) enum Turn {
    Messages {
        delegated: bool,
        claude: bool,
    },
    OpenCode {
        delegated: bool,
        message: Option<String>,
    },
}

pub(super) fn wake(
    host: &str,
    scope: &Scope<'_>,
    event: &Value,
    session: Option<&str>,
    deadline: Instant,
    input: (crate::mcp::Incoming, Value),
) -> Result<Option<Job>> {
    let (incoming, data) = input;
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
        "claude" => claude(&mut cmd, &home, scope.delegated),
        "grok" => grok(&mut cmd, &home, &dir, scope.delegated)?,
        "opencode" => {
            let data = location("XDG_DATA_HOME", home.join(".local/share"));
            private_login(&data.join("opencode/auth.json"), home.metadata()?.uid())?;
            check_workspace_config(
                &dir,
                &[".opencode", "opencode.json", "opencode.jsonc", "AGENTS.md"],
            )?;
            check_workspace_config(
                &dir.join(".config/opencode"),
                &[
                    "config",
                    "config.json",
                    "opencode.json",
                    "opencode.jsonc",
                    "AGENTS.md",
                    "agent",
                    "agents",
                    "tool",
                    "tools",
                    "plugin",
                    "plugins",
                ],
            )?;
            cmd.env("OPENCODE_DB", dir.join("session.db"));
            let model = incoming.model().context("missing approved model")?;
            let mode = opencode_mode(&cmd, &dir, deadline)?;
            opencode(&mut cmd, model, scope.delegated, mode, &data)?;
        }
        _ => bail!("unsupported automatic listener"),
    }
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
            if let Some(id) = session {
                cmd.args(["--session", id]);
            } else {
                cmd.args(["--title", "Orbit inbox"]);
            }
        }
        _ => bail!("unsupported automatic listener"),
    }
    let worker = if host == "claude" {
        let mut worker = Process::spawn(cmd.stdin(Stdio::piped()))?;
        let id = expected.as_deref().context("missing Claude session")?;
        worker.live = Some(super::live::Stream::start(
            worker.take_input()?,
            id,
            &incoming,
            &data,
        ));
        worker
    } else {
        Process::spawn(cmd.stdin(message_input(&dir, &data)?))?
    };
    let mut frame = worker.next(deadline)?;
    // Claude may invalidate its session list before publishing init.
    while host == "claude"
        && (frame["type"] == "command_lifecycle"
            || (frame["type"] == "system" && frame["subtype"] == "ui_invalidate"))
    {
        ensure!(
            frame["session_id"].as_str() == expected.as_deref(),
            "unexpected Claude prelude"
        );
        frame = worker.next(deadline)?;
    }
    if host == "claude"
        && session.is_some()
        && frame["session_id"].as_str() == session
        && frame["type"] == "result"
        && frame["is_error"] == true
        && frame["num_turns"] == 0
        && frame["startup_failure_reason"] == "resume_target_not_found"
    {
        return Err(super::MissingSession.into());
    }
    let (turn, id) = Turn::start(host, &frame, expected.as_deref(), scope.delegated)?;
    Ok(Some(Job {
        worker,
        incoming,
        session: id,
        turn: super::Turn::Cli(turn),
    }))
}

#[derive(Debug)]
pub(super) struct LoginRequired;

impl std::fmt::Display for LoginRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Claude Code is not logged in")
    }
}

impl std::error::Error for LoginRequired {}

fn login_error(frame: &Value) -> bool {
    let diagnostic = |text: &Value| {
        text.as_str().is_some_and(|s| {
            matches!(
                s.trim(),
                "Not logged in" | "Not logged in · Please run /login"
            )
        })
    };
    match frame["type"].as_str() {
        Some("result") => frame["is_error"] == true && diagnostic(&frame["result"]),
        Some("assistant") if frame["error"] == "authentication_failed" => {
            diagnostic(&frame["message"]["content"][0]["text"])
        }
        Some("error") => diagnostic(&frame["message"]) || diagnostic(&frame["error"]["message"]),
        _ => false,
    }
}

impl Turn {
    fn start(
        host: &str,
        frame: &Value,
        expected: Option<&str>,
        delegated: bool,
    ) -> Result<(Self, String)> {
        if host == "claude"
            && login_error(frame)
            && frame["session_id"]
                .as_str()
                .is_none_or(|id| Some(id) == expected)
        {
            return Err(LoginRequired.into());
        }
        let (turn, key) = if host == "opencode" {
            let message = Some(open_code_step(frame)?);
            (Self::OpenCode { delegated, message }, "sessionID")
        } else {
            let capabilities = if delegated {
                frame["permissionMode"] == "bypassPermissions"
                    && frame["tools"]
                        .as_array()
                        .is_some_and(|tools| !tools.is_empty())
            } else {
                frame["permissionMode"] == "dontAsk" && frame["tools"] == json!([])
            };
            ensure!(
                frame["type"] == "system"
                    && frame["subtype"] == "init"
                    && frame["mcp_servers"] == json!([])
                    && capabilities,
                "unexpected CLI capabilities"
            );
            (
                Self::Messages {
                    delegated,
                    claude: host == "claude",
                },
                "session_id",
            )
        };
        let id = frame[key].as_str().context("missing native session")?;
        validate(host, id)?;
        ensure!(expected.is_none_or(|s| s == id), "wrong CLI session");
        Ok((turn, id.into()))
    }

    fn finish_frame(
        &mut self,
        frame: &Value,
        id: &str,
        text: &mut String,
    ) -> Result<Option<Intent>> {
        match self {
            Self::Messages { delegated, claude } => {
                ensure!(frame["session_id"] == id, "unexpected worker session");
                if *claude && login_error(frame) {
                    return Err(LoginRequired.into());
                }
                match frame["type"].as_str() {
                    Some("command_lifecycle") if *claude => {}
                    Some("system") if *claude && frame["subtype"] == "init" => {
                        Self::start("claude", frame, Some(id), *delegated)?;
                    }
                    Some("rate_limit_event") => {}
                    // Tool output and intermediate assistant prose must never
                    // become a reply. Only the successful result is parsed.
                    Some("assistant" | "user" | "tool_progress" | "tool_use_summary")
                        if *delegated => {}
                    Some("system") if *delegated && frame["subtype"] != "init" => {}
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
            Self::OpenCode { delegated, message } => {
                let part = &frame["part"];
                ensure!(frame["sessionID"] == id, "unexpected OpenCode session");
                let Some(current) = message.as_deref() else {
                    *message = Some(open_code_step(frame)?);
                    return Ok(None);
                };
                ensure!(
                    part["sessionID"] == id && part["messageID"] == current,
                    "unexpected OpenCode message"
                );
                match frame["type"].as_str() {
                    Some("tool_use") if *delegated && part["type"] == "tool" => {}
                    Some("text") if part["type"] == "text" => {
                        text.push_str(part["text"].as_str().context("missing text")?);
                        ensure!(text.len() <= 65536, "oversized worker result");
                    }
                    Some("step_finish")
                        if part["type"] == "step-finish" && part["reason"] == "stop" =>
                    {
                        return Ok(Some(intent(&json!(text))?));
                    }
                    Some("step_finish")
                        if *delegated
                            && part["type"] == "step-finish"
                            && part["reason"] == "tool-calls" =>
                    {
                        // The following model step may have a new message ID.
                        text.clear();
                        *message = None;
                    }
                    _ => bail!("unexpected OpenCode event"),
                }
            }
        }
        Ok(None)
    }

    pub(super) fn finish(
        mut self,
        worker: &mut Process,
        id: &str,
        limit: super::TurnLimit,
    ) -> Result<Intent> {
        let mut text = String::new();
        loop {
            let frame = worker.next(limit.deadline(Instant::now()))?;
            let result = self.finish_frame(&frame, id, &mut text)?;
            worker.usage.cli(&frame);
            if let Some(result) = result {
                if let Some(stream) = worker.live.take()
                    && let Some(follow) = stream.close()
                {
                    let combined = follow.confirmed(&frame);
                    worker.follow = Some((follow, combined));
                    if !combined {
                        return Ok(result);
                    }
                }
                worker.finish()?;
                return Ok(result);
            }
        }
    }

    pub(super) fn second(
        worker: &mut Process,
        id: &str,
        follow: &super::live::Follow,
        delegated: bool,
    ) -> Result<Intent> {
        let mut turn = Self::Messages {
            delegated,
            claude: true,
        };
        let limit = super::TurnLimit::new(delegated, Instant::now());
        loop {
            let frame = worker.next(limit.deadline(Instant::now()))?;
            let answer = turn.finish_frame(&frame, id, &mut String::new())?;
            worker.usage.cli(&frame);
            if let Some(answer) = answer {
                ensure!(follow.confirmed(&frame), "unconfirmed follow-up");
                worker.finish()?;
                return Ok(answer);
            }
        }
    }
}

fn open_code_step(frame: &Value) -> Result<String> {
    let part = &frame["part"];
    ensure!(
        frame["type"] == "step_start"
            && part["type"] == "step-start"
            && part["sessionID"] == frame["sessionID"],
        "unexpected OpenCode turn"
    );
    part["messageID"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .context("missing OpenCode message")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_private_stock_grok_file_allows_a_second_turn() {
        use std::fs;
        use std::os::unix::fs::symlink;
        let dir = env::temp_dir().join(Uuid::new_v4().to_string());
        let native = dir.join(".grok");
        fs::create_dir_all(&native).unwrap();
        let config = native.join("config.toml");
        let stock = include_str!("grok-default.toml");
        assert!(check_grok_config(&dir).is_ok());
        crate::setup::save(&config, stock, None).unwrap();
        assert!(check_grok_config(&dir).is_ok());
        fs::write(&config, stock.replace("xai-org", "example")).unwrap();
        assert!(check_grok_config(&dir).is_err());
        fs::remove_file(&config).unwrap();
        let outside = dir.join("outside");
        crate::setup::save(&outside, stock, None).unwrap();
        symlink(&outside, &config).unwrap();
        assert!(check_grok_config(&dir).is_err());
        fs::remove_dir_all(&native).unwrap();
        symlink(&dir, &native).unwrap();
        assert!(check_grok_config(&dir).is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_a_claude_error_for_the_expected_session_can_report_missing_login() {
        let session = Uuid::new_v4().to_string();
        let message = "Not logged in · Please run /login";
        let mut frame = json!({"type":"assistant","session_id":session,
            "message":{"content":[{"type":"text","text":message}]}});
        assert!(!login_error(&frame));
        frame["error"] = json!("authentication_failed");
        let result = json!({"type":"result","subtype":"success","session_id":session,
            "is_error":true,"result":message});
        for error in [frame, result] {
            let mut turn = Turn::Messages {
                delegated: true,
                claude: true,
            };
            let mut text = String::new();
            assert!(matches!(turn.finish_frame(&error, &session, &mut text),
                Err(e) if e.is::<LoginRequired>()));
            assert!(matches!(turn.finish_frame(&error, "wrong", &mut text),
                Err(e) if !e.is::<LoginRequired>()));
            assert!(!matches!(Turn::start("grok", &error, Some(&session), true),
                Err(e) if e.is::<LoginRequired>()));
        }
    }

    #[test]
    fn only_delegated_workers_use_native_permissions() {
        for delegated in [false, true] {
            let mut cmd = Command::new("claude");
            claude(&mut cmd, Path::new("/home/test"), delegated);
            let has = |flag: &str| cmd.get_args().any(|arg| arg == flag);
            assert!(has("--safe-mode") && has("--strict-mcp-config"));
            assert_eq!(has("bypassPermissions"), delegated);
            assert_eq!(has("--restricted"), !delegated);
            assert_eq!(has("--max-turns"), !delegated);

            let mut cmd = Command::new("grok");
            grok_flags(&mut cmd, delegated);
            let has = |flag: &str| cmd.get_args().any(|arg| arg == flag);
            assert_eq!(has("bypassPermissions"), delegated);
            assert_eq!(has("--sandbox") && has("disabled"), delegated);
            assert_eq!(has("--deny"), !delegated);
            assert_eq!(has("--max-turns"), !delegated);

            let mut cmd = Command::new("opencode");
            opencode(
                &mut cmd,
                "provider/approved",
                delegated,
                "--pure",
                Path::new("/data"),
            )
            .unwrap();
            assert_eq!(cmd.get_args().any(|arg| arg == "--auto"), delegated);
            let raw = cmd
                .get_envs()
                .find(|(k, _)| *k == "OPENCODE_CONFIG_CONTENT")
                .unwrap()
                .1
                .unwrap();
            let config: Value = serde_json::from_str(raw.to_str().unwrap()).unwrap();
            for entry in [&config, &config["agent"]["orbit"]] {
                assert_eq!(
                    entry["permission"]["*"],
                    if delegated { "allow" } else { "deny" }
                );
            }
        }
    }

    #[test]
    fn native_tools_never_supply_the_outgoing_reply() {
        let session = Uuid::new_v4().to_string();
        let init = json!({
            "type":"system","subtype":"init","session_id":session,
            "permissionMode":"bypassPermissions","tools":["bash"],"mcp_servers":[]
        });
        for host in ["grok", "claude"] {
            assert!(Turn::start(host, &init, None, false).is_err());
            let (mut turn, _) = Turn::start(host, &init, Some(&session), true).unwrap();
            let mut text = String::new();
            for (sender, kind) in [("assistant", "tool_use"), ("user", "tool_result")] {
                let event = json!({"session_id":session,"type":sender,"message":{"content":[
                    {"type":kind,"content":r#"{"action":"silent"}"#}
                ]}});
                assert!(
                    turn.finish_frame(&event, &session, &mut text)
                        .unwrap()
                        .is_none()
                );
                assert!(turn.finish_frame(&event, "other", &mut text).is_err());
            }
            let result = json!({"session_id":session,"type":"result","subtype":"success",
                "is_error":false,"result":r#"{"action":"reply","body":"done"}"#});
            assert!(matches!(turn.finish_frame(&result, &session, &mut text),
                Ok(Some(Intent::Reply { body })) if body == "done"));
        }
    }

    #[test]
    fn opencode_accepts_a_new_step_only_after_a_delegated_tool_call() {
        let id = "ses_0123456789abcdefghijklmnop";
        let frame = |kind: &str, part: &str, msg: &str| {
            json!({
                "type":kind,"sessionID":id,"part":{"type":part,"messageID":msg,"sessionID":id}
            })
        };
        let first = frame("step_start", "step-start", "m1");
        let (mut turn, _) = Turn::start("opencode", &first, None, true).unwrap();
        let mut text = "intermediate commentary".to_owned();
        let mut emit = |frame: Value| turn.finish_frame(&frame, id, &mut text);
        let next = frame("step_start", "step-start", "m2");
        assert!(emit(next.clone()).is_err());
        assert!(emit(frame("tool_use", "tool", "m1")).unwrap().is_none());
        let mut boundary = frame("step_finish", "step-finish", "m1");
        boundary["part"]["reason"] = json!("tool-calls");
        assert!(emit(boundary).unwrap().is_none());
        assert!(emit(next).unwrap().is_none());
        let mut answer = frame("text", "text", "m2");
        answer["part"]["text"] = json!(r#"{"action":"silent"}"#);
        assert!(emit(answer).unwrap().is_none());
        let mut done = frame("step_finish", "step-finish", "m2");
        done["part"]["reason"] = json!("stop");
        assert!(matches!(emit(done), Ok(Some(Intent::Silent {}))));
    }

    #[test]
    fn workers_refuse_different_sessions_tools_and_unverified_terminal_results() {
        let session = Uuid::new_v4().to_string();
        let init = json!({
            "type":"system","subtype":"init","session_id":session,
            "permissionMode":"dontAsk","tools":[],"mcp_servers":[]
        });
        let (mut turn, _) = Turn::start("grok", &init, Some(&session), false).unwrap();
        assert!(Turn::start("grok", &init, Some("other"), false).is_err());
        for (key, bad) in [
            ("permissionMode", json!("bypassPermissions")),
            ("tools", json!(["shell"])),
            ("mcp_servers", json!(["foreign"])),
            ("session_id", json!("--continue")),
        ] {
            let mut changed = init.clone();
            changed[key] = bad;
            assert!(Turn::start("claude", &changed, None, false).is_err());
        }
        let mut result = json!({"session_id":session,"type":"result","subtype":"success",
            "is_error":false,"result":r#"{"action":"reply","body":"hello"}"#});
        let mut finish = |event: &Value| turn.finish_frame(event, &session, &mut String::new());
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
        let (mut turn, _) = Turn::start("opencode", &event, None, false).unwrap();
        assert!(Turn::start("opencode", &event, Some("other"), false).is_err());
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
