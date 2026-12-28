use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use uuid::Uuid;

const SESSION: &str = "39d74411-b5ca-418f-beed-7b340cb774e5";

fn write(path: &Path, text: &str, mode: u32) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

struct Fixture {
    home: PathBuf,
    bin: PathBuf,
    config: PathBuf,
    unit: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let home = std::env::temp_dir().join(format!("Orbit & {}", Uuid::new_v4()));
        let bin = home.join(".local/bin");
        let config = home.join(".config/neutron-orbit/machine.json");
        let unit = if cfg!(target_os = "macos") {
            home.join("Library/LaunchAgents/ai.neutroncore.orbit.plist")
        } else {
            home.join(".config/systemd/user/neutron-orbit.service")
        };
        write(&bin.join("id"), "#!/bin/sh\necho 501\n", 0o700);
        let manager = r#"#!/bin/sh
echo "$*" >> "$HOME/calls"
case "$*" in
  *is-enabled*) test -f "$HOME/enabled" ;;
  *enable*) : > "$HOME/enabled" ;;
  *is-active*|print*) test -f "$HOME/running" ;;
  *start*|bootstrap*) test ! -f "$HOME/fail" && : > "$HOME/running" ;;
esac
"#;
        for program in ["systemctl", "launchctl"] {
            write(&bin.join(program), manager, 0o700);
        }
        symlink(
            env!("CARGO_BIN_EXE_neutron-orbit"),
            bin.join("neutron-orbit"),
        )
        .unwrap();
        Self {
            home,
            bin,
            config,
            unit,
        }
    }

    fn helper(&self, name: &str, did: &str) -> PathBuf {
        let path = self.home.join(name).join("helper");
        let body =
            format!("#!/bin/sh\n[ \"$*\" = 'call whoami {{}}' ] && echo '{{\"did\":\"{did}\"}}'\n");
        write(&path, &body, 0o700);
        path
    }

    fn setup(&self, host: &str, target: &str, helper: &Path, expect_success: bool) {
        let result = Command::new(self.bin.join("neutron-orbit"))
            .env_clear()
            .env("HOME", &self.home)
            .env("PATH", &self.bin)
            .args(["setup", host, target])
            .arg(helper)
            .output()
            .unwrap();
        assert_eq!(
            result.status.success(),
            expect_success,
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    }

    fn config(&self) -> Value {
        serde_json::from_slice(&fs::read(&self.config).unwrap()).unwrap()
    }

    fn calls(&self) -> String {
        fs::read_to_string(self.home.join("calls")).unwrap()
    }

    fn status(&self, as_json: bool) -> String {
        let mut cmd = Command::new(self.bin.join("neutron-orbit"));
        cmd.env_clear()
            .env("HOME", &self.home)
            .env("PATH", &self.bin)
            .arg("status");
        if as_json {
            cmd.arg("--json");
        }
        let output = cmd.output().unwrap();
        assert!(output.status.success() && output.stderr.is_empty());
        String::from_utf8(output.stdout).unwrap()
    }

    fn snapshot(&self) -> Value {
        serde_json::from_str(&self.status(true)).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.home).unwrap();
    }
}

