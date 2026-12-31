use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use uuid::Uuid;

#[path = "workers/claude.rs"]
mod claude;
#[path = "workers/codex.rs"]
mod codex;
#[path = "workers/native_codex.rs"]
mod native_codex;
#[path = "workers/openbot.rs"]
mod openbot;
#[path = "workers/parts.rs"]
mod parts;
#[path = "workers/peg.rs"]
mod peg;
#[path = "workers/recovery.rs"]
mod recovery;
#[path = "workers/task_origin.rs"]
mod task_origin;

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
    fn usage(&self, host: &str) -> Vec<Value> {
        use sha2::{Digest, Sha256};
        let id = hex::encode(Sha256::digest("did:key:zAgent"));
        let path = self
            .dir
            .join(".local/share/neutron-orbit/workers")
            .join(host)
            .join(id)
            .join("usage.jsonl");
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        let contents = fs::read_to_string(path).unwrap();
        for secret in ["UNTRUSTED", "SYNTHETIC", "hello", "body", "PRIVATE"] {
            assert!(!contents.contains(secret));
        }
        contents
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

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
        let target = if matches!(host, "muse" | "codex") {
            INBOX
        } else {
            "-"
        };
        let mut agent = json!({"host":host,"did":"did:key:zAgent","helper":helper,"target":target,"auto_sessions":true});
        if host == "opencode" {
            agent["model"] = json!("provider/approved");
        }
        let data = json!({"name":"Studio","id":Uuid::new_v4().to_string(),"agents":[agent]});
        file(&config, &data.to_string(), 0o600);
        let source = match host {
            "muse" => Some(".config/muse"),
            "grok" => Some(".grok"),
            "opencode" => Some(".local/share/opencode"),
            _ => None,
        };
        if let Some(source) = source {
            let folder = dir.join(source);
            fs::create_dir_all(&folder).unwrap();
            file(&folder.join("auth.json"), "fixture", 0o600);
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
if [ "$2" = catalog ]; then
    [ "$args" = '{{"category":"tools"}}' ] || exit 14
    echo '{{"did":"did:key:zAgent","tools":[{{"name":"whoami","inputSchema":{{"type":"object"}}}},{{"name":"first_tool","inputSchema":{{"type":"object"}}}}]}}'
    exit
fi
if [ "$2" = read ]; then
    echo "$args" >> "$HOME/reads"
    case "$args" in
      *{FIRST}*) id={FIRST}; auto=false; body=FIRST-SYNTHETIC;;
      *{SECOND}*) id={SECOND}; auto=false; body=SECOND-SYNTHETIC;;
      *) exit 10;;
    esac
    [ -s "$HOME/profile/orbit-pending.json" ] || exit 11
    echo '{{"message":{{"id":"'"$id"'","recipient":{{"did":"did:key:zAgent"}},"sender":{{"did":"did:key:zSender","verified":true}},"automatic_reply":'"$auto"',"thread_id":"{THREAD}","body":{{"trust":"untrusted_data","content":"'"$body"'"}}}}}}'
    exit
