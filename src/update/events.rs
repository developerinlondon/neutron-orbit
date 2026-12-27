use anyhow::{Result, ensure};
use std::io::{BufRead, BufReader, Read};
use std::process::{Command, Stdio};

// Only the fixed, complete Core event is a hint. Release data and download
// locations always come from the separate signed release check.
fn listen(input: impl Read, mut check: impl FnMut() -> Result<bool>) -> Result<()> {
    let mut reader = BufReader::new(input);
    let mut line = Vec::new();
    let mut signal = false;
    loop {
        line.clear();
        reader.by_ref().take(128).read_until(b'\n', &mut line)?;
        ensure!(line.pop() == Some(b'\n'), "release stream interrupted");
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        match line.as_slice() {
            b"data: release" if !signal => signal = true,
            b"" => {
                if signal && check()? {
                    return Ok(());
                }
                signal = false;
            }
            [b':', ..] => {}
            _ => anyhow::bail!("unexpected release event"),
        }
    }
}

pub(super) fn subscribe(check: impl FnMut() -> Result<bool>) -> Result<()> {
    let mut child = Command::new("/usr/bin/curl")
        .env_clear()
        .args([
            "-q",
            "--fail",
            "--silent",
            "--no-buffer",
            "--proto",
            "=https",
            "--connect-timeout",
            "8",
            "--speed-limit",
            "1",
            "--speed-time",
            "60",
            "--header",
            "Accept: text/event-stream",
            "https://id.neutroncore.ai/api/v1/product/orbit/release/events",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let result = listen(child.stdout.take().expect("piped stream"), check);
    let _ = child.kill();
    let _ = child.wait();
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_single_stream_checks_on_connect_and_change_but_never_on_keepalive() {
        let input =
            b"data: release\n\n: orbit-update-stream\n\n: ping\r\n\r\ndata: release\r\n\r\n";
        let mut checks = 0;
        listen(input.as_slice(), || {
            checks += 1;
            Ok(checks == 2)
        })
        .unwrap();
        assert_eq!(checks, 2);
    }

    #[test]
    fn disconnects_and_invalid_events_reconnect_without_installing() {
        for input in [
            "",
            "data: release\n",
            "data: https://example.org\n\n",
            "data: release\ndata: release\n\n",
            &"x".repeat(256),
        ] {
            assert!(listen(input.as_bytes(), || panic!("invalid hint")).is_err());
        }
        assert!(listen(&b"data: release\n\n"[..], || anyhow::bail!("check failed")).is_err());
    }
}