#[cfg(target_os = "linux")]
impl Fixture {
    fn invoke(&self, args: &[&str], success: bool) -> String {
        let out = Command::new(self.bin.join("neutron-orbit"))
            .env_clear()
            .env("HOME", &self.home)
            .env("PATH", &self.bin)
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.success(), success, "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    }
}

#[cfg(target_os = "linux")]
#[test]
fn privilege_choice_survives_repeat_setup_and_changes_without_rebinding() {
    let f = Fixture::new();
    let helper = f.helper("alpha", "did:web:alpha");
    f.invoke(
        &[
            "setup",
            "codex",
            SESSION,
            helper.to_str().unwrap(),
            "--run-as",
            "sudo",
        ],
        true,
    );
    let initial = f.config();
    f.setup("codex", SESSION, &helper, true);
    assert!(f.invoke(&["run-as"], true).ends_with(": sudo\n"));
    assert!(
        fs::read_to_string(&f.unit)
            .unwrap()
            .contains("NoNewPrivileges=no")
    );
    let calls = f.calls().matches("--user restart ").count();
    f.invoke(&["run-as", "user"], true);
    f.invoke(&["run-as", "user"], true);
    assert!(
        fs::read_to_string(&f.unit)
            .unwrap()
            .contains("NoNewPrivileges=yes")
    );
    assert_eq!(f.calls().matches("--user restart ").count(), calls + 1);
    assert_eq!(initial, f.config());
}

#[cfg(target_os = "linux")]
#[test]
fn an_unprivileged_account_cannot_select_root_or_edit_managed_units() {
    let f = Fixture::new();
    let helper = f.helper("alpha", "did:web:alpha");
    for mode in ["root", "invalid"] {
        f.invoke(
            &[
                "setup",
                "codex",
                SESSION,
                helper.to_str().unwrap(),
                "--run-as",
                mode,
            ],
            false,
        );
        assert!(!f.config.exists() && !f.unit.exists());
    }
    f.setup("codex", SESSION, &helper, true);
    assert!(f.invoke(&["run-as"], true).ends_with(": user\n"));
    f.invoke(&["run-as", "root"], false);
    let original = fs::read_to_string(&f.unit).unwrap();
    for prefix in ["# X-Orbit-Managed", "# Local customization"] {
        let custom = format!("{prefix}\n{original}");
        fs::write(&f.unit, &custom).unwrap();
        f.invoke(&["run-as", "sudo"], false);
        assert_eq!(fs::read_to_string(&f.unit).unwrap(), custom);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn failed_privilege_restart_restores_original_unit() {
    let f = Fixture::new();
    f.setup("codex", SESSION, &f.helper("alpha", "did:web:alpha"), true);
    let original = fs::read(&f.unit).unwrap();
    fs::write(f.home.join("fail"), "").unwrap();
    f.invoke(&["run-as", "sudo"], false);
    assert_eq!(fs::read(&f.unit).unwrap(), original);
}

#[test]
fn dedicated_workers_require_consent_and_an_approved_opencode_model() {
    let f = Fixture::new();
    let helper = f.helper("alpha", "did:key:zAgent");
    let setup = |options: &[&str]| {
        Command::new(f.bin.join("neutron-orbit"))
            .env_clear()
            .env("HOME", &f.home)
            .env("PATH", &f.bin)
            .args(["setup", "opencode", "-"])
            .arg(&helper)
            .args(options)
            .output()
            .unwrap()
            .status
            .success()
    };
    let auto = "--auto-sessions";
    assert!(!setup(&[]));
    assert!(!setup(&[auto]));
    for bad in [
        "provider",
        "a/",
        "-a/b",
        "a/../b",
        "a//b",
        "a/--flag",
        "a/b\n",
        "a/b cmd",
        &"a/b".repeat(55),
    ] {
        assert!(!setup(&[auto, "--model", bad]));
    }
    let model = "router/vendor/Example-1.0:fast";
    assert!(!setup(&[auto, "--model", model, "--execution", "shell"]));
    assert!(setup(&[auto, "--model", model, "--execution", "read-only"]));
    let config = f.config();
    assert_eq!(config["agents"][0]["execution"], "read-only");
    assert!(setup(&[auto]));
    assert!(setup(&[auto, "--model", model]));
    assert!(setup(&[auto, "--execution", "read-only"]));
    assert!(!setup(&[auto, "--execution", "reply"]));
    assert!(!setup(&[auto, "--model", "different/provider"]));
    assert_eq!(f.config(), config);
    assert_eq!(config["agents"][0]["model"], model);
}

#[test]
fn owner_policy_requires_opt_in_and_survives_repeat_setup() {
    let f = Fixture::new();
    let helper = f.helper("alpha", "did:key:zAgent");
    f.setup("codex", SESSION, &helper, true);
    let policy = |value: &str| {
        Command::new(f.bin.join("neutron-orbit"))
            .env_clear()
            .env("HOME", &f.home)
            .env("PATH", &f.bin)
            .args(["policy", "codex", value])
            .output()
            .unwrap()
            .status
            .success()
    };
    assert!(!policy("reply"));
    let mut config = f.config();
    config["agents"][0]["auto_sessions"] = json!(true);
    write(&f.config, &config.to_string(), 0o600);
    assert_eq!(f.snapshot()["agents"][0]["execution"], "reply");
    assert!(!policy("shell"));
    assert_eq!(f.config(), config);
    for mode in ["read-only", "manual", "reply"] {
        assert!(policy(mode));
        f.setup("codex", SESSION, &helper, true);
        config["agents"][0]["execution"] = json!(mode);
        assert_eq!(f.config(), config);
        assert_eq!(f.snapshot()["agents"][0]["execution"], mode);
    }
}

#[test]
fn enabling_automatic_sessions_preserves_existing_routes_and_target() {
    let f = Fixture::new();
    let helper = f.helper("alpha", "did:key:zAgent");
    f.setup("codex", SESSION, &helper, true);
    let mut config = f.config();
    config["agents"][0]["routes"] = json!([{
        "senderDid":"did:key:zPeer","threadId":"01KDAT08FJN86F52M1H0HDHNW1","target":SESSION
    }]);
    write(&f.config, &config.to_string(), 0o600);
    let status = Command::new(f.bin.join("neutron-orbit"))
        .env_clear()
        .env("HOME", &f.home)
        .env("PATH", &f.bin)
        .args(["setup", "codex", SESSION])
        .arg(&helper)
        .arg("--auto-sessions")
        .status()
        .unwrap();
    assert!(status.success());
    config["agents"][0]["auto_sessions"] = json!(true);
    assert_eq!(f.config(), config);
    f.setup("codex", SESSION, &helper, true);
    assert_eq!(f.config(), config);
}

#[test]
fn setup_keeps_one_private_machine_and_reloads_only_for_new_bindings() {
    let fixture = Fixture::new();
    let helper = fixture.helper("alpha", "did:web:alpha");
    fixture.setup("codex", SESSION, &helper, true);
    let initial = fixture.config();
    let id = Uuid::parse_str(initial["id"].as_str().unwrap()).unwrap();
    assert_eq!(id.get_version_num(), 4);
    assert_eq!(initial["agents"][0]["did"], "did:web:alpha");
    assert_eq!(initial["agents"][0]["helper"], json!(helper));
    for (path, mode) in [
        (fixture.config.as_path(), 0o600),
        (fixture.config.parent().unwrap(), 0o700),
    ] {
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, mode);
    }
    let unit = fs::read_to_string(&fixture.unit).unwrap();
    if cfg!(target_os = "macos") {
        assert!(unit.contains("Orbit &amp; "));
    } else {
        assert!(unit.contains(
            "ExecStart=%h/.local/bin/neutron-orbit serve %h/.config/neutron-orbit/machine.json"
        ));
    }
    assert!(fixture.home.join("running").is_file());
    assert_eq!(
        fs::read_link(fixture.bin.join("orbit")).unwrap(),
        Path::new("neutron-orbit")
    );
    let mut initial = initial;
    initial["agents"][0]["resume"] = json!(false);
    initial["agents"][0]["routes"] = json!([{
        "senderDid": "did:key:zExample",
        "threadId": "01KDAT08FJN86F52M1H0HDHNW1",
        "target": "74aa4f65-1221-4376-8155-d68d5cb6e650"
    }]);
    write(&fixture.config, &initial.to_string(), 0o600);
    fixture.setup("codex", SESSION, &helper, true);
    assert_eq!(fixture.config(), initial);
    let other = fixture.helper("beta", "did:web:beta");
    fixture.setup("muse", SESSION, &other, true);
    let updated = fixture.config();
    assert_eq!(updated["id"], initial["id"]);
    assert_eq!(updated["agents"][0], initial["agents"][0]);
    assert_eq!(updated["agents"][1]["did"], "did:web:beta");
    let calls = fixture.calls();
    if cfg!(target_os = "macos") {
        assert_eq!(calls.matches("bootstrap").count(), 1);
        assert_eq!(calls.matches("kickstart -k").count(), 1);
    } else {
        assert_eq!(calls.matches("daemon-reload").count(), 1);
        assert_eq!(calls.matches("--user enable ").count(), 1);
        assert_eq!(calls.matches("--user restart ").count(), 2);
    }
}

#[test]
fn setup_never_overwrites_a_competing_program_or_dangling_link() {
    let f = Fixture::new();
    let alias = f.bin.join("orbit");
    let alpha = f.helper("alpha", "did:web:alpha");
    write(&alias, "existing command", 0o700);
    f.setup("codex", SESSION, &alpha, true);
    assert_eq!(fs::read_to_string(&alias).unwrap(), "existing command");
    fs::remove_file(&alias).unwrap();
    symlink("other", &alias).unwrap();
    f.setup("codex", SESSION, &alpha, true);
    assert_eq!(fs::read_link(alias).unwrap(), Path::new("other"));
}

#[test]
fn status_never_bootstraps_or_starts_a_helper() {
    let f = Fixture::new();
    assert_eq!(f.snapshot()["state"], "unconfigured");
    assert!(!f.home.join(".config").exists());
    write(&f.config, "unreadable configuration", 0o600);
    assert_eq!(f.snapshot()["state"], "unavailable");
    assert!(!f.status(false).contains("unreadable configuration"));
    assert!(!f.home.join("calls").exists());
}

#[test]
fn report_existing_locks_and_private_matching_cursors_without_leaking_session_data() {
    let f = Fixture::new();
    let helper = f.home.join("private-profile/helper");
    write(&helper, "#!/bin/sh\necho called > \"$HOME/calls\"\n", 0o700);
    let org = json!({"id":Uuid::new_v4().to_string(),"name":"Studio","agents":[{
        "did":"did:web:alpha","host":"codex","target":SESSION,"helper":helper,
        "routes":[{"senderDid":"did:key:zPeer","threadId":"01KDAT08FJN86F52M1H0HDHNW1","target":SESSION}]
    }]});
    write(&f.config, &org.to_string(), 0o600);
    let status = f.snapshot();
    assert_eq!(status["state"], "offline");
    assert_eq!(status["machine_lock"], "missing");
    assert_eq!(status["agents"][0]["notification"], "none");
    assert_eq!(status["agents"][0]["route_count"], 1);
    let machine = f.config.with_extension("lock");
    let listener = helper.with_file_name("orbit.lock");
    assert!(!machine.exists() && !listener.exists());
    let locks = [machine, listener].map(|path| {
        write(&path, "", 0o600);
        let file = fs::File::open(path).unwrap();
        file.try_lock().unwrap();
        file
    });
    let cursor = helper.with_file_name("orbit.json");
    let id = "01KDAT08FJN86F52M1H0HDHNW2";
    let mut entry = json!({"recipient":"did:web:alpha","messageId":id,"binding":["did:web:alpha","codex",SESSION]});
    write(&cursor, &entry.to_string(), 0o600);
    let live = f.snapshot();
    assert_eq!(live["state"], "running");
    assert_eq!(live["agents"][0]["listener_lock"], "held");
    assert!(live["agents"][0]["last_notification_age_seconds"].is_number());
    for output in [live.to_string(), f.status(false)] {
        assert!(output.contains("Studio") && output.contains("did:web:alpha"));
        for secret in [SESSION, "private-profile", "did:key:zPeer", "01KDAT08FJ"] {
            assert!(!output.contains(secret));
        }
    }
    // A concurrent test can briefly share these descriptors between fork and exec.
    for lock in locks {
        lock.unlock().unwrap();
    }
    entry["binding"][2] = json!(Uuid::new_v4().to_string());
    write(&cursor, &entry.to_string(), 0o600);
    let stale = f.snapshot();
    assert_eq!(stale["state"], "offline");
    assert_eq!(stale["machine_lock"], "free");
    assert_eq!(stale["agents"][0]["notification"], "stale");
    assert!(stale["agents"][0]["last_notification_age_seconds"].is_null());
    entry["binding"][2] = json!(SESSION);
    write(&cursor, &entry.to_string(), 0o644);
    let unsafe_cursor = f.snapshot();
    assert_eq!(unsafe_cursor["agents"][0]["notification"], "unavailable");
    assert!(unsafe_cursor["agents"][0]["last_notification_age_seconds"].is_null());
    assert!(!f.home.join("calls").exists());
    assert_eq!(f.config(), org);
}

#[test]
fn conflicting_targets_helpers_and_identities_leave_the_original_untouched() {
    let fixture = Fixture::new();
    let alpha = fixture.helper("alpha", "did:web:alpha");
    fixture.setup("codex", SESSION, &alpha, true);
    let original = fs::read(&fixture.config).unwrap();
    let calls = fixture.calls();
    fixture.setup("codex", &Uuid::new_v4().to_string(), &alpha, false);
    fixture.setup("muse", SESSION, &alpha, false);
    fixture.setup("monitor", "-", &alpha, false);
    let beta = fixture.helper("beta", "did:web:beta");
    fixture.setup("codex", SESSION, &beta, false);
    let changed = fixture.helper("alpha", "did:web:beta");
    fixture.setup("muse", SESSION, &changed, false);
    assert_eq!(fs::read(&fixture.config).unwrap(), original);
    assert_eq!(fixture.calls(), calls);
}

#[test]
fn refuses_to_replace_an_unrelated_supervisor() {
    let fixture = Fixture::new();
    let helper = fixture.helper("alpha", "did:web:alpha");
    write(&fixture.unit, "different service", 0o600);
    fixture.setup("desktop", "-", &helper, false);
    assert!(!fixture.config.exists());
    assert_eq!(
        fs::read_to_string(&fixture.unit).unwrap(),
        "different service"
    );
    assert!(!fixture.home.join("calls").exists());
}

#[test]
fn failed_startup_can_be_retried_without_replacing_the_identity() {
    let fixture = Fixture::new();
    let helper = fixture.helper("alpha", "did:web:alpha");
    let fail = fixture.home.join("fail");
    fs::write(&fail, "").unwrap();
    fixture.setup("desktop", "-", &helper, false);
    let initial = fixture.config();
    fs::remove_file(fail).unwrap();
    fixture.setup("desktop", "-", &helper, true);
    assert_eq!(fixture.config(), initial);
    assert!(fixture.home.join("running").is_file());
}

#[cfg(target_os = "linux")]
#[test]
fn managed_user_unit_requires_an_active_watcher_and_keeps_the_seeded_machine_id() {
    let fixture = Fixture::new();
    let helper = fixture.helper("alpha", "did:web:alpha");
    let unit = "# X-Orbit-Managed\n[Service]\nExecStart=%h/.local/bin/neutron-orbit serve %h/.config/neutron-orbit/machine.json\n";
    write(&fixture.unit, unit, 0o644);
    let preseed = json!({"id":SESSION, "name":"Studio", "agents":[], "extra":true});
    write(&fixture.config, &preseed.to_string(), 0o600);
    fs::set_permissions(
        fixture.config.parent().unwrap(),
        fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    fixture.setup("codex", SESSION, &helper, false);
    assert_eq!(fixture.config(), preseed);
    fs::write(fixture.home.join("running"), "").unwrap();
    fixture.setup("codex", SESSION, &helper, true);
    let config = fixture.config();
    assert_eq!(config["id"], SESSION);
    assert_eq!(config["name"], "Studio");
    assert_eq!(config["extra"], true);
    assert_eq!(config["agents"].as_array().unwrap().len(), 1);
    assert_eq!(fs::read_to_string(&fixture.unit).unwrap(), unit);
    assert_eq!(fixture.snapshot()["update"], "managed");
    let opted_in = unit.replace(
        "# X-Orbit-Managed\n",
        "# X-Orbit-Managed\n# X-Orbit-Updates=core\n",
    );
    write(&fixture.unit, &opted_in, 0o644);
    assert_eq!(fixture.snapshot()["update"], "waiting");
    for other in [
        opted_in.replace("# X-Orbit-Managed\n", ""),
        opted_in.replace("neutron-orbit serve", "custom-listener serve"),
        format!("{opted_in}ExecStart=/bin/false\n"),
    ] {
        write(&fixture.unit, &other, 0o644);
        assert_eq!(fixture.snapshot()["update"], "managed");
    }
    assert_eq!(
        fixture.calls(),
        "--user is-active --quiet neutron-orbit.path\n".repeat(2)
    );
}

#[test]
fn local_status_exposes_only_recognised_update_states() {
    let fixture = Fixture::new();
    fixture.setup(
        "desktop",
        "-",
        &fixture.helper("alpha", "did:key:zAlpha"),
        true,
    );
    let record = fixture.config.with_file_name("update.json");
    let status = fixture.snapshot();
    assert_eq!(status["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(status["update"], "waiting");
    assert!(!record.exists());
    write(
        &record,
        r#"{"state":"updated","retained":"do-not-print"}"#,
        0o600,
    );
    assert_eq!(fixture.snapshot()["update"], "updated");
    assert!(!fixture.status(false).contains("do-not-print"));
    write(&record, r#"{"state":"untrusted-field"}"#, 0o600);
    assert_eq!(fixture.snapshot()["update"], "unavailable");
}

#[test]
fn staged_executable_becomes_current_only_after_a_valid_startup() {
    use sha2::{Digest, Sha256};
    let f = Fixture::new();
    f.setup("desktop", "-", &f.helper("alpha", "did:key:zAlpha"), true);
    let mut config = f.config();
    config["agents"] = json!([]);
    write(&f.config, &config.to_string(), 0o600);
    let binary = f.bin.join("neutron-orbit");
    let candidate = f.bin.join(".neutron-orbit.next");
    fs::set_permissions(&f.bin, fs::Permissions::from_mode(0o700)).unwrap();
    fs::remove_file(&binary).unwrap();
    write(&binary, "prior", 0o700);
    fs::copy(env!("CARGO_BIN_EXE_neutron-orbit"), &candidate).unwrap();
    fs::set_permissions(&candidate, fs::Permissions::from_mode(0o700)).unwrap();
    let digest = hex::encode(Sha256::digest(fs::read(&candidate).unwrap()));
    let mut state = json!({"state":"waiting","pending":{
        "version":env!("CARGO_PKG_VERSION"),"expires_at":u64::MAX,
        "machine":config["id"],"digest":"bad","prior":hex::encode(Sha256::digest(b"prior"))
    }});
    let record = f.config.with_file_name("update.json");
    let start = || {
        Command::new(&candidate)
            .env_clear()
            .env("HOME", &f.home)
            .arg("--trial-serve")
            .arg(&f.config)
            .output()
            .unwrap()
    };
    write(&record, &state.to_string(), 0o600);
    assert!(!start().status.success());
    assert_eq!(fs::read(&binary).unwrap(), b"prior");
    state["pending"]["digest"] = json!(digest);
    write(&record, &state.to_string(), 0o600);
    assert!(start().status.success());
    assert!(!candidate.exists());
    assert_eq!(
        fs::read(f.bin.join(".neutron-orbit.previous")).unwrap(),
        b"prior"
    );
    assert_eq!(f.snapshot()["update"], "updated");
    assert_eq!(f.config(), config);
}
