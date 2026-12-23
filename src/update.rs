mod release;

use crate::setup;
use anyhow::{Context, Result, ensure};
use release::{Decision, Offer};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use uuid::Uuid;

static ACTIVE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

pub(crate) fn executable() -> Result<PathBuf> {
    // macOS may keep reporting the former staging filename after an in-place rename.
    if let Some(binary) = ACTIVE.get() {
        return Ok(binary.clone());
    }
    Ok(std::env::current_exe()?)
}

const VERSION: &str = env!("CARGO_PKG_VERSION");

fn now() -> Result<u64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}

fn checksum(path: &Path) -> Result<String> {
    let meta = path.symlink_metadata()?;
    ensure!(
        meta.is_file() && meta.mode() & 0o022 == 0 && meta.len() <= release::MAX_BINARY,
        "unsafe executable"
    );
    let mut digest = Sha256::new();
    let mut file = File::open(path)?.take(release::MAX_BINARY + 1);
    let mut buf = [0; 16384];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        digest.update(&buf[..n]);
    }
    Ok(hex::encode(digest.finalize()))
}

fn same_file(a: &Path, b: &Path) -> Result<bool> {
    let (a, b) = (a.symlink_metadata()?, b.symlink_metadata()?);
    Ok(a.is_file() && b.is_file() && a.dev() == b.dev() && a.ino() == b.ino())
}

pub(super) fn status(state: &Value) -> &str {
    match state["state"].as_str() {
        Some(s @ ("current" | "failed" | "paused" | "waiting" | "updated" | "rollback")) => s,
        _ => "unavailable",
    }
}

pub(super) struct Install {
    binary: PathBuf,
    journal: PathBuf,
    machine: PathBuf,
    id: Uuid,
}

impl Install {
    fn user(home: &Path, path: &Path, id: Uuid) -> Result<Self> {
        let binary = home.join(".local/bin/neutron-orbit");
        let dir = home.join(".config/neutron-orbit");
        let uid = home.metadata()?.uid();
        ensure!(
            path == dir.join("machine.json") && setup::user_service(home)?,
            "external service"
        );
        for (dir, mode) in [(dir.as_path(), 0o077), (binary.parent().unwrap(), 0o022)] {
            let meta = dir.symlink_metadata()?;
            ensure!(
                meta.is_dir() && meta.uid() == uid && meta.mode() & mode == 0,
                "unsafe directory"
            );
        }
        let config = path.symlink_metadata()?;
        ensure!(
            config.is_file() && config.uid() == uid && config.mode() & 0o077 == 0,
            "unsafe machine file"
        );
        let meta = binary.symlink_metadata()?;
        ensure!(
            meta.is_file() && meta.uid() == uid && meta.mode() & 0o022 == 0,
            "unsafe binary"
        );
        Ok(Self {
            binary,
            journal: dir.join("update.json"),
            machine: path.to_owned(),
            id,
        })
    }

    fn state(&self) -> Result<Value> {
        let Some(text) = setup::read(&self.journal, true)? else {
            return Ok(Value::Null);
        };
        Ok(serde_json::from_str(&text)?)
    }

    pub fn summary(&self) -> String {
        match self.state() {
            Ok(Value::Null) => "waiting".into(),
            Ok(data) if status(&data) != "unavailable" => status(&data).into(),
            _ => "failed".into(),
        }
    }

    fn record(&self, mut value: Value) -> Result<()> {
        let old = setup::read(&self.journal, true)?;
        if value.get("retained").is_none()
            && let Some(data) = &old
        {
            let state: Value = serde_json::from_str(data)?;
            if let Some(digest) = state.get("retained") {
                value["retained"] = digest.clone();
            }
        }
        let new = value.to_string();
        if old.as_deref() != Some(&new) {
            setup::save(&self.journal, &new, old.as_deref())?;
        }
        Ok(())
    }

    fn staged(&self) -> PathBuf {
        self.binary.with_file_name(".neutron-orbit.next")
    }

    fn recover(&self) -> Result<()> {
        let state = self.state()?;
        if state["pending"].is_object() {
            let staged = self.staged();
            if state["pending"]["digest"] == checksum(&self.binary)? {
                self.record(json!({"state":"updated","retained":state["pending"]["prior"]}))?;
            } else {
                if staged.try_exists()? && state["pending"]["digest"] == checksum(&staged)? {
                    fs::remove_file(staged)?;
                }
                self.record(json!({"state":"rollback"}))?;
            }
        }
        Ok(())
    }

