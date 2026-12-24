use super::{read, service, systemd_unit};
use anyhow::{Context, Result, ensure};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

pub(super) fn mode(text: &str) -> Option<&'static str> {
    ["user", "sudo", "root"]
        .into_iter()
        .find(|mode| text == systemd_unit(mode))
}

fn is_root() -> Result<bool> {
    let status = fs::read_to_string("/proc/self/status")?;
    let uid = status
        .lines()
        .find_map(|s| s.strip_prefix("Uid:"))
        .and_then(|ids| ids.split_whitespace().nth(1))
        .context("cannot determine Linux account")?
        .parse::<u32>()?;
    Ok(uid == 0)
}

pub(super) fn describe(current: &str) -> Result<String> {
    let account = if is_root()? { "root" } else { "regular user" };
    let configured = mode(current).unwrap_or("managed or custom");
    let output = std::process::Command::new("systemctl")
        .args([
            "--user",
            "show",
            super::UNIT,
            "--property=NoNewPrivileges",
            "--value",
        ])
        .output()?;
    let active = match (
        output.status.success(),
        std::str::from_utf8(&output.stdout)?.trim(),
    ) {
        (true, "yes") => "on",
        (true, "no") => "off",
        _ => "unknown",
    };
    Ok(format!(
        "Account: {account}. systemd NoNewPrivileges: {active}. Configured mode: {configured}"
    ))
}

fn protected(path: &Path) -> Result<()> {
    for parent in path.ancestors() {
        let meta = match parent.symlink_metadata() {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        ensure!(
            meta.uid() == 0 && meta.mode() & 0o022 == 0 && !meta.is_symlink(),
            "root setup requires protected root-owned files and directories"
        );
    }
    Ok(())
}

#[test]
fn root_profile_is_distinct_from_both_regular_user_modes() {
    for choice in ["root", "user", "sudo"] {
        let text = systemd_unit(choice);
        assert_eq!(mode(&text), Some(choice));
        assert_eq!(text.contains("NoNewPrivileges=no"), choice == "sudo");
        assert_eq!(text.starts_with("# Orbit root profile"), choice == "root");
    }
}

pub(super) fn check(home: &Path, choice: Option<&str>, helper: Option<&Path>) -> Result<()> {
    if !cfg!(target_os = "linux") {
        ensure!(choice.is_none(), "run-as is available only on Linux");
        return Ok(());
    }
    ensure!(
        matches!(choice, None | Some("user" | "sudo" | "root")),
        "choose user, sudo or root"
    );
    if !is_root()? {
        ensure!(
            choice != Some("root"),
            "install from a root login with its own profile and systemd user manager to run as root"
        );
        return Ok(());
    }
    ensure!(
        home == Path::new("/root"),
        "use a separate root login with HOME=/root"
    );
    let (unit, _) = service(home)?;
    protected(&unit)?;
    protected(&home.join(".local/bin/neutron-orbit"))?;
    let config = home.join(".config/neutron-orbit/machine.json");
    protected(&config)?;
    ensure!(
        choice == Some("root")
            || (choice.is_none() && read(&unit, false)?.as_deref().and_then(mode) == Some("root")),
        "root login requires explicit --run-as root on first setup. Use a regular login for user or sudo"
    );
    if let Some(path) = helper {
        crate::mcp::check_helper(home, path)?;
    }
    if config.exists() {
        let data = crate::mcp::read_private(home, &config, 1 << 20)?;
        let old: serde_json::Value = serde_json::from_slice(&data)?;
        for agent in old["agents"].as_array().context("missing agents")? {
            crate::mcp::check_helper(
                home,
                Path::new(agent["helper"].as_str().context("missing helper")?),
            )?;
        }
    }
    Ok(())
}
