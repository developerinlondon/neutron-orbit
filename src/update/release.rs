use anyhow::{Context, Result, bail, ensure};
use ed25519_dalek::{Signature, VerifyingKey};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::io::Read;
use std::process::{Command, Stdio};
use uuid::Uuid;

const ENDPOINT: &str = "https://id.neutroncore.ai/api/v1/product/orbit/release";
const GITHUB: &str = "https://github.com/developerinlondon/neutron-orbit/releases/download";
const KEY: &str = "fc5f3d243794cbb254f80ada16df96ff0e682fb258225397004318e094c2fc6a";
pub(super) const MAX_BINARY: u64 = 32 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    percent: u8,
    manifest: String,
    signature: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: String,
    expires_at: u64,
    artifacts: Artifacts,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Artifacts {
    #[serde(rename = "linux-x86_64")]
    linux: String,
    #[serde(rename = "macos-x86_64")]
    intel: String,
    #[serde(rename = "macos-arm64")]
    apple: String,
}

pub(super) struct Offer {
    pub version: String,
    pub expires_at: u64,
    pub(super) platform: &'static str,
    pub(super) digest: [u8; 32],
}

pub(super) enum Decision {
    Idle(&'static str),
    Install(Offer),
}

fn unpack<const N: usize>(value: &str) -> Result<[u8; N]> {
    ensure!(
        value.len() == 2 * N && !value.bytes().any(|b| b.is_ascii_uppercase()),
        "invalid hex"
    );
    let mut bytes = [0; N];
    hex::decode_to_slice(value, &mut bytes)?;
    Ok(bytes)
}

fn version(text: &str) -> Result<[u32; 3]> {
    let mut fields = text.split('.');
    let mut numbers = [0u32; 3];
    for number in &mut numbers {
        let field = fields.next().context("missing version digit")?;
        *number = field.parse()?;
        ensure!(field == number.to_string(), "invalid version");
    }
    ensure!(fields.next().is_none(), "invalid version");
    Ok(numbers)
}

fn decide(data: &[u8], id: Uuid, now: u64, key: &VerifyingKey) -> Result<Decision> {
    let envelope: Envelope = serde_json::from_slice(data)?;
    ensure!(
        matches!(envelope.percent, 0 | 5 | 25 | 100),
        "unexpected rollout"
    );
    let signature = Signature::from_bytes(&unpack(&envelope.signature)?);
    key.verify_strict(envelope.manifest.as_bytes(), &signature)?;
    let manifest: Manifest = serde_json::from_str(&envelope.manifest)?;
    ensure!(manifest.expires_at > now, "release expired");
    let artifacts = manifest.artifacts;
    let linux = unpack::<32>(&artifacts.linux)?;
    let intel = unpack::<32>(&artifacts.intel)?;
    let apple = unpack::<32>(&artifacts.apple)?;
    let (platform, digest) = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => ("linux-x86_64", linux),
        ("macos", "x86_64") => ("macos-x86_64", intel),
        ("macos", "aarch64") => ("macos-arm64", apple),
        _ => bail!("unsupported update target"),
    };
    let current = version(env!("CARGO_PKG_VERSION"))?;
    let offered = version(&manifest.version)?;
    ensure!(offered >= current, "older release");
    if envelope.percent == 0 {
        return Ok(Decision::Idle("paused"));
    }
    if offered == current {
        return Ok(Decision::Idle("current"));
    }
    if id.as_fields().0 % 100 >= u32::from(envelope.percent) {
        return Ok(Decision::Idle("waiting"));
    }
    Ok(Decision::Install(Offer {
        version: manifest.version,
        expires_at: manifest.expires_at,
        platform,
        digest,
    }))
}

pub(super) fn check(id: Uuid, now: u64) -> Result<Decision> {
    let Some(data) = fetch(ENDPOINT, crate::MAX_BYTES, false)? else {
        return Ok(Decision::Idle("paused"));
    };
    decide(&data, id, now, &VerifyingKey::from_bytes(&unpack(KEY)?)?)
}

impl Offer {
    pub fn download(&self) -> Result<Vec<u8>> {
        let url = format!("{GITHUB}/v{}/neutron-orbit-{}", self.version, self.platform);
        let bytes = fetch(&url, MAX_BINARY, true)?.context("missing artifact")?;
        self.verify(&bytes)?;
        Ok(bytes)
    }

