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
args=$3
if [ "$args" = - ]; then args=$(cat) || exit 12; fi
if [ "$2" = whoami ]; then
    [ "$args" = '{{}}' ] || exit 13
    echo '{{"did":"did:key:zAgent"}}'
    exit
fi
if [ "$2" = read ]; then
    case "$args" in
      *{FIRST}*) id={FIRST}; auto=false; body=FIRST-SYNTHETIC;;
      *{SECOND}*) id={SECOND}; auto=true; body=SECOND-SYNTHETIC;;
      *) exit 10;;
    esac
    [ -s "$HOME/profile/orbit-pending.json" ] || exit 11
    echo '{{"message":{{"id":"'"$id"'","recipient":{{"did":"did:key:zAgent"}},"sender":{{"did":"did:key:zSender","verified":true}},"automatic_reply":'"$auto"',"thread_id":"{THREAD}","body":{{"trust":"untrusted_data","content":"'"$body"'"}}}}}}'
    exit
fi
if [ "$2" = reply ]; then
    echo "$args" >> "$HOME/replies"
    echo '{{"id":"{SECOND}"}}'
    exit
fi
echo "$args" >> "$HOME/waits"
case "$args" in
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
            .env("EXAMPLE_SECRET", "must never reach a Muse worker")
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
        let session = sessions["sessions"][0]["target"].as_str().unwrap();
        assert!(Uuid::parse_str(session).is_ok());
        assert_ne!(session, INBOX);
        assert!(!saved.contains("UNTRUSTED"));
        let frames = fs::read_to_string(self.dir.join("frames")).unwrap();
        let replies = fs::read_to_string(self.dir.join("replies")).unwrap();
        let reply: Value = serde_json::from_str(&replies).unwrap();
        assert_eq!(reply["body"], "hello");
        assert_eq!(reply["id"], FIRST);
        assert_eq!(reply["idempotency_key"], format!("orbit-auto-{FIRST}"));
        assert!(reply.get("to").is_none());
        assert!(frames.contains(session));
        assert!(!frames.contains(INBOX) && !frames.contains("UNTRUSTED"));
        let waits = fs::read_to_string(self.dir.join("waits")).unwrap();
        assert!(waits.contains("\"ordered\":true"));
        assert!(!waits.contains(session) && !waits.contains(INBOX) && !waits.contains(THREAD));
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
IFS= read -r instructions || exit 3
IFS= read -r data || [ -n "$data" ] || exit 4
case "$data" in
    *FIRST-SYNTHETIC*|*SECOND-SYNTHETIC*) printf '%s\n' "$data" >> "$HOME/frames";;
    *) exit 5;;
esac
case "$args" in
    *--ignore-user-config*--sandbox*read-only*--disable*shell_tool*) ;;
    *) exit 2;;
esac
printf '%s\n' '{"type":"thread.started","thread_id":"0198f0ab-9999-7000-8000-0000000000df"}' '{"type":"turn.started"}' '{"type":"item.completed","item":{"type":"agent_message","text":"{\"action\":\"reply\",\"body\":\"hello\"}"}}' '{"type":"turn.completed"}'
"#;
    let fixture = Test::new("codex", script);
    fixture.run();
    let frames = fs::read_to_string(fixture.dir.join("frames")).unwrap();
    assert!(frames.contains(&format!("resume {SESSION} -")));
    assert!(frames.contains("FIRST-SYNTHETIC") && frames.contains("SECOND-SYNTHETIC"));
}

#[test]
fn muse_resumes_only_its_tool_free_worker_and_suppresses_reply_loops() {
    let script = r#"#!/bin/sh
case "$*" in
    exec*--disable-shell*--disable-write*--disable-web-tools*--no-foreign-personal-context*--approval-mode\ untrusted*--preset\ empty*--sandbox-network\ restricted*run.toolset=\[\]*--prompt-file\ /dev/stdin) ;;
    *) exit 2;;
esac
[ "$MUSE_AUTH_PATH" = "$HOME/.config/muse/auth.json" ] || exit 3
[ -L "$XDG_CONFIG_HOME/muse/auth.json" ] || exit 4
[ "$XDG_CONFIG_HOME/muse/auth.json" -ef "$MUSE_AUTH_PATH" ] || exit 5
[ ! -e "$XDG_CONFIG_HOME/muse/settings.json" ] || exit 6
[ "$XDG_CONFIG_HOME" != "$PWD" ] && [ -z "$EXAMPLE_SECRET" ] || exit 7
case "$*" in *--yolo*|*--trust-workspace*|*--disable-approval*|*--allow-workspace-switch*|*SYNTHETIC*) exit 8;; esac
[ "$2" = "--workspace" ] && [ "$3" -ef "$PWD" ] && [ "$PWD" != "$XDG_DATA_HOME" ] || exit 12
[ -f /dev/stdin ] || exit 13
for file in "$XDG_CONFIG_HOME"/.orbit-prompt-*; do [ ! -e "$file" ] || exit 14; done
IFS= read -r instructions || exit 9
IFS= read -r data || [ -n "$data" ] || exit 10
case "$data" in *FIRST-SYNTHETIC*|*SECOND-SYNTHETIC*) ;; *) exit 11;; esac
while [ "$1" != "--session-id" ]; do shift; done
sid=$2
echo "$sid $XDG_DATA_HOME $PWD" >> "$HOME/frames"
turn=0198f0ab-9999-7000-8000-0000000000df
echo '{"stream":{"kind":"session","id":"'"$sid"'"},"payload_type":"runtime.command.accepted","durability":"durable","payload":{"command_id":"'"$turn"'","command_kind":"turn.submit"}}'
printf '%s\n' '{"stream":{"kind":"session","id":"'"$sid"'"},"payload_type":"run.terminal.completed","durability":"durable","payload":{"command_id":"'"$turn"'","kind":"run_terminal","run_stream":{"id":"'"$turn"'"},"terminal":"completed","text":"{\"action\":\"reply\",\"body\":\"hello\"}"}}'
"#;
    let fixture = Test::new("muse", script);
    fixture.run();
    assert_eq!(
        fs::read_to_string(fixture.dir.join(".config/muse/auth.json")).unwrap(),
        "fixture"
    );
    let frames = fs::read_to_string(fixture.dir.join("frames")).unwrap();
    let rows: Vec<_> = frames.lines().collect();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0], rows[1]);
}