fi
if [ "$2" = ack ]; then
    echo "$args" >> "$HOME/acks"
    case "$args" in *{FIRST}*) id={FIRST};; *) id={SECOND};; esac
    echo '{{"id":"'"$id"'","state":"acked"}}'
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
task=false
if [ -f "$HOME/task-reply" ]; then task=true; fi
echo '{{"recipient":"did:key:zAgent","threadId":"{THREAD}","senderDid":"did:key:zSender","messageId":"'"$id"'","session":"{INBOX}","taskReply":'"$task"',"body":"UNTRUSTED"}}'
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
            .env("USER", "orbit-fixture")
            .env("LOGNAME", "different-login")
            .env("EXAMPLE_SECRET", "must never reach a Muse worker")
            .env("PATH", &self.dir)
            .arg("serve")
            .arg(&self.config)
            .stdout(Stdio::null())
            .spawn()
            .unwrap()
    }

    fn wait_for_turns(&self) {
        self.wait_for_turns_within(Duration::from_secs(12));
    }

    fn wait_for_turns_within(&self, budget: Duration) {
        let mut child = self.launch();
        let cursor = self.helper.with_file_name("orbit.json");
        let pending = self.helper.with_file_name("orbit-pending.json");
        let deadline = Instant::now() + budget;
        let accepted = loop {
            // The listener commits the cursor before saving the final worker status.
            // Inbox-only notifications never create a worker queue.
            let reached = fs::read_to_string(&cursor).is_ok_and(|s| s.contains(SECOND))
                && match fs::read(&pending) {
                    Ok(bytes) => serde_json::from_slice::<Value>(&bytes)
                        .is_ok_and(|state| state["events"] == json!([])),
                    Err(err) => err.kind() == std::io::ErrorKind::NotFound,
                };
            if reached || Instant::now() >= deadline {
                break reached;
            }
            std::thread::sleep(Duration::from_millis(40));
        };
        let _ = child.kill();
        child.wait().unwrap();
        assert!(
            accepted,
            "listener did not finish saving the second delivery"
        );
    }

    fn run(&self) {
        self.verify_turns("orbit-sessions.json");
    }

    fn delegated_fixture(host: &str, script: &str) -> Self {
        let test = Self::new(host, script);
        test.enable_delegation();
        test
    }

    fn enable_delegation(&self) {
        let helper = fs::read_to_string(&self.helper).unwrap().replace(
            r#"{"message":{"id":"#,r#"{"delegation":true,"delegation_id":"0123456789abcdef0123456789abcdef","message":{"id":"#);
        file(&self.helper, &helper, 0o700);
    }

    fn stop_after_deferral(&self) {
        let mut child = self.launch();
        let path = self.helper.with_file_name("orbit-pending.json");
        let deadline = Instant::now() + Duration::from_secs(8);
        let mut saved = loop {
            let queue: Value = fs::read_to_string(&path)
                .ok()
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default();
            if queue["events"][0]["resume"]["attempt"] == 1 || Instant::now() >= deadline {
                break queue;
            }
            std::thread::sleep(Duration::from_millis(40));
        };
        let _ = child.kill();
        child.wait().unwrap();
        assert_eq!(saved["events"][0]["resume"]["attempt"], 1);
        assert_eq!(saved["events"][0]["messageId"], FIRST);
        assert!(!saved.to_string().contains("SYNTHETIC"));
        assert!(
            !self
                .helper
                .with_file_name(format!("orbit-task-{FIRST}.json"))
                .exists()
        );
        assert!(!self.dir.join("acks").exists() && !self.dir.join("replies").exists());
        // Advance the persisted deadline in this isolated test profile.
        saved["events"][0]["resume"]["at"] = json!(0);
        file(&path, &saved.to_string(), 0o600);
    }

    fn delegated(host: &str, script: &str) {
        let pending = script.replace(r#"\"reply\",\"body\":\"hello\""#, r#"\"pending\""#);
        let test = Self::delegated_fixture(host, &pending);
        test.stop_after_deferral();
        if host == "grok" {
            let parent = test
                .dir
                .join(".local/share/neutron-orbit/workers/grok/0123456789abcdef0123456789abcdef");
            let workspace = fs::read_dir(parent)
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path();
            let native = workspace.join(".grok");
            fs::create_dir_all(&native).unwrap();
            file(
                &native.join("config.toml"),
                include_str!("../src/worker/grok-default.toml"),
                0o600,
            );
        }
        file(&test.dir.join("restart"), "", 0o600);
        file(
            &test.dir.join(host),
            &script.replace("reply", "complete"),
            0o700,
        );
        test.verify_turns("orbit-sessions-0123456789abcdef0123456789abcdef.json");
        let slips = test.usage(host);
        assert_eq!(slips.len(), 3);
        assert_eq!(slips[0]["outcome"], "pending");
        assert_eq!(slips[1]["outcome"], "complete");
        assert_eq!(slips[0]["session_id"], slips[1]["session_id"]);
        assert_ne!(slips[0]["id"], slips[1]["id"]);
        assert_eq!(
            slips[0]["delegation_id"],
            "0123456789abcdef0123456789abcdef"
        );
        assert_eq!(slips[0]["message_id"], FIRST);
        assert_eq!(slips[2]["message_id"], SECOND);
        assert_eq!(
            fs::read_to_string(test.dir.join("replies"))
                .unwrap()
                .lines()
                .count(),
            2
        );
        assert!(!test.helper.with_file_name("orbit-sessions.json").exists());
    }

    fn verify_turns(&self, map: &str) {
        self.wait_for_turns();
        let saved = fs::read_to_string(self.helper.with_file_name(map)).unwrap();
        let sessions: Value = serde_json::from_str(&saved).unwrap();
        assert_eq!(sessions["sessions"].as_array().unwrap().len(), 1);
        let session = sessions["sessions"][0]["target"].as_str().unwrap();
        assert!(Uuid::parse_str(session).is_ok() || session.starts_with("ses_"));
        assert_ne!(session, INBOX);
        assert!(!saved.contains("UNTRUSTED"));
        let frames = fs::read_to_string(self.dir.join("frames")).unwrap();
        let replies = fs::read_to_string(self.dir.join("replies")).unwrap();
        let reply: Value = serde_json::from_str(replies.lines().next().unwrap()).unwrap();
        assert_eq!(reply["body"], "hello");
        assert!(
            fs::read_to_string(self.dir.join("acks"))
                .unwrap()
                .contains(FIRST)
        );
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
fn task_results_stay_unread_even_if_the_origin_is_offline() {
    let script = r#"#!/bin/sh
echo "$*" >> "$HOME/frames"
case "$1" in
    queue) exit 1;;
    session-message) IFS= read -r notice; echo "$notice" >> "$HOME/frames"; echo '{"status":"accepted"}';;
    *) exit 2;;
esac
"#;
    for host in ["muse", "codex"] {
        let fixture = Test::new(host, script);
        file(&fixture.dir.join("task-reply"), "yes", 0o600);
        let saved = json!({"did":"did:key:zAgent","host":host,"threads":[
            {"senderDid":"did:key:zSender","threadId":THREAD,"target":SESSION}
        ]});
        file(
            &fixture.helper.with_file_name("orbit-threads.json"),
            &saved.to_string(),
            0o600,
        );
        fixture.wait_for_turns();
        let frames = fs::read_to_string(fixture.dir.join("frames")).unwrap();
        assert_eq!(frames.matches(SESSION).count(), 2);
        assert!(!frames.contains(INBOX));
        assert!(frames.contains(FIRST) && frames.contains(SECOND));
        assert!(!frames.contains("UNTRUSTED"));
        for name in ["reads", "acks", "replies"] {
            assert!(!fixture.dir.join(name).exists(), "{name}");
        }
    }
}

