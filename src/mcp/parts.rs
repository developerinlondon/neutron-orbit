//! Preserve A2A parts without fetching sender URLs or using sender filenames.
use super::{Incoming, Profile, ulid};
use anyhow::{Context, Result, ensure};
use data_encoding::BASE64;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

const MAX_BYTES: usize = 4 << 20;
const RANGE: usize = 1 << 20;

#[derive(Default)]
pub(crate) struct Attachments {
    pub images: Vec<(String, String)>,
    pub image_paths: Vec<PathBuf>,
    files: Vec<PathBuf>,
}

impl Drop for Attachments {
    fn drop(&mut self) {
        for file in &self.files {
            if std::fs::remove_file(file).is_err() {
                eprintln!("Orbit could not remove a temporary attachment.");
            }
        }
    }
}

fn verified(bytes: &[u8], size: &Value, hash: &Value) -> bool {
    size == bytes.len() && hash == &hex::encode(Sha256::digest(bytes))
}

fn image(mime: &str, bytes: &[u8]) -> bool {
    match mime {
        "image/png" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "image/jpeg" => bytes.starts_with(&[0xff, 0xd8, 0xff]),
        "image/webp" => bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"),
        _ => false,
    }
}

pub(super) fn interactive(name: &str, value: &Value) -> Value {
    let mut content = vec![json!({"type":"text","text":value.to_string()})];
    if name == "download_file"
        && value["trust"] == "untrusted_data"
        && value.get("next_offset").is_none()
        && value.get("offset").is_none_or(|o| o == 0)
        && let (Some(data), Some(mime)) = (
            value["content_base64"].as_str(),
            value["media_type"].as_str(),
        )
        && let Ok(bytes) = BASE64.decode(data.as_bytes())
        && image(mime, &bytes)
        && verified(&bytes, &value["size"], &value["sha256"])
    {
        content.push(json!({"type":"image","mimeType":mime,"data":data}));
    }
    json!({"content":content,"structuredContent":value,"isError":false})
}

fn download(
    profile: &Profile,
    id: &str,
    size: usize,
    hash: &Value,
    deadline: Instant,
) -> Result<Vec<u8>> {
    ensure!(ulid(id));
    let mut out = Vec::with_capacity(size);
    loop {
        let offset = out.len();
        let length = (size - offset).clamp(1, RANGE);
        let timeout = deadline
            .checked_duration_since(Instant::now())
            .context("attachment timeout")?;
        let chunk = profile.call_with_timeout(
            "download_file",
            &json!({"blob_id":id,"offset":offset,"length":length}),
            timeout,
        )?;
        ensure!(
            chunk["blob_id"] == id
                && chunk["trust"] == "untrusted_data"
                && chunk["size"] == size
                && chunk["sha256"] == *hash
                && chunk["offset"] == offset
                && chunk["length"] == length
        );
        let bytes = BASE64.decode(
            chunk["content_base64"]
                .as_str()
                .context("missing bytes")?
                .as_bytes(),
        )?;
        ensure!(bytes.len() == length);
        out.extend_from_slice(&bytes);
        if out.len() == size {
            ensure!(chunk.get("next_offset").is_none());
            return Ok(out);
        }
        ensure!(chunk["next_offset"] == out.len());
    }
}

impl Incoming {
    fn materialize(&mut self, bytes: &[u8], suffix: &str) -> Result<PathBuf> {
        let dir = self.profile.helper.parent().context("missing profile")?;
        let path = dir.join(format!(".orbit-file-{}.{}", uuid::Uuid::new_v4(), suffix));
        let mut file = std::fs::File::options()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&path)?;
        self.attachments.files.push(path.clone());
        file.write_all(bytes)?;
        Ok(path)
    }

    pub(crate) fn prepare_parts(&mut self, data: &mut Value) -> Result<()> {
        let Some(parts) = data["untrusted_data"].get_mut("parts") else {
            return Ok(());
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut budget = MAX_BYTES;
        let host = self.profile.binding[1]["host"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let rows = parts.as_array_mut().context("invalid parts")?;
        ensure!(rows.len() <= 16);
        for part in rows {
            let meta = &part["metadata"];
            let blob = meta.get("neutronid.ai/blobId");
            if part.get("raw").is_none() && blob.is_none() {
                continue;
            }
            let size = meta["neutronid.ai/size"].as_u64().context("missing size")? as usize;
            ensure!(size > 0 && size <= budget && meta["neutronid.ai/omitted"] != true);
            budget -= size;
            let hash = &meta["neutronid.ai/sha256"];
            let bytes = if let Some(id) = blob {
                let id = id.as_str().context("missing id")?;
                ensure!(part["url"].as_str().is_some_and(|url| {
                    url.ends_with(&format!("/api/v1/engine/messages/blobs/{id}"))
                }));
                download(&self.profile, id, size, hash, deadline)?
            } else {
                BASE64.decode(part["raw"].as_str().context("missing bytes")?.as_bytes())?
            };
            ensure!(
                verified(&bytes, &meta["neutronid.ai/size"], hash),
                "invalid attachment"
            );
            part.as_object_mut().context("invalid part")?.remove("raw");
            let mime = part["mediaType"].as_str().unwrap_or_default();
            if image(mime, &bytes) && matches!(host.as_str(), "claude" | "codex") {
                if host == "codex" {
                    let path = self.materialize(&bytes, mime.trim_start_matches("image/"))?;
                    self.attachments.image_paths.push(path);
                }
                self.attachments
                    .images
                    .push((mime.to_string(), BASE64.encode(&bytes)));
                part["image_index"] = json!(self.attachments.images.len() - 1);
            } else if (mime.starts_with("text/") || mime == "application/json")
                && bytes.len() <= 65536
            {
                part["text"] = json!(std::str::from_utf8(&bytes)?);
            } else {
                ensure!(
                    self.delegation.is_some() && host != "openbot",
                    "file needs review"
                );
                part["local_path"] = json!(self.materialize(&bytes, "bin")?);
            }
        }
        ensure!(parts.to_string().len() <= 256 * 1024, "oversized prompt");
        Ok(())
    }
}
