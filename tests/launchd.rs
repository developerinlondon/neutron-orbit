#![cfg(target_os = "macos")]

use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};
use uuid::Uuid;

struct Agent {
    home: PathBuf,
    target: String,
}

impl Agent {
    fn report(&self) -> Option<String> {
        let out = Command::new("/bin/launchctl")
            .args(["print", &self.target])
            .output()
            .unwrap();
        out.status
            .success()
            .then(|| String::from_utf8(out.stdout).unwrap())
    }

    fn owns(&self, report: &str) -> bool {
        report.contains(self.home.to_str().unwrap())
    }

    fn running(&self, previous: Option<u32>) -> u32 {
        let deadline = Instant::now() + Duration::from_secs(40);
        loop {
            let report = self.report().unwrap_or_default();
            if self.owns(&report)
                && let Some(pid) = report
                    .lines()
                    .find_map(|line| line.trim().strip_prefix("pid = ")?.parse::<u32>().ok())
                && Some(pid) != previous
                && fs::read_to_string(self.home.join("helper.ready"))
                    .is_ok_and(|s| s.trim() == pid.to_string())
            {
                let output = Command::new(self.home.join(".local/bin/neutron-orbit"))
                    .env("HOME", &self.home)
                    .args(["status", "--json"])
                    .output()
                    .unwrap();
                let status: Value = serde_json::from_slice(&output.stdout).unwrap();
                assert_eq!(status["state"], "running");
                assert_eq!(status["agents"][0]["listener_lock"], "held");
                println!("Orbit pid {pid} holds both locks and reached the inbox");
                return pid;
            }
            assert!(
                Instant::now() < deadline,
                "Orbit did not become ready: {report}"
            );
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    fn unload(&self) {
        if self.report().is_some_and(|report| self.owns(&report)) {
            let _ = Command::new("/bin/launchctl")
                .args(["bootout", &self.target])
                .status();
        }
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        self.unload();
        let _ = fs::remove_dir_all(&self.home);
    }
}

#[test]
#[ignore = "installs a temporary login agent only on a disposable GitHub-hosted Mac"]
fn login_agent_starts_and_recovers() {
    assert_eq!(
        std::env::var("ORBIT_LAUNCHD_TEST").as_deref(),
        Ok("github-hosted")
    );
    assert_eq!(std::env::var("GITHUB_ACTIONS").as_deref(), Ok("true"));
    let uid = Command::new("/usr/bin/id").arg("-u").output().unwrap();
    let uid: u32 = std::str::from_utf8(&uid.stdout)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let agent = Agent {
        home: std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("Orbit & {}", Uuid::new_v4())),
        target: format!("gui/{uid}/ai.neutroncore.orbit"),
    };
    assert!(agent.report().is_none(), "existing Orbit service");
    let bin = agent.home.join(".local/bin/neutron-orbit");
    fs::create_dir_all(bin.parent().unwrap()).unwrap();
    fs::copy(env!("CARGO_BIN_EXE_neutron-orbit"), &bin).unwrap();
    let helper = agent.home.join("helper");
    fs::write(&helper, r#"#!/bin/sh
case "$2" in
  whoami) echo '{"did":"did:key:zLaunchTest"}' ;;
  wait_for_message) echo "$PPID" > "$0.ready"; sleep 1; echo '{"recipient":"did:key:zLaunchTest","messageId":null}' ;;
  *) exit 1 ;;
esac
"#).unwrap();
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(
        Command::new(bin)
            .env("HOME", &agent.home)
            .env("PATH", "/usr/bin:/bin")
            .args(["setup", "desktop", "-"])
            .arg(&helper)
            .status()
            .unwrap()
            .success()
    );
    let first = agent.running(None);
    assert!(
        Command::new("/bin/launchctl")
            .args(["kill", "SIGTERM", &agent.target])
            .status()
            .unwrap()
            .success()
    );
    agent.running(Some(first));
    agent.unload();
    assert!(
        agent.report().is_none(),
        "temporary LaunchAgent still loaded"
    );
}
