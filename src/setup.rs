use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::fs::{self, DirBuilder, File};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::process::{Command, Stdio};
use uuid::Uuid;
mod access;

const UNIT: &str = "neutron-orbit.service";
const LABEL: &str = "ai.neutroncore.orbit";
const EXEC: &str =
    "ExecStart=%h/.local/bin/neutron-orbit serve %h/.config/neutron-orbit/machine.json";

pub(crate) fn read(path: &Path, private: bool) -> Result<Option<String>> {
    let meta = match path.symlink_metadata() {
        Ok(meta) => meta,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    ensure!(
        meta.is_file(),
        "expected a regular file at {}",
        path.display()
    );
    if private {
        ensure!(
            meta.permissions().mode() & 0o077 == 0,
            "machine.json must be private (0600)"
        );
    } else {
        ensure!(
            meta.permissions().mode() & 0o022 == 0,
            "unsafe service file permissions"
        );
    }
    Ok(Some(fs::read_to_string(path)?))
}

pub(crate) fn save(path: &Path, contents: &str, previous: Option<&str>) -> Result<()> {
    let tmp = path.with_extension(format!("{}.tmp", Uuid::new_v4()));
    let mut file = File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    let result = (|| -> Result<()> {
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
        if let Some(old) = previous {
            ensure!(
                read(path, true)?.as_deref() == Some(old),
                "machine configuration changed during setup"
            );
            fs::rename(&tmp, path)?;
        } else {
            // Do not replace a unit or configuration created by another installer.
            fs::hard_link(&tmp, path)?;
        }
        Ok(())
    })();
    if result.is_err() || previous.is_none() {
        let _ = fs::remove_file(tmp);
    }
    result
}

fn helper_dir(item: &Value) -> Result<&Path> {
    item["helper"]
        .as_str()
        .and_then(|s| Path::new(s).parent())
        .context("invalid helper path")
}

fn machine(previous: Option<&str>, binding: Value) -> Result<Option<String>> {
    let mut config: Value = match previous {
        Some(text) => serde_json::from_str(text).context("invalid machine.json")?,
        None => {
            let id = Uuid::new_v4().to_string();
            let platform = if cfg!(target_os = "macos") {
                "Mac"
            } else {
                "Linux"
            };
            json!({"id":id, "name":format!("{platform} {}", &id[..8]), "agents":[]})
        }
    };
    let agents = config
        .get_mut("agents")
        .and_then(Value::as_array_mut)
        .context("missing agents")?;
    let mut known = false;
    let mut changed = false;
    for row in agents.iter_mut() {
        if row["did"] == binding["did"] {
            ensure!(
                [
                    "host",
                    "target",
                    "helper",
                    "openbot_grant",
                    "accept_native_tools"
                ]
                .iter()
                .all(|key| row[*key] == binding[*key]),
                "this agent already has a different listener; review machine.json"
            );
            known = true;
            if let Some(model) = binding.get("model") {
                ensure!(
                    row.get("model") == Some(model),
                    "this agent uses another model; review machine.json"
                );
            }
            if let Some(mode) = binding.get("execution") {
                if row["auto_sessions"] == true {
                    ensure!(
                        row.get("execution").map_or(mode == "reply", |v| v == mode),
                        "execution mode differs; use orbit policy to change it"
                    );
                } else {
                    row["execution"] = mode.clone();
                }
            }
            if binding["auto_sessions"] == true && row["auto_sessions"] != true {
                ensure!(
                    row.get("auto_sessions").is_none(),
                    "automatic sessions are disabled for this agent"
                );
                row["auto_sessions"] = json!(true);
                changed = true;
            }
        } else {
            ensure!(
                helper_dir(row)? != helper_dir(&binding)?,
                "this helper directory belongs to another agent"
            );
        }
    }
    if !known {
        agents.push(binding);
    }
    crate::machine::validate_config(&config)?;
    if known && !changed {
        return Ok(None);
    }
    Ok(Some(format!(
        "{}\n",
        serde_json::to_string_pretty(&config)?
    )))
}

fn systemd_unit(mode: &str) -> String {
    let nnp = if mode == "sudo" { "no" } else { "yes" };
    let marker = if mode == "root" {
        "# Orbit root profile\n"
    } else {
        ""
    };
    format!(
        "{marker}[Unit]
Description=Neutron Orbit inbox listener
ConditionPathExists=%h/.config/neutron-orbit/machine.json

[Service]
Type=exec
Environment=PATH=%h/.local/share/mise/shims:%h/.local/bin:/usr/local/bin:/usr/bin:/bin
{EXEC}
Restart=on-failure
RestartSec=30
NoNewPrivileges={nnp}
UMask=0077

[Install]
WantedBy=default.target
"
    )
}

fn launch_agent(home: &str) -> String {
    let home = home
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>Label</key><string>{LABEL}</string>
<key>ProgramArguments</key><array>
<string>{home}/.local/bin/neutron-orbit</string>
<string>serve</string>
<string>{home}/.config/neutron-orbit/machine.json</string>
</array>
<key>EnvironmentVariables</key><dict>
<key>PATH</key><string>{home}/.local/share/mise/shims:{home}/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin</string>
</dict>
<key>RunAtLoad</key><true/>
<key>KeepAlive</key><true/>
</dict></plist>
"#
    )
}

