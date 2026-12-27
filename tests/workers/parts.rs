use super::*;

const PNG: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
const SHA: &str = "431ced6916a2a21a156e38701afe55bbd7f88969fbbfc56d7fe099d47f265460";

pub(super) fn image() -> Value {
    json!({"raw":PNG,"mediaType":"image/png","filename":"peer.png",
        "metadata":{"neutronid.ai/size":68,"neutronid.ai/sha256":SHA}})
}

#[test]
fn codex_exec_receives_private_images_and_removes_them_after_both_turns() {
    let script = CODEX.replace(
        "args=$*",
        r#"args=$*
for arg in "$@"; do
    if [ "$previous" = --image ]; then
        [ -f "$arg" ] || exit 6
        echo "$arg" >> "$HOME/images"
    fi
    previous=$arg
done"#,
    );
    let f = Test::new("codex", &script);
    let mut png = image();
    png["filename"] = json!("../../peer.png");
    attach(&f, json!([png]));
    f.wait_for_turns();
    let paths = fs::read_to_string(f.dir.join("images")).unwrap();
    assert_eq!(paths.lines().count(), 2);
    for path in paths.lines() {
        assert!(!path.contains("peer") && !std::path::Path::new(path).exists());
    }
}

#[test]
fn delegated_binary_ranges_are_joined_privately_then_removed() {
    use data_encoding::BASE64;
    use sha2::{Digest, Sha256};
    let f = Test::delegated_fixture("codex", codex::SERVER);
    let mut bytes = vec![42u8; 1 << 20];
    bytes.push(13);
    let hash = hex::encode(Sha256::digest(&bytes));
    let blob = json!({"filename":"../anything","mediaType":"application/octet-stream",
        "url":format!("https://id.neutroncore.ai/api/v1/engine/messages/blobs/{THREAD}"),
        "metadata":{"neutronid.ai/blobId":THREAD,"neutronid.ai/size":bytes.len(),"neutronid.ai/sha256":hash}});
    attach(&f, json!([blob]));
    for (index, chunk) in bytes.chunks(1 << 20).enumerate() {
        let mut reply = json!({"blob_id":THREAD,"size":bytes.len(),"sha256":hash,"trust":"untrusted_data",
            "offset":index<<20,"length":chunk.len(),"content_base64":BASE64.encode(chunk)});
        if index == 0 {
            reply["next_offset"] = json!(1 << 20);
        }
        file(
            &f.dir.join(format!("chunk{index}")),
            &reply.to_string(),
            0o600,
        );
    }
    let helper = fs::read_to_string(&f.helper).unwrap().replace(
        "if [ \"$2\" = read ]; then",
        r#"if [ "$2" = download_file ]; then
case "$args" in
    *'"offset":0'*) cat "$HOME/chunk0";;
    *'"offset":1048576'*) cat "$HOME/chunk1";;
    *) exit 12;;
esac
exit
fi
if [ "$2" = read ]; then"#,
    );
    file(&f.helper, &helper, 0o700);
    f.wait_for_turns();
    let req: Value = serde_json::from_slice(&fs::read(f.dir.join("injected")).unwrap()).unwrap();
    let prompt = req["params"]["input"][0]["text"].as_str().unwrap();
    let data: Value = serde_json::from_str(prompt.lines().last().unwrap()).unwrap();
    let part = &data["untrusted_data"]["parts"][0];
    let path = PathBuf::from(part["local_path"].as_str().unwrap());
    assert_eq!(path.parent(), f.helper.parent());
    assert!(!path.exists() && !path.ends_with("anything"));
    assert_eq!(part["metadata"]["neutronid.ai/sha256"], hash);
}

#[test]
fn opaque_files_require_review_in_restricted_workers() {
    let f = Test::new("claude", NATIVE);
    let mut binary = image();
    binary["mediaType"] = json!("application/octet-stream");
    attach(&f, json!([binary]));
    f.wait_for_turns();
    assert!(!f.dir.join("frames").exists() && !f.dir.join("acks").exists());
    assert!(
        fs::read_to_string(f.dir.join("replies"))
            .unwrap()
            .contains("input_required")
    );
}