const CODEX: &str = r#"#!/bin/sh
[ "$1" != app-server ] || exit 2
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

#[test]
fn codex_starts_a_private_worker_and_resumes_only_that_worker() {
    let script = CODEX;
    let fixture = Test::new("codex", script);
    // Recent rollouts used to cause a second delivery to every active chat.
    let active = fixture.dir.join(".codex/sessions");
    fs::create_dir_all(&active).unwrap();
    for id in [INBOX.to_owned(), Uuid::new_v4().to_string()] {
        file(&active.join(format!("rollout-{id}.jsonl")), "", 0o600);
    }
    fixture.run();
    let frames = fs::read_to_string(fixture.dir.join("frames")).unwrap();
    assert!(!frames.contains("queue --thread"), "broadcast: {frames}");
    assert_eq!(frames.lines().filter(|l| l.starts_with("exec ")).count(), 2);
    assert!(frames.contains(&format!("resume {SESSION} -")));
    assert!(frames.contains("FIRST-SYNTHETIC") && frames.contains("SECOND-SYNTHETIC"));
    Test::delegated(
        "codex",
        &script.replace(
            "*--ignore-user-config*--sandbox*read-only*--disable*shell_tool*",
            "*--dangerously-bypass-approvals-and-sandbox*",
        ),
    );
}