    // Only the staged process calls this, after acquiring the machine lock
    // and parsing all bindings. Until rename succeeds, the supervisor always
    // restarts the previous executable, even after a crash or a loader error.
    fn activate(&self, running: &Path) -> Result<()> {
        let record = self.state()?;
        let pending = &record["pending"];
        let staged = self.staged();
        ensure!(
            pending["version"] == VERSION
                && pending["machine"] == self.id.to_string()
                && pending["expires_at"].as_u64().unwrap_or_default() > now()?
                && same_file(running, &staged)?
                && pending["digest"] == checksum(&staged)?
                && pending["prior"] == checksum(&self.binary)?,
            "invalid update handoff"
        );
        let backup = self.binary.with_file_name(".neutron-orbit.previous");
        if backup.try_exists()? {
            let existing = checksum(&backup)?;
            ensure!(
                record["retained"] == existing || pending["prior"] == existing,
                "unknown previous binary"
            );
        }
        let temp = self
            .binary
            .with_file_name(format!(".orbit-{}", Uuid::new_v4()));
        fs::hard_link(&self.binary, &temp)?;
        if let Err(e) = fs::rename(&temp, &backup) {
            let _ = fs::remove_file(&temp);
            return Err(e.into());
        }
        let _ = fs::remove_file(temp);
        fs::rename(staged, &self.binary)?;
        let _ = self.record(json!({"state":"updated","retained":pending["prior"]}));
        Ok(())
    }

    fn stage(&self, offer: &Offer) -> Result<()> {
        let bytes = offer.download()?;
        self.prepare(&offer.version, offer.expires_at, &bytes)
    }

    fn prepare(&self, version: &str, expires_at: u64, bytes: &[u8]) -> Result<()> {
        let path = self.staged();
        let tmp = self
            .binary
            .with_file_name(format!(".orbit-{}", Uuid::new_v4()));
        let mut file = File::options()
            .write(true)
            .create_new(true)
            .mode(0o700)
            .open(&tmp)?;
        let result = (|| {
            file.write_all(bytes)?;
            file.sync_all()?;
            drop(file);
            let digest = checksum(&tmp)?;
            ensure!(
                digest == hex::encode(Sha256::digest(bytes)),
                "staged file changed"
            );
            self.record(json!({"state":"waiting","pending":{"version":version,
               "machine":self.id.to_string(),"digest":digest,"prior":checksum(&self.binary)?,
               "expires_at":expires_at}}))?;
            fs::hard_link(&tmp, &path)?;
            Ok(())
        })();
        let _ = fs::remove_file(tmp);
        result
    }

    pub fn wait(&self) {
        let mut delay = if self.state().is_ok_and(|s| status(&s) == "rollback") {
            6 * 3600
        } else {
            60
        };
        loop {
            let jitter = Uuid::new_v4().as_u64_pair().0 % 300;
            std::thread::sleep(Duration::from_secs(delay + jitter));
            delay = 6 * 3600;
            match now().and_then(|time| release::check(self.id, time)) {
                Ok(Decision::Idle(state)) => {
                    let _ = self.record(json!({"state":state}));
                }
                Ok(Decision::Install(offer)) if self.stage(&offer).is_ok() => return,
                _ => {
                    let _ = self.record(json!({"state":"failed"}));
                    eprintln!("Orbit update unavailable. Retrying later.");
                }
            }
        }
    }

    pub fn handoff(&self) {
        if self.switch().is_err() {
            eprintln!("Orbit could not start the candidate and retained the previous release.");
            let _ = self.recover();
        }
    }

    fn eligible(&self, decision: Decision) -> Result<bool> {
        let state = self.state()?;
        let pending = &state["pending"];
        let idle = match decision {
            Decision::Idle(status) => status,
            Decision::Install(offer)
                if pending["version"] == offer.version
                    && pending["digest"] == hex::encode(offer.digest)
                    && pending["expires_at"] == offer.expires_at =>
            {
                return Ok(true);
            }
            Decision::Install(_) => "waiting",
        };
        let staged = self.staged();
        ensure!(pending["digest"] == checksum(&staged)?, "candidate changed");
        fs::remove_file(staged)?;
        self.record(json!({"state":idle}))?;
        Ok(false)
    }