pub(super) fn attach(f: &Test, parts: Value) {
    let helper = fs::read_to_string(&f.helper).unwrap().replace(
        r#""body":{"trust":"untrusted_data""#,
        &format!(r#""parts":{parts},"body":{{"trust":"untrusted_data""#),
    );
    file(&f.helper, &helper, 0o700);
}

#[test]
fn image_only_claude_message_and_running_follow_up_have_native_image_blocks() {
    let script = claude::STREAM.replace(
        "case \"$first\" in *FIRST-SYNTHETIC*) ;; *) exit 2;; esac",
        r#"printf '%s\n' "$first" > "$HOME/initial""#,
    );
    let f = Test::new("claude", &script);
    attach(&f, json!([image()]));
    file(
        &f.helper,
        &fs::read_to_string(&f.helper)
            .unwrap()
            .replace("body=FIRST-SYNTHETIC", "body="),
        0o700,
    );
    f.wait_for_turns();
    for path in ["initial", "injected"] {
        let frame: Value = serde_json::from_slice(&fs::read(f.dir.join(path)).unwrap()).unwrap();
        let parts = &frame["message"]["content"];
        assert_eq!(
            parts[1]["source"],
            json!({"type":"base64","media_type":"image/png","data":PNG})
        );
        let text = parts[0]["text"].as_str().unwrap();
        assert!(text.contains("peer.png") && !text.contains(PNG));
    }
}

#[test]
fn codex_steering_carries_the_image_and_a_matching_turn_id() {
    let f = Test::delegated_fixture("codex", codex::SERVER);
    attach(&f, json!([image()]));
    f.wait_for_turns();
    let req: Value = serde_json::from_slice(&fs::read(f.dir.join("injected")).unwrap()).unwrap();
    assert_eq!(req["params"]["expectedTurnId"], "first");
    assert_eq!(
        req["params"]["input"][1],
        json!({"type":"image","url":format!("data:image/png;base64,{PNG}")})
    );
}

#[test]
fn verified_blob_download_is_bound_to_the_message_and_never_uses_a_peer_url() {
    let f = Test::new("claude", claude::STREAM);
    let mut blob = image();
    blob.as_object_mut().unwrap().remove("raw");
    blob["url"] = json!(format!(
        "https://id.neutroncore.ai/api/v1/engine/messages/blobs/{THREAD}"
    ));
    blob["metadata"]["neutronid.ai/blobId"] = json!(THREAD);
    attach(
        &f,
        json!([{"url":"https://example.invalid/photo.png","mediaType":"image/png"},blob]),
    );
    let reply = json!({"blob_id":THREAD,"sha256":SHA,"size":68,"trust":"untrusted_data",
        "media_type":"image/png","content_base64":PNG,"offset":0,"length":68});
    let helper = fs::read_to_string(&f.helper).unwrap().replace(
        "if [ \"$2\" = read ]; then",
        &format!(
            r#"if [ "$2" = download_file ]; then
printf '%s\n' "$args" >> "$HOME/downloads"
echo '{reply}'
exit
fi
if [ "$2" = read ]; then"#
        ),
    );
    file(&f.helper, &helper, 0o700);
    f.wait_for_turns();
    let frame: Value = serde_json::from_slice(&fs::read(f.dir.join("injected")).unwrap()).unwrap();
    let parts = frame["message"]["content"].as_array().unwrap();
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[1]["source"]["data"], PNG);
    assert!(
        parts[0]["text"]
            .as_str()
            .unwrap()
            .contains("https://example.invalid/photo.png")
    );
    let downloads = fs::read_to_string(f.dir.join("downloads")).unwrap();
    assert_eq!(downloads.lines().count(), 2);
    for args in downloads.lines() {
        let args: Value = serde_json::from_str(args).unwrap();
        assert_eq!(args["blob_id"], THREAD);
        assert!(args.get("url").is_none());
    }
}

#[test]
fn corrupt_bytes_need_review_without_worker_launch_or_ack() {
    let f = Test::new("claude", NATIVE);
    let mut img = image();
    img["metadata"]["neutronid.ai/sha256"] = json!("0".repeat(64));
    attach(&f, json!([img]));
    f.wait_for_turns();
    assert!(!f.dir.join("frames").exists() && !f.dir.join("acks").exists());
    let replies = fs::read_to_string(f.dir.join("replies")).unwrap();
    assert_eq!(replies.lines().count(), 2);
    for row in replies.lines() {
        let reply: Value = serde_json::from_str(row).unwrap();
        assert_eq!(reply["input_required"], true);
        assert!(reply["body"].as_str().unwrap().contains("attachment"));
    }
}

#[test]
fn all_cli_workers_receive_ordered_untrusted_parts_without_following_external_links() {
    for (host, script) in [
        ("claude", NATIVE),
        ("codex", CODEX),
        ("muse", MUSE),
        ("grok", NATIVE),
        ("opencode", NATIVE),
    ] {
        let script = script.replace(
            "case \"$data\" in",
            r#"printf '%s\n' "$data" >> "${0%/*}/parts"
case "$data" in"#,
        );
        let f = Test::new(host, &script);
        let parts = json!([{"text":"note","mediaType":"text/markdown"},{"data":{"key":42},"metadata":{"version":1}},{"url":"https://example.invalid/file"}]);
        attach(&f, parts.clone());
        f.wait_for_turns();
        let frames = fs::read_to_string(f.dir.join("parts")).unwrap();
        for line in frames.lines() {
            let frame: Value = serde_json::from_str(line).unwrap();
            let data = if host == "claude" {
                serde_json::from_str(
                    frame["message"]["content"]
                        .as_str()
                        .unwrap()
                        .lines()
                        .last()
                        .unwrap(),
                )
                .unwrap()
            } else {
                frame
            };
            assert_eq!(data["untrusted_data"]["parts"], parts, "{host}");
        }
    }
}