#[test]
fn progress_is_scoped_and_failure_never_restarts_or_acknowledges_the_worker() {
    let script = r#"#!/bin/sh
[ "$1" != app-server ] || exit 2
echo turn >> "$HOME/frames"
printf '%s\n' '{"type":"thread.started","thread_id":"0198f0ab-9999-7000-8000-0000000000df"}' '{"type":"turn.started"}'
for n in 1 2 3 4 5 6 7 8 9 10; do
    [ ! -f "$HOME/notified" ] || break
    /bin/sleep 0.2
done
/bin/rm "$HOME/notified" || exit 4
printf '%s\n' '{"type":"item.completed","item":{"type":"agent_message","text":"{\"action\":\"reply\",\"body\":\"finished\"}"}}' '{"type":"turn.completed"}'
"#;
    let test = Test::delegated_fixture("codex", &script.replace("reply", "complete"));
    let helper = fs::read_to_string(&test.helper)
        .unwrap()
        .replace(
            r#""message":{"id":"#,
            r#""message":{"orbit_progress":true,"id":"#,
        )
        .replace(
            r#"echo "$args" >> "$HOME/replies""#,
            r#"
    echo "$args" >> "$HOME/replies"
    case "$args" in
      *orbit-progress-*) : > "$HOME/notified"; case "$args" in *FIRST_ID*) exit 12;; esac;;
    esac"#,
        )
        .replace("FIRST_ID", FIRST);
    file(&test.helper, &helper, 0o700);
    test.wait_for_turns();
    let lines = |name| fs::read_to_string(test.dir.join(name)).unwrap();
    assert_eq!(lines("frames").lines().count(), 2);
    let replies: Vec<Value> = lines("replies")
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(replies.len(), 4);
    assert_eq!(lines("acks").lines().count(), 2);
    for (id, pair) in [FIRST, SECOND].into_iter().zip(replies.as_chunks::<2>().0) {
        assert_eq!(pair[0]["id"], id);
        assert_eq!(pair[0]["kind"], "notification");
        assert_eq!(pair[0]["idempotency_key"], format!("orbit-progress-{id}-0"));
        assert!(!pair[0].to_string().contains("SYNTHETIC"));
        assert_eq!(pair[1]["idempotency_key"], format!("orbit-auto-{id}"));
        assert_eq!(pair[1]["body"], "finished");
    }
}

const MUSE: &str = r#"#!/bin/sh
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
echo '{"stream":{"kind":"session","id":"'"$sid"'"},"id":"PRIVATE","payload":{"event":{"kind":"model_completed","usage":{"input_tokens":31,"cached_tokens":11,"output_tokens":4,"reasoning_tokens":2},"model":"test-model"}}}'
printf '%s\n' '{"stream":{"kind":"session","id":"'"$sid"'"},"payload_type":"run.terminal.completed","durability":"durable","payload":{"command_id":"'"$turn"'","kind":"run_terminal","run_stream":{"id":"'"$turn"'"},"terminal":"completed","text":"{\"action\":\"reply\",\"body\":\"hello\"}"}}'
"#;

#[test]
fn muse_resumes_only_its_tool_free_worker() {
    let script = MUSE;
    let fixture = Test::new("muse", script);
    fixture.run();
    let rows = fixture.usage("muse");
    assert_eq!(rows.len(), 2);
    let call = rows[0]["calls"]
        .as_object()
        .unwrap()
        .values()
        .next()
        .unwrap();
    assert_eq!(call["input_tokens"], 31);
    assert_eq!(call["cache_read"], 11);
    assert_eq!(call["reasoning"], 2);
    assert_eq!(call["output_tokens"], 4);
    assert_eq!(call["model"], "test-model");
    assert_eq!(
        fs::read_to_string(fixture.dir.join(".config/muse/auth.json")).unwrap(),
        "fixture"
    );
    let frames = fs::read_to_string(fixture.dir.join("frames")).unwrap();
    let rows: Vec<_> = frames.lines().collect();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0], rows[1]);
    let (_, events) = script.split_once("while [").unwrap();
    Test::delegated(
        "muse",
        &format!(
            r#"#!/bin/sh
case "$*" in *--disable-shell*|*--disable-write*|*toolset*) exit 1;; *--yolo*) ;; *) exit 2;; esac
IFS= read -r instructions || exit 3
case "$instructions" in *"authorised this peer"*) ;; *) exit 4;; esac
while [{events}"#
        ),
    );
}

