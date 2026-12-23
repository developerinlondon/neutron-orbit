use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::fs::{self, File};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;
use uuid::Uuid;

pub(crate) struct Binding {
    pub did: String,
    pub host: String,
    pub target: String,
    pub helper: PathBuf,
    pub model: Option<String>,
    report: Value,
    pub routes: crate::routes::Routes,
}

fn field<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value[key]
        .as_str()
        .filter(|s| !s.trim().is_empty() && !s.contains(char::is_control))
        .with_context(|| format!("missing or invalid {key}"))
}

pub(crate) fn validate_config(config: &Value) -> Result<()> {
    bindings(config).map(drop)
}

pub(crate) fn dedicated(host: &str) -> bool {
    matches!(host, "claude" | "grok" | "opencode")
}

pub(crate) fn cli(host: &str) -> bool {
    matches!(host, "codex" | "muse") || dedicated(host)
}

pub(crate) fn target(host: &str, target: &str, automatic: bool) -> Result<()> {
    if dedicated(host) {
        ensure!(automatic && target == "-", "use - and --auto-sessions");
        return Ok(());
    }
    ensure!(cli(host) || host == "desktop", "unsupported listener");
    crate::validate(host, target)
}

pub(crate) fn valid_model(model: &str) -> bool {
    model.len() <= 160
        && model.contains('/')
        && model.split('/').all(|s| {
            s.starts_with(|c: char| c.is_ascii_alphanumeric())
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b))
        })
}

pub(crate) fn bindings(config: &Value) -> Result<Vec<Binding>> {
    let id = Uuid::parse_str(field(config, "id")?)?;
    let name = field(config, "name")?;
    ensure!(
        !id.is_nil() && name.chars().count() <= 64,
        "invalid machine identity"
    );
    let agents = config["agents"].as_array().context("missing agents")?;
    ensure!(agents.len() <= 64, "expected up to 64 agents");
    let mut identities = HashSet::new();
    let mut profiles = HashSet::new();
    let mut targets = HashSet::new();
    let mut result = Vec::new();
    for row in agents {
        let did = field(row, "did")?;
        let host = field(row, "host")?;
        let destination = field(row, "target")?;
        let helper = PathBuf::from(field(row, "helper")?);
        ensure!(
            did.starts_with("did:") && identities.insert(did),
            "invalid or repeated agent"
        );
        ensure!(
            helper.is_absolute() && profiles.insert(helper.clone()),
            "use one absolute helper per agent"
        );
        target(host, destination, row["auto_sessions"] == true)?;
        if host == "opencode" {
            ensure!(
                valid_model(field(row, "model")?),
                "OpenCode requires --model provider/model"
            );
        }
        if host != "desktop" {
            ensure!(targets.insert(host), "one identity per CLI harness");
        }
        let report = json!({
            "id": id.to_string(), "name": name, "harness": host,
            "version": env!("CARGO_PKG_VERSION"), "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH
        });
        result.push(Binding {
            did: did.into(),
            host: host.into(),
            target: destination.into(),
            helper,
            model: row["model"].as_str().map(str::to_owned),
            report,
            routes: crate::routes::Routes::parse(host, row)?,
        });
    }
    Ok(result)
}

pub(crate) struct Runtime<'a> {
    pub stopping: std::sync::atomic::AtomicBool,
    pub install: Option<&'a crate::update::Install>,
}

pub fn serve(path: &Path, trial: bool) -> Result<()> {
    ensure!(path.is_absolute(), "use an absolute configuration path");
    let file = fs::metadata(path)?;
    ensure!(
        file.is_file() && file.permissions().mode() & 0o077 == 0,
        "use a private configuration file (0600)"
    );
    let config = serde_json::from_slice(&fs::read(path)?)?;
    let agents = bindings(&config)?;
    let id = Uuid::parse_str(field(&config, "id")?)?;
    let guard = File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path.with_extension("lock"))?;
    guard.try_lock().context("Orbit is already running")?;
    let updates = crate::update::start(path, id, trial)?;
    loop {
        let runtime = Runtime {
            stopping: std::sync::atomic::AtomicBool::new(false),
            install: updates.as_ref(),
        };
        std::thread::scope(|scope| {
            for agent in &agents {
                if agent.routes.automatic
                    && agent.routes.execution == crate::routes::Execution::Manual
                {
                    continue;
                }
                let runtime = &runtime;
                scope.spawn(move || {
                    while !runtime.stopping.load(std::sync::atomic::Ordering::Relaxed) {
                        if let Err(error) = crate::watch::run(
                            &agent.did,
                            &agent.host,
                            &agent.target,
                            &agent.helper,
                            Some((&agent.report, runtime)),
                            &agent.routes,
                        ) {
                            eprintln!("{} listener unavailable: {error}", agent.host);
                            std::thread::sleep(Duration::from_secs(60));
                        }
                    }
                });
            }
            if let Some(update) = &updates
                && !agents.is_empty()
            {
                update.wait();
                runtime
                    .stopping
                    .store(true, std::sync::atomic::Ordering::Relaxed);
            }
        });
        let Some(update) = &updates else {
            return Ok(());
        };
        if agents.is_empty() {
            return Ok(());
        }
        update.handoff();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_cli_identity_per_machine_and_no_local_paths_in_reports() {
        let id = "078b6b42-be69-486c-a1e8-b57e1621d6e0";
        let mut config = json!({"name":"Studio","id":id,"agents":[
            {"did":"did:web:a","host":"codex","target":id,"helper":"/private/a"},
            {"did":"did:web:b","host":"codex","target":id,"helper":"/private/b"}
        ]});
        assert!(bindings(&config).is_err());
        config["agents"][1]["host"] = json!("muse");
        let agents = bindings(&config).unwrap();
        assert_eq!(agents[0].report["id"], agents[1].report["id"]);
        assert!(!agents[0].report.to_string().contains("/private"));
        config["agents"][1]["did"] = json!("did:web:a");
        assert!(bindings(&config).is_err());
    }
}
