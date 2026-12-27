use crate::machine::{Binding, bindings};
use crate::routes::{ulid, valid_did};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::fs::{self, File, TryLockError};
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

fn private(path: &Path, owner: u32) -> Result<Option<File>> {
    let meta = match path.symlink_metadata() {
        Ok(meta) => meta,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    ensure!(
        meta.is_file() && meta.uid() == owner && meta.mode() & 0o077 == 0,
        "unsafe status file"
    );
    let file = File::open(path)?;
    let actual = file.metadata()?;
    ensure!(
        actual.dev() == meta.dev() && actual.ino() == meta.ino(),
        "file changed"
    );
    Ok(Some(file))
}

// Probe the existing supervisor lock and drop the descriptor immediately.
// Neither the existence nor the modification time of the lock proves liveness.
fn lock(path: &Path, owner: u32) -> &'static str {
    let file = match private(path, owner) {
        Ok(Some(file)) => file,
        Ok(None) => return "missing",
        Err(_) => return "unavailable",
    };
    match file.try_lock_shared() {
        Ok(()) => "free",
        Err(TryLockError::WouldBlock) => "held",
        Err(TryLockError::Error(_)) => "unavailable",
    }
}

fn document(file: &File, limit: u64) -> Result<Value> {
    ensure!(file.metadata()?.len() <= limit, "oversized status file");
    Ok(serde_json::from_reader(file.take(limit))?)
}

fn notice(path: &Path, owner: u32, agent: &Binding) -> Result<(&'static str, Option<u64>)> {
    let Some(file) = private(path, owner)? else {
        return Ok(("none", None));
    };
    let cursor = document(&file, crate::MAX_BYTES)?;
    ensure!(
        cursor["messageId"].as_str().is_some_and(ulid),
        "invalid cursor"
    );
    if cursor["recipient"] != agent.did
        || cursor["binding"] != json!([agent.did, agent.host, agent.target])
    {
        return Ok(("stale", None));
    }
    let age = file.metadata()?.modified()?.elapsed()?.as_secs();
    Ok(("recorded", Some(age)))
}

fn login_required(profile: &Path, owner: u32, agent: &Binding) -> Result<bool> {
    if agent.host != "claude" || !agent.routes.automatic {
        return Ok(false);
    }
    let Some(file) = private(&profile.join("orbit-pending.json"), owner)? else {
        return Ok(false);
    };
    let state = document(&file, 1024 * 1024)?;
    Ok(
        state["binding"] == json!([agent.did, agent.host, agent.target])
            && state["login_required"] == true,
    )
}

fn update(home: &Path, owner: u32) -> Result<String> {
    if !crate::setup::user_service(home)? {
        return Ok("managed".to_string());
    }
    let path = home.join(".config/neutron-orbit/update.json");
    let Some(file) = private(&path, owner)? else {
        return Ok("waiting".to_string());
    };
    Ok(crate::update::status(&document(&file, crate::MAX_BYTES)?).to_string())
}

fn snapshot() -> Result<Value> {
    let home = std::env::var_os("HOME").context("missing home")?;
    snapshot_at(Path::new(&home))
}

pub(crate) fn for_agent(home: &Path, did: &str) -> Value {
    let Ok(state) = snapshot_at(home) else {
        return json!({"listener":"unavailable"});
    };
    let Some(row) = state["agents"]
        .as_array()
        .and_then(|agents| agents.iter().find(|row| row["did"] == did))
    else {
        return json!({"listener":"unavailable"});
    };
    let listener = match (state["state"].as_str(), row["listener_lock"].as_str()) {
        (Some("running"), Some("held")) => "running",
        (Some("offline"), _) | (_, Some("free" | "missing")) => "offline",
        _ => "unavailable",
    };
    json!({"listener":listener,"execution":row["execution"],"auto_sessions":row["auto_sessions"],"setup_error":row["setup_error"]})
}

