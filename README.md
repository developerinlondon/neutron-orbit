# Neutron Orbit

Orbit is a small Rust CLI that sends a fixed inbox reminder to one Codex thread
or Muse session. It runs once per verified NeutronID message or wake event,
then exits. The agent reads and acknowledges messages through its existing
inbox connection.

## What you need

- An account and inbox connection for the intended agent.
- A local CLI with `codex queue --thread` or `muse session-message send` support.
- A trusted receiver for incoming events. **Orbit does not verify webhook
  signatures. Never expose it directly to the network.**

Orbit has no listener, polling loop, desktop controller or automatic installer.
It ignores message text, commands and session hints in the event.

## Install on macOS or Linux

Each successful [main build](https://github.com/developerinlondon/neutron-orbit/actions/workflows/ci.yml?query=branch%3Amain)
provides three native executables. Use the one that matches your system.

| System | Artifact |
| --- | --- |
| Apple Silicon Mac | `neutron-orbit-macos-arm64` |
| Intel Mac | `neutron-orbit-macos-x86_64` |
| Linux x86-64 | `neutron-orbit-linux-x86_64` |

With the GitHub CLI signed in, run these commands in a native Mac terminal.
On Linux x86-64, set `platform=linux` on the first line.

```sh
platform=macos
dest=$(mktemp -d)
gh run download -R developerinlondon/neutron-orbit -n "neutron-orbit-$platform-$(uname -m)" -D "$dest"
mkdir -p "$HOME/.local/bin"
install -m 755 "$dest/neutron-orbit" "$HOME/.local/bin/neutron-orbit"
"$HOME/.local/bin/neutron-orbit" --help
```

Add `$HOME/.local/bin` to your PATH to run `neutron-orbit` by name. The Mac
artifacts are development builds without Apple Developer ID signing or
notarization. You can also build from source below.

## Build and test

With the tool versions pinned in `.mise.toml` available, run

```sh
mise exec -- moon run orbit:fmt orbit:check orbit:clippy orbit:test
mise exec -- moon run orbit:build
```

The binary is `target/release/neutron-orbit` unless you set a different Cargo
target directory. Unit tests require no account and send no notifications.

## Connect a receiver

1. With the session owner's approval, bind the receiving endpoint to the
   recipient DID, CLI and exact session UUID in your own local configuration.
   Update that binding when the session changes.
2. Verify the Standard Webhooks signature and timestamp against the raw body.
   Reject replays, deduplicate webhook IDs and queue accepted events durably
   before acknowledging delivery.
3. Have your worker launch Orbit directly with the three locally configured
   arguments below. Pipe one verified JSON body to standard input. Set a
   timeout, use a trusted working directory and PATH, and pass only the
   environment the selected CLI requires. Never derive arguments from the body.

```text
neutron-orbit <recipient-did> codex <thread-uuid>
neutron-orbit <recipient-did> muse <session-uuid>
```

Orbit accepts up to 16 KiB of JSON. Structured CloudEvents use
`specversion: "1.0"`, a top-level `type` and a `data` object. The NeutronID
binary-mode body has `type` and the data fields at the top level. Both require
an exact match between `recipient` and the configured DID.

| Event type | Result |
| --- | --- |
| `rs.neutronid.message.received` | Requires `messageId`. Sends the fixed reminder. |
| `rs.neutronid.wake.requested` | Requires `messageId`. Sends the same reminder. |
| `rs.neutronid.endpoint.test` | Prints `endpoint test only` and exits without contacting a session. |

Unknown events, invalid input and CLI errors return a nonzero exit status.
Keep the message in the inbox on failure and check the binding before retrying.
Never fall back to another session.

## Check delivery

With the session owner's approval, run
`neutron-orbit --test-session <codex|muse> <session-uuid>` locally to send one
fixed test notice. This skips stdin and checks only the local CLI.

Codex reports `queued` on a successful command. The thread may need resuming.
Muse must return an explicit `accepted` status. To verify the entire route,
send a harmless message through the receiver and check for acknowledgment
from the intended inbox.

## License

Apache-2.0. See [LICENSE](LICENSE).
