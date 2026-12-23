use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use uuid::Uuid;

const INBOX: &str = "39d74411-b5ca-418f-beed-7b340cb774e5";
const SESSION: &str = "0198f0ab-9999-7000-8000-0000000000df";
const THREAD: &str = "01KDAT08FJN86F52M1H0HDHNW1";
const FIRST: &str = "01KDAT08FJN86F52M1H0HDHNW2";
const SECOND: &str = "01KDAT08FJN86F52M1H0HDHNW3";

fn file(path: &Path, text: &str, mode: u32) {
    fs::write(path, text).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

struct Test {
    dir: PathBuf,
    config: PathBuf,
    helper: PathBuf,
}

impl Test {
    fn new(host: &str, script: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("orbit-{}", Uuid::new_v4()));
        let config = dir.join(".config/neutron-orbit/machine.json");
        let helper = dir.join("profile/helper");
        for parent in [&config, &helper] {
            fs::DirBuilder::new()
                .mode(0o700)
                .recursive(true)
                .create(parent.parent().unwrap())
                .unwrap();
        }
        let agent = json!({"host":host,"did":"did:key:zAgent","helper":helper,"target":INBOX,"auto_sessions":true});
        let data = json!({"name":"Studio","id":Uuid::new_v4().to_string(),"agents":[agent]});
        file(&config, &data.to_string(), 0o600);
        if host == "muse" {
            fs::create_dir(dir.join(".config/muse")).unwrap();
            file(&dir.join(".config/muse/auth.json"), "fixture", 0o600);
        }
        let fake = format!(
            r#"#!/bin/sh
if [ "$2" = whoami ]; then echo '{{"did":"did:key:zAgent"}}'; exit; fi
echo "$3" >> "$HOME/waits"
case "$3" in
  *{SECOND}*) echo '{{"recipient":"did:key:zAgent","messageId":null,"threadId":null,"senderDid":null}}';exit;;
  *{FIRST}*) id={SECOND};;
  *) id={FIRST};;
esac
echo '{{"recipient":"did:key:zAgent","threadId":"{THREAD}","senderDid":"did:key:zSender","messageId":"'"$id"'","session":"{INBOX}","body":"UNTRUSTED"}}'
"#
        );
        file(&helper, &fake, 0o700);
        file(&dir.join(host), script, 0o700);
        Self {
            dir,
            config,
            helper,
        }
    }

    fn launch(&self) -> Child {
        Command::new(env!("CARGO_BIN_EXE_neutron-orbit"))
            .env_clear()
            .env("HOME", &self.dir)
            .env("PATH", &self.dir)
            .arg("serve")
            .arg(&self.config)
            .stdout(Stdio::null())
            .spawn()
            .unwrap()
    }

    fn run(&self) {
        let mut child = self.launch();
        let cursor = self.helper.with_file_name("orbit.json");
        let deadline = Instant::now() + Duration::from_secs(12);
        let accepted = loop {
            let reached = fs::read_to_string(&cursor).is_ok_and(|s| s.contains(SECOND));
            if reached || Instant::now() >= deadline {
                break reached;
            }
            std::thread::sleep(Duration::from_millis(40));
        };
        let _ = child.kill();
        child.wait().unwrap();
        assert!(accepted, "worker never accepted the second message");
        let saved = fs::read_to_string(self.helper.with_file_name("orbit-sessions.json")).unwrap();
        let sessions: Value = serde_json::from_str(&saved).unwrap();
        assert_eq!(sessions["sessions"].as_array().unwrap().len(), 1);
        assert_eq!(sessions["sessions"][0]["target"], SESSION);
        assert!(!saved.contains("UNTRUSTED"));
        let frames = fs::read_to_string(self.dir.join("frames")).unwrap();
        assert!(
            frames.contains("NEUTRON_ORBIT_RESTRICTED") && frames.contains("NEUTRON_ORBIT_DID")
        );
        assert!(frames.contains(SESSION) && frames.contains(FIRST) && frames.contains(SECOND));
        assert!(!frames.contains(INBOX) && !frames.contains("UNTRUSTED"));
        let waits = fs::read_to_string(self.dir.join("waits")).unwrap();
        assert!(waits.contains("\"ordered\":true"));
        assert!(!waits.contains(SESSION) && !waits.contains(INBOX) && !waits.contains(THREAD));
    }
}

impl Drop for Test {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn codex_starts_a_private_worker_and_resumes_only_that_worker() {
    let script = r#"#!/bin/sh
args=$*
printf '%s\n' "$args" >> "$HOME/frames"
IFS= read -r prompt || test -n "$prompt" || exit 3
case "$prompt" in
    *UNTRUSTED*) exit 4;;
    "Read NeutronID message "*) printf '%s\n' "$prompt" >> "$HOME/frames";;
    *) exit 5;;
esac
case "$args" in
    *--ignore-user-config*--sandbox*read-only*--disable*shell_tool*) ;;
    *) exit 2;;
esac
printf '%s\n' '{"type":"thread.started","thread_id":"0198f0ab-9999-7000-8000-0000000000df"}' '{"type":"turn.started"}' '{"type":"turn.completed"}'
"#;
    let fixture = Test::new("codex", script);
    fixture.run();
    let frames = fs::read_to_string(fixture.dir.join("frames")).unwrap();
    assert!(frames.contains(&format!("resume {SESSION} -")));
}

#[test]
fn muse_waits_for_the_host_then_resumes_without_history() {
    let script = r#"#!/bin/sh
case "$*" in *--disable-shell*--disable-write*) ;; *) exit 2;; esac
[ "$MUSE_AUTH_PATH" = "$HOME/.config/muse/auth.json" ] || exit 3
[ -L "$XDG_CONFIG_HOME/muse/auth.json" ] || exit 4
[ "$XDG_CONFIG_HOME/muse/auth.json" -ef "$MUSE_AUTH_PATH" ] || exit 5
[ ! -e "$XDG_CONFIG_HOME/muse/settings.json" ] || exit 6
[ "$XDG_CONFIG_HOME" != "$PWD" ] || exit 7
while IFS= read -r frame; do
    printf '%s\n' "$frame" >> "$HOME/frames"
    case "$frame" in
      *'"method":"initialize"'*)
        case "$frame" in
          *'"requestedCapabilities":["sessionMcp"]'*) ;;
          *) exit 8;;
        esac
        echo '{"id":1,"result":{"sessionDurability":"durable","grantedCapabilities":["sessionMcp"]}}';;
      *'"method":"session/'*) echo '{"id":2,"result":{"session":{"status":"idle","approvalMode":{"mode":"promptUnmatched"},"sessionId":"0198f0ab-9999-7000-8000-0000000000df"}}}';;
      *'"method":"turn/start"'*)
        turn=${frame#*\"commandId\":\"}
        turn=${turn%%\"*}
        echo '{"id":3,"result":{"commandId":"'"$turn"'","status":"accepted","turnId":"'"$turn"'","disposition":"started"}}'
        echo '{"method":"turn/completed","params":{"sessionId":"0198f0ab-9999-7000-8000-0000000000df","turnId":"'"$turn"'","terminal":"completed"}}'
        exit;;
    esac
done
"#;
    let fixture = Test::new("muse", script);
    fixture.run();
    assert_eq!(
        fs::read_to_string(fixture.dir.join(".config/muse/auth.json")).unwrap(),
        "fixture"
    );
    let frames = fs::read_to_string(fixture.dir.join("frames")).unwrap();
    assert!(frames.contains("session/resume") && frames.contains("\"excludeItems\":true"));
}
