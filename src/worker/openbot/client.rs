use super::super::Process;
use super::grant;
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::time::Instant;

pub(super) const SCRIPT: &str = if cfg!(target_os = "macos") {
    "/Applications/OpenBot.app/Contents/Resources/cli/openbot-mcp.mjs"
} else {
    "/opt/OpenBot/app/resources/cli/openbot-mcp.mjs"
};

const TOOLS: [&str; 7] = [
    "list_agents",
    "start_task",
    "send_task_message",
    "list_tasks",
    "get_usage",
    "get_task_result",
    "wait_for_task",
];

pub(super) struct Client {
    frames: SyncSender<Value>,
    id: u64,
    approval: super::Approval,
}

impl Client {
    pub(super) fn connect(
        home: &Path,
        agent: &str,
        name: &str,
        until: Instant,
    ) -> Result<(Self, Process)> {
        let approval = super::Approval::open(home, agent.into(), name.into())?;
        let mut command = Command::new("node");
        command
            .env_clear()
            .env("HOME", home)
            .env("OPENBOT_MCP_DIR", grant::root(home))
            .env("PATH", std::env::var_os("PATH").context("missing PATH")?)
            .current_dir(home)
            .args([SCRIPT, "serve", name])
            .stdin(Stdio::piped());
        let mut process = Process::spawn(&mut command)?;
        let mut input = process.take_input()?;
        let (frames, reader) = sync_channel::<Value>(2);
        // Keep the worker deadline effective when the native host stops draining stdin.
        std::thread::spawn(move || {
            for frame in reader {
                if serde_json::to_writer(&mut input, &frame).is_err()
                    || input.write_all(b"\n").is_err()
                {
                    break;
                }
            }
        });
        let mut client = Self {
            frames,
            id: 0,
            approval,
        };
        let hello = client.request(
            &process,
            until,
            "initialize",
            json!({
                "protocolVersion":"2025-11-25","capabilities":{},
                "clientInfo":{"name":"orbit","version":env!("CARGO_PKG_VERSION")}
            }),
        )?;
        ensure!(
            hello["serverInfo"]["name"] == "openbot" && hello["capabilities"]["tools"].is_object(),
            "unexpected OpenBot endpoint"
        );
        client.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}))?;
        let tools = client.request(&process, until, "tools/list", json!({}))?;
        let list = tools["tools"].as_array().context("missing tools")?;
        ensure!(
            tools.get("nextCursor").is_none()
                && list.len() == TOOLS.len()
                && TOOLS
                    .iter()
                    .all(|&name| list.iter().any(|entry| entry["name"] == name)),
            "expected Tasks-only permissions"
        );
        let roster = client.call(&process, until, "list_agents", json!({}))?;
        ensure!(
            roster["agents"]
                .as_array()
                .is_some_and(|agents| agents.len() == 1 && agents[0]["id"] == agent),
            "expected only the selected OpenBot agent"
        );
        client.approval.unchanged(home)?;
        Ok((client, process))
    }

    fn send(&self, frame: Value) -> Result<()> {
        self.frames
            .try_send(frame)
            .map_err(|_| anyhow::anyhow!("OpenBot input unavailable"))
    }

    fn request(
        &mut self,
        process: &Process,
        until: Instant,
        method: &str,
        params: Value,
    ) -> Result<Value> {
        ensure!(Instant::now() < until, "OpenBot timeout");
        self.id += 1;
        self.send(json!({"jsonrpc":"2.0","id":self.id,"method":method,"params":params}))?;
        let mut answer = process.next(until)?;
        ensure!(
            answer["jsonrpc"] == "2.0"
                && answer["id"] == self.id
                && answer.get("error").is_none()
                && answer["result"].is_object(),
            "unexpected OpenBot response"
        );
        Ok(answer["result"].take())
    }

    pub(super) fn call(
        &mut self,
        process: &Process,
        until: Instant,
        name: &str,
        args: Value,
    ) -> Result<Value> {
        let mut response = self.request(
            process,
            until,
            "tools/call",
            json!({"name":name,"arguments":args}),
        )?;
        ensure!(
            response.get("isError").is_none_or(|v| v == false)
                && response["structuredContent"].is_object(),
            "OpenBot task unavailable"
        );
        Ok(response["structuredContent"].take())
    }
}