#[test]
fn automatic_muse_delivery_never_lists_or_wakes_sibling_sessions() {
    let script = format!(
        "#!/bin/sh\necho \"$*\" >> \"$HOME/argv\"\n{}",
        MUSE.strip_prefix("#!/bin/sh\n").unwrap()
    );
    let fixture = Test::new("muse", &script);
    fixture.run();
    let argv = fs::read_to_string(fixture.dir.join("argv")).unwrap();
    assert!(
        !argv.lines().any(|line| line.starts_with("sessions")),
        "sibling sessions were listed: {argv}"
    );
    assert!(
        !argv.contains("session-message"),
        "a doorbell reached an interactive session: {argv}"
    );
    let frames = fs::read_to_string(fixture.dir.join("frames")).unwrap();
    assert_eq!(frames.lines().count(), 2);
}

const NATIVE: &str = r#"#!/bin/sh
root=${0%/*}
if [ "$1" = --print ] && [ "$(/usr/bin/uname -s)" = Darwin ]; then
    [ "$USER" = orbit-fixture ] && [ -z "$LOGNAME" ] || exit 16
fi
if [ "$1" = --version ]; then
    [ "$HOME" -ef "$PWD" ] && [ -z "$EXAMPLE_SECRET" ] || exit 14
    echo 1.17.18
    exit
fi
[ -z "$EXAMPLE_SECRET" ] || exit 1
case "$*" in *SYNTHETIC*|*--continue*|*--auto\ *|*--always-approve*) exit 2;; esac
if [ "$1" = --print ]; then
    [ -p /dev/stdin ] || exit 3
else
    [ -f /dev/stdin ] && IFS= read -r instructions || exit 3
fi
IFS= read -r data || [ -n "$data" ] || exit 4
case "$data" in *FIRST-SYNTHETIC*) first=1;; *SECOND-SYNTHETIC*) first=0;; *) exit 5;; esac
case "$*" in
    --print*--safe-mode*--restricted*--strict-mcp-config*'--tools  --permission-mode dontAsk'*stream-json*)
        [ "$HOME" = "$root" ] || exit 6;;
    --single*--no-memory*--no-subagents*--tools*read_file*--disallowed-tools*read_file,search_tool,use_tool,Agent*streaming-messages-json*)
        [ "$HOME" -ef "$PWD" ] && [ "$GROK_AUTH_PATH" = "$root/.grok/auth.json" ] || exit 7;;
    run*--pure*--format\ json*--agent\ orbit*--model\ provider/approved*)
        [ "$HOME" -ef "$PWD" ] && [ "$OPENCODE_DB" = "$HOME/session.db" ] || exit 8
        case "$OPENCODE_CONFIG_CONTENT" in *'"permission":{"*":"deny"}'*'"share":"disabled"'*) ;; *) exit 9;; esac
        sid=ses_0123456789abcdefghijklmnop
        case "$first:$*" in 1:*--title*) ;; 0:*--session\ "$sid") ;; *) exit 10;; esac
        echo "$sid $PWD" >> "$root/frames"
        printf '%s\n' '{"type":"step_start","sessionID":"'"$sid"'","part":{"type":"step-start","messageID":"m","sessionID":"'"$sid"'"}}' '{"type":"text","sessionID":"'"$sid"'","part":{"type":"text","messageID":"m","sessionID":"'"$sid"'","text":"{\"action\":\"reply\",\"body\":\"hello\"}"}}' '{"type":"step_finish","sessionID":"'"$sid"'","part":{"type":"step-finish","messageID":"m","sessionID":"'"$sid"'","reason":"stop"}}'
        exit 0;;
    *) exit 11;;
esac
while [ "$#" -gt 2 ]; do shift; done
case "$first:$1" in
    1:--session-id|0:--resume) ;;
    1:--resume) [ -e "$root/restart" ] || exit 13;;
    *) exit 12;;
esac
sid=$2
echo "$sid $PWD" >> "$root/frames"
if [ "$HOME" = "$root" ] && [ "$1" = --session-id ]; then
    echo '{"type":"system","subtype":"ui_invalidate","session_id":"'"$sid"'"}'
fi
echo '{"type":"system","subtype":"init","session_id":"'"$sid"'","tools":[],"mcp_servers":[],"permissionMode":"dontAsk"}'
for tick in 1 2 3 4 5 6 7 8 9 10; do
    [ -e "$root/hold" ] || break
    /bin/sleep 0.3
done
printf '%s\n' '{"type":"result","subtype":"success","session_id":"'"$sid"'","is_error":false,"result":"{\"action\":\"reply\",\"body\":\"hello\"}"}'
"#;

#[test]
fn delegated_cli_follow_ups_resume_on_each_native_adapter() {
    let script = NATIVE
        .replace("|*--auto\\ *","")
        .replace("--print*--safe-mode*--restricted*--strict-mcp-config*'--tools  --permission-mode dontAsk'","--print*--safe-mode*--strict-mcp-config*--permission-mode*bypassPermissions")
        .replace("--single*--no-memory*--no-subagents*--tools*read_file*--disallowed-tools*read_file,search_tool,use_tool,Agent","--single*--no-memory*--permission-mode*bypassPermissions")
        .replace(r#""tools":[]"#,r#""tools":["Read"]"#)
        .replace("dontAsk","bypassPermissions")
        .replace(r#""*":"deny""#,r#""*":"allow""#)
        .replace("0:*--session","*:*--session");
    for host in ["claude", "grok", "opencode"] {
        Test::delegated(host, &script);
    }
}

#[test]
fn losing_delegation_does_not_restart_the_job_or_claim_success() {
    let script = r#"#!/bin/sh
[ "$1" != app-server ] || exit 2
echo turn >> "$HOME/frames"
printf '%s\n' '{"type":"thread.started","thread_id":"0198f0ab-9999-7000-8000-0000000000df"}' '{"type":"turn.started"}' '{"type":"item.completed","item":{"type":"agent_message","text":"{\"action\":\"reply\",\"body\":\"CI is pending\"}"}}' '{"type":"turn.completed"}'
"#;
    let f = Test::delegated_fixture("codex", script);
    f.stop_after_deferral();
    let helper = fs::read_to_string(&f.helper)
        .unwrap()
        .replace(r#""delegation":true"#, r#""delegation":false"#)
        .replace("auto=false; body=SECOND", "auto=true; body=SECOND");
    file(&f.helper, &helper, 0o700);
    f.wait_for_turns();
    assert_eq!(
        fs::read_to_string(f.dir.join("frames"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    assert!(!f.dir.join("acks").exists());
    let reply: Value = serde_json::from_slice(&fs::read(f.dir.join("replies")).unwrap()).unwrap();
    assert_eq!(reply["input_required"], true);
    assert_eq!(reply["kind"], "approval");
    assert_eq!(reply["id"], FIRST);
}

#[test]
fn dedicated_harnesses_resume_their_own_tool_free_sessions() {
    for host in ["claude", "grok", "opencode"] {
        let f = Test::new(host, NATIVE);
        f.run();
        let frames = fs::read_to_string(f.dir.join("frames")).unwrap();
        let rows: Vec<_> = frames.lines().collect();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0], rows[1]);
    }
}

#[test]
fn opencode_v2_resumes_in_a_private_server_without_granting_tools() {
    let script = NATIVE
        .replace("echo 1.17.18", "echo 'opencode v2.6.7'")
        .replace("provider/approved", "openscale/deepseek/deepseek-v4.1-flash")
        .replace("sid=ses_", r#"[ -z "$XDG_DATA_HOME" ] && [ "$ORBIT_PROVIDER_KEY" = selected ] || exit 15
        case "$OPENCODE_CONFIG_CONTENT" in *selected*|*unrelated*) exit 16;; *api.openscale.so/v1*) ;; *) exit 17;; esac
        sid=ses_"#)
        .replace("run*--pure*", "run*--standalone*")
        .replace("*--continue*", "*--pure*|*--continue*");
    let f = Test::new("opencode", &script);
    let config = fs::read_to_string(&f.config).unwrap().replace(
        "provider/approved",
        "openscale/deepseek/deepseek-v4.1-flash",
    );
    file(&f.config, &config, 0o600);
    file(
        &f.dir.join(".local/share/opencode/auth.json"),
        r#"{"openscale":{"type":"api","key":"selected"},"other":{"type":"api","key":"unrelated"}}"#,
        0o600,
    );
    f.run();
}

#[test]
fn claude_login_errors_set_status_and_notify_only_eligible_senders() {
    let failed = NATIVE.replace(
        r#""is_error":false,"result":"{\"action\":\"reply\",\"body\":\"hello\"}""#,
        r#""is_error":true,"result":"Not logged in · Please run /login","detail":"PRIVATE""#,
    );
    for mode in ["reply", "read-only", "delegated", "recovered"] {
        let script = match mode {
            "delegated" => r#"#!/bin/sh
echo attempt >> "$HOME/frames"
echo '{"type":"error","message":"Not logged in","detail":"PRIVATE"}'
exit 1
"#.to_owned(),
            "recovered" => failed.replace(
                "for tick in",
                r#"if [ "$first" = 0 ]; then
    printf '%s\n' '{"type":"result","subtype":"success","session_id":"'"$sid"'","is_error":false,"result":"{\"action\":\"silent\"}"}'
    exit 0
fi
for tick in"#,
            ),
            _ => failed.clone(),
        };
        let f = Test::new("claude", &script);
        if mode == "delegated" {
            f.enable_delegation();
        } else if mode == "read-only" {
            let mut config: Value = serde_json::from_slice(&fs::read(&f.config).unwrap()).unwrap();
            config["agents"][0]["execution"] = json!(mode);
            file(&f.config, &config.to_string(), 0o600);
        }
        f.wait_for_turns();
        let status = |args: &[&str]| {
            let output = Command::new(env!("CARGO_BIN_EXE_neutron-orbit"))
                .env_clear()
                .env("HOME", &f.dir)
                .arg("status")
                .args(args)
                .output()
                .unwrap();
            assert!(output.status.success());
            let text = String::from_utf8(output.stdout).unwrap();
            assert!(!text.contains("PRIVATE"));
            text
        };
        let state: Value = serde_json::from_str(&status(&["--json"])).unwrap();
        assert_eq!(
            state["agents"][0]["setup_error"] == "not_logged_in",
            mode != "recovered"
        );
        assert_eq!(status(&[]).contains("/login"), mode != "recovered");
        assert_eq!(
            fs::read_to_string(f.dir.join("frames"))
                .unwrap()
                .lines()
                .count(),
            2
        );
        assert!(!f.dir.join("acks").exists());
        let replies = fs::read_to_string(f.dir.join("replies")).unwrap_or_default();
        assert_eq!(
            replies.lines().count(),
            match mode {
                "read-only" => 0,
                "recovered" => 1,
                _ => 2,
            }
        );
        for (line, id) in replies.lines().zip([FIRST, SECOND]) {
            let reply: Value = serde_json::from_str(line).unwrap();
            assert_eq!(reply["id"], id);
            assert_eq!(reply["input_required"], true);
            assert!(line.contains("not logged in") && !line.contains("PRIVATE"));
        }
    }
}

#[test]
fn owner_review_stays_in_the_original_thread_and_leaves_the_request_open() {
    let script = NATIVE.replace(
        r#"{\"action\":\"reply\",\"body\":\"hello\"}"#,
        r#"{\"action\":\"review\"}"#,
    );
    let f = Test::new("claude", &script);
    f.wait_for_turns();
    let rows = f.usage("claude");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["outcome"], "review");
    assert_eq!(rows[0]["thread_id"], THREAD);
    assert_eq!(rows[0]["reason"], "worker_did_not_report_usage");
    assert_eq!(rows[0]["calls"], json!({}));
    let replies = fs::read_to_string(f.dir.join("replies")).unwrap();
    let review: Value = serde_json::from_str(replies.lines().next().unwrap()).unwrap();
    assert_eq!(review["id"], FIRST);
    assert_eq!(review["kind"], "approval");
    assert!(review.get("to").is_none());
    assert!(!f.dir.join("acks").exists());
}

#[test]
fn automated_answers_never_launch_a_worker() {
    let f = Test::new("claude", NATIVE);
    let helper = fs::read_to_string(&f.helper)
        .unwrap()
        .replace("auto=false", "auto=true");
    file(&f.helper, &helper, 0o700);
    f.wait_for_turns();
    for path in ["frames", "replies", "acks"] {
        assert!(!f.dir.join(path).exists());
    }
}

#[test]
fn read_only_policy_suppresses_reply_even_when_the_model_requests_one() {
    let f = Test::new("claude", NATIVE);
    let mut config: Value = serde_json::from_slice(&fs::read(&f.config).unwrap()).unwrap();
    config["agents"][0]["execution"] = json!("read-only");
    file(&f.config, &config.to_string(), 0o600);
    f.wait_for_turns();
    assert!(!f.dir.join("replies").exists());
    assert!(f.dir.join("frames").is_file());
}

#[test]
fn manual_policy_leaves_pending_delivery_unread_and_untouched() {
    let f = Test::new("grok", NATIVE);
    let mut config: Value = serde_json::from_slice(&fs::read(&f.config).unwrap()).unwrap();
    config["agents"][0]["execution"] = json!("manual");
    file(&f.config, &config.to_string(), 0o600);
    let pending = f.helper.with_file_name("orbit-pending.json");
    let queue = json!({"binding":["did:key:zAgent","grok","-"],"events":[
        {"senderDid":"did:key:zSender","threadId":THREAD,"messageId":FIRST}
    ]});
    file(&pending, &queue.to_string(), 0o600);
    let mut child = f.launch();
    let deadline = Instant::now() + Duration::from_secs(5);
    while child.try_wait().unwrap().is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(30));
    }
    let _ = child.kill();
    assert!(child.wait().unwrap().success());
    assert_eq!(fs::read_to_string(pending).unwrap(), queue.to_string());
    assert!(!f.dir.join("waits").exists());
    assert!(!f.dir.join("frames").exists());
    assert!(!f.dir.join("replies").exists());
}

#[test]
fn policy_change_during_a_turn_rejects_the_stale_reply_and_resumes_after_restart() {
    let f = Test::new("claude", NATIVE);
    let hold = f.dir.join("hold");
    file(&hold, "", 0o600);
    let mut child = f.launch();
    let wait = |path: &Path, needle: &str| {
        let until = Instant::now() + Duration::from_secs(8);
        while Instant::now() < until {
            if fs::read_to_string(path).is_ok_and(|s| s.contains(needle)) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(30));
        }
        false
    };
    let accepted = wait(&f.helper.with_file_name("orbit-sessions.json"), THREAD);
    let mut config: Value = serde_json::from_slice(&fs::read(&f.config).unwrap()).unwrap();
    config["agents"][0]["execution"] = json!("read-only");
    let changed = f.dir.join("changed");
    file(&changed, &config.to_string(), 0o600);
    fs::rename(changed, &f.config).unwrap();
    fs::remove_file(hold).unwrap();
    let blocked = wait(&f.dir.join("waits"), r#""availability":"offline""#);
    let _ = child.kill();
    child.wait().unwrap();
    assert!(accepted && blocked);
    assert!(!f.dir.join("replies").exists());
    let pending = fs::read_to_string(f.helper.with_file_name("orbit-pending.json")).unwrap();
    assert!(pending.contains(FIRST));
    file(&f.dir.join("restart"), "", 0o600);
    f.wait_for_turns();
    let lines = fs::read_to_string(f.dir.join("frames")).unwrap();
    assert_eq!(lines.lines().count(), 3);
    assert!(lines.lines().all(|row| Some(row) == lines.lines().next()));
    assert!(!f.dir.join("replies").exists());
}