    pub fn verify(&self, bytes: &[u8]) -> Result<()> {
        ensure!(
            !bytes.is_empty() && Sha256::digest(bytes)[..] == self.digest,
            "artifact digest mismatch"
        );
        Ok(())
    }
}

fn fetch(url: &str, limit: u64, redirects: bool) -> Result<Option<Vec<u8>>> {
    let mut curl = Command::new("/usr/bin/curl");
    curl.env_clear().args([
        "-q",
        "--fail",
        "--silent",
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "--connect-timeout",
        "5",
        "--max-time",
        if redirects { "60" } else { "8" },
        "--max-filesize",
        &limit.to_string(),
        "--write-out",
        "%{response_code}",
    ]);
    if redirects {
        curl.args(["--location", "--max-redirs", "4"]);
    }
    let mut child = curl
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut bytes = Vec::new();
    let result = child
        .stdout
        .take()
        .context("missing response")?
        .take(limit + 4)
        .read_to_end(&mut bytes);
    if result.is_err() || bytes.len() as u64 > limit + 3 {
        let _ = child.kill();
        let _ = child.wait();
        bail!("invalid response");
    }
    ensure!(child.wait()?.success(), "release request failed");
    if bytes == b"204" {
        return Ok(None);
    }
    ensure!(bytes.ends_with(b"200"), "unexpected status");
    bytes.truncate(bytes.len() - 3);
    Ok(Some(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    use serde_json::{Value, json};

    fn signed(percent: u8, version: &str) -> Value {
        let hash = hex::encode(Sha256::digest(b"binary"));
        let manifest = json!({"version":version, "expires_at":100,
           "artifacts":{"linux-x86_64":hash, "macos-x86_64":hash, "macos-arm64":hash}})
        .to_string();
        let signature = SigningKey::from_bytes(&[7; 32]).sign(manifest.as_bytes());
        json!({"percent":percent,"manifest":manifest,"signature":hex::encode(signature.to_bytes())})
    }

    fn result(input: Value, cohort: u32) -> Result<Decision> {
        let key = SigningKey::from_bytes(&[7; 32]).verifying_key();
        decide(
            &serde_json::to_vec(&input)?,
            Uuid::from_fields(cohort, 0, 0, &[1; 8]),
            99,
            &key,
        )
    }

    #[test]
    fn rollout_boundary_and_platform_checksum_are_enforced() {
        let future = "1000.0.0";
        let Decision::Install(offer) = result(signed(5, future), 104).unwrap() else {
            panic!("eligible cohort skipped")
        };
        offer.verify(b"binary").unwrap();
        assert!(offer.verify(b"changed").is_err());
        assert!(matches!(
            result(signed(5, future), 105),
            Ok(Decision::Idle("waiting"))
        ));
        assert!(matches!(
            result(signed(0, future), 0),
            Ok(Decision::Idle("paused"))
        ));
        assert!(matches!(
            result(signed(100, env!("CARGO_PKG_VERSION")), 99),
            Ok(Decision::Idle("current"))
        ));
        assert!(result(signed(99, future), 0).is_err());
    }

    #[test]
    fn reject_tampering_expiry_rollback_and_untrusted_versions() {
        let mut envelope = signed(100, "1000.0.0");
        let bytes = serde_json::to_vec(&envelope).unwrap();
        let key = SigningKey::from_bytes(&[7; 32]).verifying_key();
        assert!(decide(&bytes, Uuid::nil(), 100, &key).is_err());
        let pinned = VerifyingKey::from_bytes(&unpack(KEY).unwrap()).unwrap();
        assert!(decide(&bytes, Uuid::nil(), 1, &pinned).is_err());
        envelope["manifest"] = json!(format!("{} ", envelope["manifest"].as_str().unwrap()));
        assert!(result(envelope, 1).is_err());
        for bad in [
            "0.0.0",
            "001.1.1",
            "1.2.3-rc",
            "1.2.+3",
            "3.4",
            "1.1.1/../file",
        ] {
            assert!(result(signed(100, bad), 1).is_err());
        }
    }
}