fn snapshot_at(home: &Path) -> Result<Value> {
    ensure!(home.is_absolute(), "invalid home");
    let owner = fs::metadata(home)?.uid();
    let dir = home.join(".config/neutron-orbit");
    let Some(file) = private(&dir.join("machine.json"), owner)? else {
        return Ok(json!({"state":"unconfigured","agents":[]}));
    };
    let config = document(&file, 1024 * 1024)?;
    let machine_lock = lock(&dir.join("machine.lock"), owner);
    let state = match machine_lock {
        "held" => "running",
        "free" | "missing" => "offline",
        _ => "unavailable",
    };
    let mut agents = Vec::new();
    for agent in bindings(&config)? {
        ensure!(valid_did(&agent.did), "invalid identity");
        let profile = agent.helper.parent().context("missing profile")?;
        let (notification, age) =
            notice(&profile.join("orbit.json"), owner, &agent).unwrap_or(("unavailable", None));
        let mut row = json!({
            "did":agent.did,"host":agent.host,"route_count":agent.routes.count(),
            "auto_sessions":agent.routes.automatic,
            "execution":agent.routes.execution.name(),
            "listener_lock":lock(&profile.join("orbit.lock"),owner),
            "notification":notification,"last_notification_age_seconds":age,
        });
        if login_required(profile, owner, &agent).unwrap_or(false) {
            row["setup_error"] = json!("not_logged_in");
        }
        agents.push(row);
    }
    Ok(json!({
      "machine":{"id":config["id"],"name":config["name"]},
      "version":env!("CARGO_PKG_VERSION"), "update":update(home,owner).unwrap_or_else(|_|"unavailable".into()),
      "state":state,"machine_lock":machine_lock,"agents":agents,
    }))
}

fn display(status: &Value, mut out: impl Write) -> Result<()> {
    let state = status["state"].as_str().unwrap_or("unavailable");
    if status["machine"].is_null() {
        match state {
            "unconfigured" => writeln!(
                out,
                "Orbit is not configured. Run orbit setup after approving an agent."
            )?,
            _ => writeln!(
                out,
                "Orbit status unavailable. Check your private machine configuration."
            )?,
        }
        return Ok(());
    }
    writeln!(
        out,
        "Orbit {} · {} · {state} (machine lock {}) · updates {}",
        status["version"].as_str().unwrap_or_default(),
        status["machine"]["name"].as_str().unwrap_or_default(),
        status["machine_lock"].as_str().unwrap_or_default(),
        status["update"].as_str().unwrap_or_default()
    )?;
    if let Some(agents) = status["agents"].as_array() {
        if agents.is_empty() {
            writeln!(out, "No agents configured.")?;
        }
        for row in agents {
            let last = match row["last_notification_age_seconds"].as_u64() {
                Some(age) => format!("{age}s ago"),
                None => row["notification"]
                    .as_str()
                    .unwrap_or("unavailable")
                    .to_owned(),
            };
            writeln!(
                out,
                "  {} · {} · {} routes · {} · listener lock {} · last accepted notice {last}",
                row["host"].as_str().unwrap_or_default(),
                row["did"].as_str().unwrap_or_default(),
                row["route_count"],
                if row["auto_sessions"] == true {
                    row["execution"].as_str().unwrap_or("manual")
                } else {
                    "pinned inbox"
                },
                row["listener_lock"].as_str().unwrap_or_default()
            )?;
            if row["setup_error"] == "not_logged_in" {
                writeln!(
                    out,
                    "    Setup error · Claude Code is not logged in. Run /login in Claude Code."
                )?;
            }
        }
    }
    writeln!(
        out,
        "Local status only. A held lock does not confirm a connection to Core."
    )?;
    Ok(())
}

pub fn run(as_json: bool) -> Result<()> {
    let status = snapshot().unwrap_or_else(|_| json!({"state":"unavailable","agents":[]}));
    let mut out = io::stdout().lock();
    if as_json {
        writeln!(out, "{status}")?;
        return Ok(());
    }
    display(&status, out)
}
