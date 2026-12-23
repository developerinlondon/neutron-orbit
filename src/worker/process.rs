use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, sync_channel};
use std::time::Instant;

pub(super) struct Worker {
    child: Child,
    frames: Receiver<Value>,
}

impl Worker {
    pub fn spawn(command: &mut Command) -> Result<Self> {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("local worker unavailable")?;
        let mut output = BufReader::new(child.stdout.take().context("worker output missing")?);
        let (sender, frames) = sync_channel(4);
        std::thread::spawn(move || {
            loop {
                let mut line = Vec::new();
                if Read::by_ref(&mut output)
                    .take(1024 * 1024)
                    .read_until(b'\n', &mut line)
                    .is_err()
                    || !line.ends_with(b"\n")
                {
                    break;
                }
                let Ok(frame) = serde_json::from_slice(&line) else {
                    break;
                };
                if sender.send(frame).is_err() {
                    break;
                }
            }
        });
        Ok(Self { child, frames })
    }

    pub fn next(&self, until: Instant) -> Result<Value> {
        self.frames
            .recv_timeout(until.saturating_duration_since(Instant::now()))
            .context("worker timed out or closed")
    }

    pub fn prompt(&mut self, text: &str) -> Result<()> {
        self.child
            .stdin
            .take()
            .context("no worker input")?
            .write_all(text.as_bytes())?;
        Ok(())
    }

    pub fn write(&mut self, value: &Value) -> Result<()> {
        let input = self.child.stdin.as_mut().context("no session host input")?;
        writeln!(input, "{value}")?;
        input.flush()?;
        Ok(())
    }

    pub fn result(&self, id: u64, until: Instant) -> Result<Value> {
        loop {
            let frame = self.next(until)?;
            if frame.get("id").is_none() {
                continue;
            }
            ensure!(
                frame.get("method").is_none() && frame["id"] == id && frame["result"].is_object(),
                "unexpected session host response"
            );
            return Ok(frame["result"].clone());
        }
    }

    pub fn finish(&mut self) {
        self.child.stdin.take();
        let end = Instant::now() + std::time::Duration::from_secs(2);
        while Instant::now() < end && self.child.try_wait().is_ok_and(|s| s.is_none()) {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.child.stdin.take();
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
    }
}