fn service(home: &Path) -> Result<(std::path::PathBuf, String)> {
    Ok(if cfg!(target_os = "macos") {
        (
            home.join(format!("Library/LaunchAgents/{LABEL}.plist")),
            launch_agent(home.to_str().context("invalid home")?),
        )
    } else {
        (
            home.join(".config/systemd/user").join(UNIT),
            systemd_unit("user"),
        )
    })
}

pub(crate) fn user_service(home: &Path) -> Result<bool> {
    let (path, contents) = service(home)?;
    let Some(current) = read(&path, false)? else {
        return Ok(false);
    };
    if current == contents || (cfg!(target_os = "linux") && access::mode(&current).is_some()) {
        return Ok(true);
    }
    // Managing the unit and opting into signed binary updates are independent.
    Ok(cfg!(target_os = "linux")
        && current.starts_with("# X-Orbit-Managed\n# X-Orbit-Updates=core\n")
        && compatible(&current, &contents, false))
}

fn command(program: &str, args: &[&str], probe: bool) -> Result<bool> {
    let mut cmd = Command::new(program);
    cmd.args(args).stdin(Stdio::null());
    if probe {
        cmd.stdout(Stdio::null()).stderr(Stdio::null());
    }
    let status = cmd
        .status()
        .with_context(|| format!("could not run {program}"))?;
    ensure!(
        probe || status.success(),
        "{program} {} failed",
        args.join(" ")
    );
    Ok(status.success())
}

fn systemd(new_unit: bool, changed: bool) -> Result<()> {
    if new_unit {
        command("systemctl", &["--user", "daemon-reload"], false)?;
    }
    if !command(
        "systemctl",
        &["--user", "is-enabled", "--quiet", UNIT],
        true,
    )? {
        command("systemctl", &["--user", "enable", UNIT], false)?;
    }
    if changed {
        command("systemctl", &["--user", "restart", UNIT], false)?;
    } else if !command("systemctl", &["--user", "is-active", "--quiet", UNIT], true)? {
        command("systemctl", &["--user", "start", UNIT], false)?;
    }
    Ok(())
}

fn launchd(path: &Path, changed: bool) -> Result<()> {
    let output = Command::new("id").arg("-u").output()?;
    ensure!(output.status.success(), "could not read local user ID");
    let uid: u32 = std::str::from_utf8(&output.stdout)?.trim().parse()?;
    let domain = format!("gui/{uid}");
    let target = format!("{domain}/{LABEL}");
    if !command("launchctl", &["print", &target], true)? {
        let plist = path.to_str().context("invalid LaunchAgent path")?;
        command("launchctl", &["bootstrap", &domain, plist], false)?;
    } else if changed {
        command("launchctl", &["kickstart", "-k", &target], false)?;
    }
    Ok(())
}

fn compatible(existing: &str, expected: &str, mac: bool) -> bool {
    if mac {
        return existing == expected;
    }
    existing
        .lines()
        .map(str::trim)
        .filter(|line| {
            line.split_once('=')
                .is_some_and(|(key, _)| key.trim() == "ExecStart")
        })
        .eq([EXEC])
}

