use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::io::{BufRead, BufReader, Read};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, sync_channel};
use std::time::Instant;

pub(super) struct Worker {
    child: Child,
    frames: Receiver<Value>,
    pub live: Option<super::live::Stream>,
    pub follow: Option<(super::live::Follow, bool)>,
    pub usage: super::usage::Counts,
}

impl Worker {
    pub fn take_input(&mut self) -> Result<std::process::ChildStdin> {
        self.child.stdin.take().context("missing worker input")
    }

    pub fn spawn(command: &mut Command) -> Result<Self> {
        Self::launch(command.stderr(Stdio::null()))
    }

    pub fn spawn_with_stderr(command: &mut Command) -> Result<(Self, std::process::ChildStderr)> {
        let mut worker = Self::launch(command.stderr(Stdio::piped()))?;
        let stderr = worker
            .child
            .stderr
            .take()
            .context("missing worker diagnostics")?;
        Ok((worker, stderr))
    }

    fn launch(command: &mut Command) -> Result<Self> {
        let mut child = command
            .stdout(Stdio::piped())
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
        Ok(Self {
            child,
            frames,
            live: None,
            follow: None,
            usage: Default::default(),
        })
    }

    pub fn next(&self, until: Instant) -> Result<Value> {
        self.frames
            .recv_timeout(until.saturating_duration_since(Instant::now()))
            .context("worker timed out or closed")
    }

    pub fn finish(&mut self) -> Result<()> {
        ensure!(self.exit()?.success(), "worker did not exit successfully");
        Ok(())
    }

    pub fn exit(&mut self) -> Result<std::process::ExitStatus> {
        self.child.stdin.take();
        let end = Instant::now() + std::time::Duration::from_secs(2);
        while Instant::now() < end && self.child.try_wait().is_ok_and(|s| s.is_none()) {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        self.child.try_wait()?.context("worker did not exit")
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
