use crate::mcp::read_private;
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

pub(super) fn root(home: &Path) -> PathBuf {
    if cfg!(target_os = "macos") {
        home.join("Library/Application Support/OpenBot/mcp")
    } else {
        home.join(".config/OpenBot/mcp")
    }
}

// OpenBot's tools/list cannot reveal a delegation or all-agents grant.
// Inspect only the selected grant. Its name alone can be reused after revocation.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Grant {
    name: String,
    agent_ids: Vec<String>,
    actions: Vec<String>,
    #[serde(default)]
    resource_ids: Vec<String>,
    #[serde(rename = "expiresAt")]
    _expires: Option<String>,
    #[serde(rename = "runsPerHour")]
    _rate: Option<u32>,
    #[serde(rename = "maxConcurrent")]
    _concurrency: Option<u32>,
    #[serde(rename = "budgetUsd")]
    _budget: Option<f64>,
}

pub(super) fn check(home: &Path, agent: &str, name: &str) -> Result<[u8; 32]> {
    crate::machine::target("openbot", agent, true)?;
    ensure!(
        home.is_absolute() && super::valid_grant_name(name),
        "invalid local OpenBot grant"
    );
    let dir = root(home);
    let read = |path: &Path, max| {
        read_private(home, path, max)
            .map_err(|_| anyhow::anyhow!("OpenBot grant unavailable or permissions unsafe"))
    };
    let port = read(&dir.join("port"), 16)?;
    let port: u16 = std::str::from_utf8(&port)?.trim().parse()?;
    ensure!(port >= 1024, "invalid local OpenBot port");
    let mut token = read(&dir.join("clients").join(name), 43)?;
    ensure!(
        token.len() == 43
            && token
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(b)),
        "invalid local key"
    );
    let digest = Sha256::digest(&token);
    token.fill(0);
    let file = dir
        .join("grants")
        .join(format!("{}.json", hex::encode(digest)));
    let data = read(&file, 16 * 1024)?;
    let grant: Grant = serde_json::from_slice(&data)
        .ok()
        .context("use a local Tasks-only OpenBot connection")?;
    ensure!(
        grant.name == name
            && grant.agent_ids == [agent]
            && grant.actions == ["tasks"]
            && grant.resource_ids.is_empty(),
        "select only the named OpenBot agent and the Tasks permission"
    );
    Ok(digest.into())
}