fn short_name(binary: &Path) {
    let alias = binary.with_file_name("orbit");
    let target = Path::new("neutron-orbit");
    if fs::read_link(&alias).is_ok_and(|path| path == target || path == binary) {
        return;
    }
    let conflict = std::env::var_os("PATH").is_some_and(|paths| {
        std::env::split_paths(&paths).any(|dir| {
            dir.join("orbit")
                .metadata()
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
    });
    if conflict || std::os::unix::fs::symlink(target, alias).is_err() {
        eprintln!("Short name unavailable. Use neutron-orbit instead.");
    }
}

pub fn policy(host: &str, target: Option<&str>, execution: &str) -> Result<()> {
    ensure!(
        target.is_some() == (host == "openbot"),
        "OpenBot requires an exact local agent ID"
    );
    let home = std::env::var("HOME")?;
    let base = Path::new(&home);
    ensure!(base.is_absolute(), "invalid home");
    let path = base.join(".config/neutron-orbit/machine.json");
    let parent = path.parent().context("missing configuration directory")?;
    let dir = parent.symlink_metadata()?;
    ensure!(
        dir.is_dir() && dir.permissions().mode() & 0o077 == 0,
        "expected private Orbit directory"
    );
    let guard = File::open(parent)?;
    guard.try_lock().context("another Orbit setup is running")?;
    let old = read(&path, true)?.context("run orbit setup first")?;
    let mut config: Value = serde_json::from_str(&old)?;
    crate::machine::validate_config(&config)?;
    let row = config["agents"]
        .as_array_mut()
        .context("missing agents")?
        .iter_mut()
        .find(|a| {
            a["host"] == host
                && a["auto_sessions"] == true
                && target.is_none_or(|t| a["target"] == t)
        })
        .context("use setup --auto-sessions to approve this harness first")?;
    if row["execution"] != execution {
        row["execution"] = json!(execution);
        crate::machine::validate_config(&config)?;
        let text = format!("{}\n", serde_json::to_string_pretty(&config)?);
        apply(base, &path, Some(&old), Some(&text), None)?;
    }
    println!("Orbit execution for {host} is {execution}.");
    Ok(())
}

pub struct Options<'a> {
    pub auto: bool,
    pub model: Option<&'a str>,
    pub execution: Option<&'a str>,
    pub grant: Option<&'a str>,
    pub run_as: Option<&'a str>,
}

pub fn run(host: &str, target: &str, helper: &Path, options: Options<'_>) -> Result<()> {
    let Options {
        auto,
        model,
        execution,
        grant,
        run_as,
    } = options;
    ensure!(
        !auto || crate::machine::cli(host) || host == "openbot",
        "unsupported automatic listener"
    );
    crate::machine::target(host, target, auto)?;
    ensure!(
        model.is_none_or(crate::machine::valid_model),
        "OpenCode requires --model provider/model"
    );
    ensure!(
        helper.is_absolute() && helper.is_file(),
        "use an absolute helper path"
    );
    let mac = cfg!(target_os = "macos");
    ensure!(
        mac || cfg!(target_os = "linux"),
        "unsupported service manager"
    );
    let home = std::env::var("HOME")?;
    let base = Path::new(&home);
    ensure!(
        base.is_absolute() && !home.contains(char::is_control) && !home.contains(':'),
        "invalid HOME directory"
    );
    let binary = base.join(".local/bin/neutron-orbit");
    ensure!(
        binary.is_file() && binary.metadata()?.permissions().mode() & 0o111 != 0,
        "install neutron-orbit at ~/.local/bin/neutron-orbit first"
    );
    access::check(base, run_as, Some(helper))?;
    if host == "openbot" {
        crate::mcp::check_helper(base, helper)
            .context("use a private executable helper under HOME")?;
    }
    let me = crate::watch::call(helper, "whoami", json!({}))?;
    let did = me["did"].as_str().context("missing agent DID")?;
    ensure!(
        did.starts_with("did:") && did.len() > 4 && !did.contains(char::is_whitespace),
        "invalid agent DID"
    );
    let helper = helper.to_str().context("expected a UTF-8 helper path")?;
    let mut binding = json!({"did":did, "host":host, "target":target, "helper":helper});
    if auto {
        binding["auto_sessions"] = json!(true);
    }
    if let Some(model) = model {
        binding["model"] = json!(model);
    }
    if let Some(mode) = execution {
        binding["execution"] = json!(mode);
        crate::routes::Routes::parse(host, &binding)?;
    }
    if let Some(grant) = grant {
        eprintln!(
            "OpenBot tasks retain this agent's native permissions, including possible file, command and network access."
        );
        crate::worker::openbot::verify(target, grant)?;
        binding["openbot_grant"] = json!(grant);
        binding["accept_native_tools"] = json!(true);
    }
    let dir = base.join(".config/neutron-orbit");
    DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
    let meta = dir.symlink_metadata()?;
    ensure!(
        meta.is_dir() && meta.permissions().mode() & 0o077 == 0,
        "use a private directory for Orbit (0700)"
    );
    let guard = File::open(&dir)?;
    guard.try_lock().context("another Orbit setup is running")?;
    let path = dir.join("machine.json");
    let old = read(&path, true)?;
    let update = machine(old.as_deref(), binding)?;
    apply(base, &path, old.as_deref(), update.as_deref(), run_as)?;
    short_name(&binary);
    println!("Orbit configured for {did} on {host}.");
    Ok(())
}

pub fn run_as(choice: Option<&str>) -> Result<()> {
    ensure!(
        cfg!(target_os = "linux"),
        "run-as is available only on Linux"
    );
    let home = std::env::var("HOME")?;
    let base = Path::new(&home);
    ensure!(base.is_absolute(), "invalid home");
    let dir = base.join(".config/neutron-orbit");
    let guard = File::open(&dir).context("run orbit setup first")?;
    guard.try_lock().context("another Orbit setup is running")?;
    let path = dir.join("machine.json");
    let old = read(&path, true)?.context("run orbit setup first")?;
    let (unit, _) = service(base)?;
    let current = read(&unit, false)?.context("run orbit setup first")?;
    if choice.is_some() {
        access::check(base, choice, None)?;
        crate::machine::validate_config(&serde_json::from_str(&old)?)?;
        apply(base, &path, Some(&old), None, choice)?;
    }
    let installed = if choice.is_some() {
        read(&unit, false)?.context("missing listener unit")?
    } else {
        current
    };
    println!("{}", access::describe(&installed)?);
    Ok(())
}

fn apply(
    base: &Path,
    path: &Path,
    old: Option<&str>,
    update: Option<&str>,
    choice: Option<&str>,
) -> Result<()> {
    let mac = cfg!(target_os = "macos");
    let (unit, mut contents) = service(base)?;
    let existing = read(&unit, false)?;
    if let Some(mode) = choice {
        ensure!(
            existing
                .as_deref()
                .is_none_or(|text| access::mode(text).is_some()),
            "managed or custom service. Change privileges through its administrator"
        );
        contents = systemd_unit(mode);
    }
    let mut managed = false;
    if let Some(text) = &existing {
        ensure!(
            compatible(text, &contents, mac),
            "a different service already uses {}",
            unit.display()
        );
        managed = !mac && text.lines().any(|line| line.trim() == "# X-Orbit-Managed");
        if managed {
            ensure!(
                command(
                    "systemctl",
                    &["--user", "is-active", "--quiet", "neutron-orbit.path"],
                    true
                )?,
                "ask the machine administrator to activate neutron-orbit.path, then repeat setup"
            );
        }
    }
    if let Some(text) = update {
        save(path, text, old)?;
    }
    if existing.is_none() {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(unit.parent().context("missing service directory")?)?;
        save(&unit, &contents, None)?;
    }
    if let Some(previous) = &existing
        && choice.is_some()
        && previous != &contents
    {
        save(&unit, &contents, Some(previous))?;
        if let Err(error) = systemd(true, true) {
            save(&unit, previous, Some(&contents))
                .context("could not restore the previous unit")?;
            systemd(true, true).context("previous unit restored but restart failed")?;
            return Err(error.context("previous listener mode restored"));
        }
    } else if mac {
        launchd(&unit, update.is_some())?;
    } else if !managed {
        systemd(existing.is_none(), update.is_some())?;
    }
    Ok(())
}