    fn switch(&self) -> Result<()> {
        // The rollout may have been paused or replaced while workers finished.
        if !self.eligible(release::check(self.id, now()?)?)? {
            return Ok(());
        }
        let dir = File::open(self.machine.parent().unwrap())?;
        dir.try_lock().context("setup in progress")?;
        let home = std::env::var("HOME")?;
        let state = self.state()?;
        let pending = &state["pending"];
        let staged = self.staged();
        ensure!(
            setup::user_service(Path::new(&home))?
                && pending["expires_at"].as_u64().unwrap_or_default() > now()?
                && pending["digest"] == checksum(&staged)?
                && pending["prior"] == checksum(&self.binary)?,
            "update no longer applicable"
        );
        Err(Command::new(staged)
            .arg("--trial-serve")
            .arg(&self.machine)
            .exec()
            .into())
    }
}

pub(super) fn start(path: &Path, id: Uuid, trial: bool) -> Result<Option<Install>> {
    let setup = std::env::var("HOME")
        .map_err(anyhow::Error::from)
        .and_then(|home| Install::user(Path::new(&home), path, id));
    if trial {
        let install = setup?;
        install.activate(&std::env::current_exe()?)?;
        let _ = ACTIVE.set(install.binary.clone());
        return Ok(Some(install));
    }
    let Ok(install) = setup else { return Ok(None) };
    if !std::env::current_exe().is_ok_and(|path| same_file(&path, &install.binary).unwrap_or(false))
    {
        return Ok(None);
    }
    if install.recover().is_err() {
        eprintln!("Orbit update recovery unavailable. Check your private update record.");
        return Ok(None);
    }
    Ok(Some(install))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::DirBuilderExt;

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("orbit-release-{}", Uuid::new_v4()));
            fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
            Self(path)
        }

        fn installation(&self) -> Install {
            let binary = self.0.join("neutron-orbit");
            let machine = self.0.join("machine.json");
            for (p, bytes) in [(&binary, "current"), (&machine, "keep")] {
                let mut file = File::options()
                    .create_new(true)
                    .mode(0o600)
                    .write(true)
                    .open(p)
                    .unwrap();
                file.write_all(bytes.as_bytes()).unwrap();
            }
            Install {
                binary,
                machine,
                journal: self.0.join("update.json"),
                id: Uuid::new_v4(),
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn only_a_started_and_verified_candidate_can_replace_the_current_binary() -> Result<()> {
        let f = Fixture::new();
        let install = f.installation();
        install.prepare(VERSION, now()? + 60, b"next")?;
        assert!(install.activate(&install.binary).is_err());
        assert_eq!(fs::read(&install.binary)?, b"current");
        install.activate(&install.staged())?;
        assert_eq!(fs::read(&install.binary)?, b"next");
        assert_eq!(fs::read(f.0.join(".neutron-orbit.previous"))?, b"current");
        assert_eq!(status(&install.state()?), "updated");
        assert_eq!(fs::read(&install.machine)?, b"keep");
        Ok(())
    }

    #[test]
    fn crash_or_invalid_startup_preserves_previous_binary() -> Result<()> {
        let f = Fixture::new();
        let install = f.installation();
        install.prepare("999.0.0", now()? + 60, b"bad")?;
        assert!(install.activate(&install.staged()).is_err());
        install.recover()?;
        assert_eq!(status(&install.state()?), "rollback");
        assert!(!install.staged().exists());
        assert_eq!(fs::read(&install.binary)?, b"current");
        assert_eq!(fs::read(&install.machine)?, b"keep");
        Ok(())
    }

    #[test]
    fn paused_and_replaced_offers_are_discarded_after_workers_drain() -> Result<()> {
        let f = Fixture::new();
        let install = f.installation();
        let expires_at = now()? + 60;
        install.prepare("999.0.0", expires_at, b"next")?;
        assert!(!install.eligible(Decision::Idle("paused"))?);
        assert_eq!(status(&install.state()?), "paused");
        install.prepare("999.0.0", expires_at, b"next")?;
        let offer = Offer {
            version: "999.0.0".into(),
            platform: "test",
            digest: [0; 32],
            expires_at,
        };
        assert!(!install.eligible(Decision::Install(offer))?);
        assert!(!install.staged().exists());
        assert_eq!(fs::read(&install.binary)?, b"current");
        Ok(())
    }

    #[test]
    fn never_install_tampered_or_expired_candidate() -> Result<()> {
        let f = Fixture::new();
        let install = f.installation();
        install.prepare(VERSION, now()?, b"expired")?;
        assert!(install.activate(&install.staged()).is_err());
        install.recover()?;
        install.prepare(VERSION, now()? + 60, b"new")?;
        fs::write(install.staged(), b"changed")?;
        assert!(install.activate(&install.staged()).is_err());
        assert_eq!(fs::read(&install.binary)?, b"current");
        Ok(())
    }
}
