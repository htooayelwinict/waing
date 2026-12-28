# Waing · ဝိုင်း

Waing is a terminal coding assistant with a local host for Personal Bots.
Use it to trace a bug through a codebase, work on a change across several
sessions, or keep a Bot's conversations and assigned work together. You choose
the model, decide which tools it can use, and keep conversation history on
your machine.

Waing is written in Rust and runs without Python, uv, or Node.js.

**First beta · v3.3.2-beta.1** · [Release notes](https://github.com/htooayelwinict/waing/releases/tag/v3.3.2-beta.1)

The beta is a source release for macOS and Linux. Its CLI reports `waing 3.3.2`.
The current checkout starts Waing’s own stable version line at `1.0.0`.
The [checkout instructions](#build-from-a-checkout) cover the release candidate.
The beta tag and the candidate use different package names. Select the
version by source and executable path. Sorting the version numbers would
put the older beta first.

## What changes in the v1.0.0 candidate

The candidate adds named Bot chats, supervised workers with recoverable
mail and reports, and optional background services. The following build
choices apply to the checkout. Stable release qualification is in progress
for macOS arm64 and Linux arm64.

| Use | Build choice | What needs approval |
| --- | --- | --- |
| Foreground coding and local supervision | Default CLI and matching host tools | Select the provider, tools and workspace for the work |
| Personal Bots | Add CLI `bots-only` to the defaults | Start the Bots service explicitly for background operation |
| Managed coding runs | Add CLI `managed-runs` | Enroll the run service separately from Bots |
| Read-only Gmail | Add CLI `google-owner,google-bots` and host `google-code` | Sign in, allow the Bot and enable each watch separately |

Use the [combined build](#combined-build) for all four options. Installing
binaries grants no permission to poll mail, run a model or send a reply.
A Mac trial confirmed a fresh Gmail check after restart. Live Linux
credential storage and continuous operation through token expiry still
need verification.

## What you can do with Waing

### Explore a repository and make changes

Start a conversation in your project directory or point Waing at a checkout
with `--cwd`. For example, ask *“Where does this request get retried, and which
test covers the limit?”* Give the model `--tools read,ls,find,grep` to inspect
the code. If you decide to implement a fix, you can allow `edit` and `write`.
The `bash` tool can run commands, including tests, with your user permissions.

Use `--no-tools` for a question that needs no file or shell access. A live
model can receive the prompt, project instructions, and results from permitted
tools. See [the OpenAI example](#try-an-approved-openai-request) before
sharing project context.

### Pick up a task later

Waing saves sessions locally. Use `--continue` for the most recent conversation
in the workspace's session directory or `--resume` to choose one. You can also
save a conversation to a file in your current directory. To reopen it, pass
the same path to `--session` again.

```sh
waing --offline --tools echo --session example.jsonl "Review retry policy"
waing --offline --tools echo --session example.jsonl "Next step"
```

The local echo model repeats your input. It's useful for checking a setup
without an API key. Choose an approved model for code analysis.

### Organize work with Personal Bots

Give a Bot a name such as Atlas and use its Home conversation for ongoing work.
Side chats keep separate histories for topics such as a release checklist or
a bug investigation. The item board tracks assignments, comments, and
completion. The inbox holds messages between participants. Reading the board
or inbox history does not dispatch work.

This beta exposes Personal Bots through a [JSON command interface](#create-a-personal-bot).
The development checkout also supports [named chats and managed Bot work](#use-personal-bots-from-a-checkout).

### Use Waing in scripts

Run a single prompt from the shell, consume newline-delimited events with
`--mode json`, or use `--mode rpc` for a client integration. To explore the
built-in catalog without making a provider request, run
`waing --offline --list-providers` and `waing --offline --list-models`.
Catalog entries do not guarantee access through your account.

## Install with Cargo

### 1. Prepare your machine

Use Git, **Rust 1.100 or newer**, Cargo, and a native C toolchain. Cargo builds
SQLite from source. The Bots host needs libcurl 7.85.0 or newer, including
matching development headers and runtime libraries.

**macOS** — Install the Xcode Command Line Tools if needed.

```sh
xcode-select --install
```

**Ubuntu or Debian** — Install the compiler, Git, and development libraries.

```sh
sudo apt-get update
sudo apt-get install -y build-essential git curl ca-certificates pkg-config \
  libcurl4-openssl-dev libssl-dev zlib1g-dev
```

Install Rust using [rustup](https://rustup.rs/) if needed. Open a new terminal
and check the versions. If your shell cannot find `cargo` after installation,
run `source "$HOME/.cargo/env"` in that terminal. If rustup already manages your toolchain, you can update
it with `rustup update stable`.

```sh
git --version
rustc --version
cargo --version
```

### 2. Install the historical beta directly from GitHub

The workspace packages have publishing disabled on crates.io. Cargo can build
and install them directly from the same Git tag. Run both commands, starting
with the host package. The first build downloads dependencies and can take
several minutes.

```sh
repo=https://github.com/htooayelwinict/waing.git
tag=v3.3.2-beta.1
cargo install --locked --git "$repo" --tag "$tag" bots-host
cargo install --locked --git "$repo" --tag "$tag" --features bots-only waing-cli
```

Cargo normally installs into `~/.cargo/bin`. If you use a custom install root,
pass the same `--root` directory to both commands and add its `bin` directory to
your `PATH`. Keep the executables together. The CLI looks beside itself for the
host, and the host looks beside itself for the runner.

| Executable | Purpose |
| --- | --- |
| `waing` | Standard coding CLI |
| `waing-bots` | Personal Bots client for JSON and scripts |
| `waing-bots-host` | Local host started by the client |
| `waing-runner` | Worker process started by the host |

The `bots-only` feature adds the optional Personal Bots client alongside the
default CLI. If you omit `--features bots-only`, leave `waing-bots` out of the
path check below and skip the Personal Bot example.

### 3. Verify the installation

From a new terminal, check that the commands resolve to the same directory.
The offline examples use the local echo model and require no API key.

```sh
command -v waing waing-bots waing-bots-host waing-runner
waing --version
waing --offline --tools echo --mode json "Hello"
```

The last command prints one JSON event per line. The final event should have
`"type":"result"` and `"text":"Hello"`. For an interactive session, run
`waing --offline --tools echo`, enter a message, and type `/exit` to leave.
Bare `waing --offline` opens a restricted menu for commands such as `/help`
and `/session`. It rejects ordinary messages.

## Create a Personal Bot

Run the create command once for a new Bot. The list command shows the saved
roster and Bot IDs. Creation changes your local profile and requires no model
call.

```sh
printf '%s\n' '{"name":"Atlas"}' | waing-bots bots create
waing-bots bots list
```

Use `waing-bots bots status BOT_ID` with the ID from the list to inspect a Bot.
Creating a Bot does not grant permission to run tools or send messages.

## Try an approved OpenAI request

This optional example sends a prompt to OpenAI and may incur charges. Waing
can include your working directory path and instructions from the agent
profile and ancestor directories, including `AGENTS.md` and `CLAUDE.md`.
The example uses a fresh profile outside your project and disables automatic
retries. Check the parent directories for private instructions first.

Browse the local model catalog with
`waing --offline --list-models`. For an entry such as `openai/gpt-4.1-mini`,
use `openai` as the provider and `gpt-4.1-mini` as the model.

Store one `OPENAI_API_KEY` entry in a private UTF-8 file outside the repository.
Replace the example path with its location. Waing reads the selected file as
data for the built-in OpenAI route. It never automatically loads a project
`.env`.

```sh
(
  set -e
  demo=$(mktemp -d /tmp/waing-demo.XXXXXXXX)
  cd "$demo"
  export WAING_CODING_AGENT_DIR="$demo/agent"
  mkdir -m 700 "$WAING_CODING_AGENT_DIR"
  printf '%s\n' '{"retry":{"enabled":false}}' > "$WAING_CODING_AGENT_DIR/settings.json"
  waing --provider openai --model gpt-4.1-mini \
    --dotenv "$HOME/.config/waing/openai.env" \
    --no-tools --no-session --approve "Reply with just OK"
)
```

`--approve` permits the provider request. This example disables tools and
session persistence. Keep keys out of command arguments, version control,
logs, and bug reports. Google Workspace operations require separate consent.

## Build from a checkout

Run these commands from the root of the current development checkout.
The Bots crates are `waing-bots-host`, `waing-bots-wire`, and
`waing-bots-transport`. The first beta uses the older package name
`bots-host`, so use the tagged commands above for that release.

```sh
cargo build --locked -p waing-cli -p waing-bots-host --bins --features waing-cli/bots-only
"${CARGO_TARGET_DIR:-target}/debug/waing" --offline --tools echo
```

To preserve an existing Cargo beta, use the [dedicated native prefix](#native-prefix)
below. Keep both installations in separate directories. For a clean Cargo
installation, run both commands at the workspace root. If replacing a
Cargo beta in place, first follow the [upgrade precautions](#profiles-upgrades-and-removal).
Check `cargo install --list` and confirm that `bots-host` belongs to the
beta. Run `cargo uninstall bots-host` before installing the renamed host.
Both host packages install the same executable names.

```sh
cargo install --locked --path crates/waing-bots-host
cargo install --locked --path crates/waing-cli --features bots-only
```

For development, run the CLI entry tests and workspace checks. Add `--offline`
to Cargo commands when the locked dependencies are already cached.

```sh
cargo test --locked -p waing-cli --test entry
cargo check --locked --workspace --all-targets --all-features
```

### Supervise local workers from a checkout

The development CLI on macOS and Linux can keep a task list, questions,
approvals and reports across sessions. A foreground coordinator owns the
work. Closing that process stops its workers. Waing keeps interrupted attempts
for review and requires fresh approval to restart. This feature is separate
from the Personal Bots service and is unavailable in the first beta.

For an offline example, use the CLI installed from this checkout. From an
empty directory, create a note and a reader task, then prepare a run.

```sh
printf '%s\n' 'Ship the updated guide on Friday.' > note.txt
cat > reader.json <<'EOF'
{"title":"Release note","instructions":"Read the note","role":"reader","acceptance":["Include the release day"],"dependencies":[]}
EOF
waing orchestration run create --goal "Check the release note"
```

Copy the returned `result.run_id` into `run`. Leave the first terminal open.

```sh
run=REPLACE_WITH_RUN_ID
waing orchestration run start --run "$run" --foreground --approve
```

In a second terminal, use the same profile and directory. Set `run` to the
same ID. A reader without a model returns the selected text as evidence.
Reusing the same request ID with the same input recovers the reservation.

```sh
run=REPLACE_WITH_RUN_ID
waing orchestration worker start --run "$run" --spec-file reader.json \
  --workspace "$PWD" --input note.txt --approve --request-id read-note
waing orchestration report list --run "$run"
waing orchestration message inbox --run "$run"
```

Review the report body and output digest before accepting it. Replace the
uppercase placeholders with IDs from the worker result, report and inbox.
Acknowledge each message only after handling it.

```sh
waing orchestration task accept --run "$run" --task TASK_ID \
  --report REPORT_ID --digest OUTPUT_DIGEST
waing orchestration worker release --run "$run" --worker WORKER_ID
waing orchestration message ack --run "$run" --id MESSAGE_ID --reason "Reviewed the evidence"
waing orchestration run finish --run "$run" --verification "Friday confirmed in note.txt"
```

Use `--question` to wait for guidance or `--confirm-read` for a separate
approval. Another terminal can run `message check`, `message reply` and
`approval list` for the run. A reply never grants permission to use a tool.
For private messages use `--body-file -` to read from standard input.

Selecting `--model` sends the instructions, guidance and selected text to
OpenAI and can incur charges. The foreground process needs the API key.
A writing task requires a clean, dedicated Git worktree. With `--output`
it can propose one new top-level file, subject to a separate approval.
Accepting a report and applying it with `task integrate --approve` are
separate decisions. Waing does not commit or push these changes.

If the coordinator exits while applying a report, inspect the original
request with `waing orchestration request show --run RUN_ID --request REQUEST_ID`.
After restarting the coordinator with fresh approval, use
`waing orchestration request reconcile --run RUN_ID --request REQUEST_ID --approve`
to verify a pending integration. Waing checks the target against the saved
manifest and records completion only when the files match. This check
performs no writes to the target.

### Use Personal Bots from a checkout

<a id="native-prefix"></a>

The following commands require the development build. Keep all four
executables from the same build together. You can stage them under a
dedicated prefix with the native installer.

```sh
build_dir="$(cd "${CARGO_TARGET_DIR:-$PWD/target}/debug" && pwd -P)"
work="$(cd "$(mktemp -d)" && pwd -P)"
mkdir -p "$HOME/.local" "$work/source"
for exe in waing waing-bots waing-bots-host waing-runner; do
  cp "$build_dir/$exe" "$work/source/$exe"
done
stage="$work/stage"
sh distribution/native/install-rust.sh stage "$work/source" "$stage"
sh distribution/native/install-rust.sh install "$stage" "$HOME/.local/waing"
export PATH="$HOME/.local/waing/bin:$PATH"
```

Check the selection in the same shell before opening a profile.

```sh
command -v waing waing-bots waing-bots-host waing-runner
"$HOME/.local/waing/bin/waing" --version
```

All four paths should begin with `$HOME/.local/waing/bin/` and the
launcher should report `waing 1.0.0`. The PATH change lasts for this shell.
If a new shell selects the beta, repeat the export or use the absolute
path. Keep each service paired with the binaries that enrolled it.

The private copy gives each executable its own file on systems where Cargo
hard-links its build outputs. If an interrupted upgrade left an installation
lock, first confirm the installer has exited. Recovery keeps a verified
published package or restores the previous one if publication was interrupted.
If the installer stopped while copying executables, recovery can retain a
partial copy under `.waing-interrupted.*` in the installation prefix. Never
run files from that directory. If verification fails, keep the existing
profile and lock intact and use a fresh dedicated prefix.

```sh
sh distribution/native/install-rust.sh recover "$HOME/.local/waing" "$HOME/.local/waing"
```

After creating Atlas, use `waing bots chat Atlas` to view its Home history.
Type `/exit` to leave. For a conversation with an approved OpenAI model,
set `OPENAI_API_KEY` in the invoking shell or use an existing OpenAI
credential in the selected Waing profile. These same credentials authorize
the provider for the schedule and handoff commands below. The `--dotenv` flag
in the coding example applies only to that invocation.
If an interrupted turn is held, reopen the chat and use `/resume` to
request recovery of that turn.

```sh
waing bots chat Atlas --approve --provider openai --model gpt-5.4
```

For background work, exit foreground Bot clients first. Starting the service
enrolls a user LaunchAgent on macOS or a systemd user unit on Linux. It can
continue after you close the terminal. A new service starts with zero
provider grants. Status and logs are read-only.

```sh
waing bots service start
waing bots service status
waing bots service logs
```

Reassigning an item to another Bot puts a handoff in its inbox. Use the
recipient Bot ID, session ID and handoff message ID from the reassignment
receipt. This approval allows one recipient turn with local mail tools. It
returns once Waing records the reservation. Check the original Bot's inbox
for the reply.

```sh
printf '%s\n' "$handoff_json" | waing-bots bots handoff-approve \
  --approve --provider openai --model gpt-5.4 --mail-tools
waing-bots bots orchestration inbox --board "$sender_bot_id"
```

Set `handoff_json` to a JSON object with the four string fields `botId`,
`sessionId`, `messageId` and `itemId`. Reading inbox history leaves the
message pending.

For an enabled clock schedule, set `schedule_json` to a JSON object with
the string fields `botId`, `sessionId`, `automationId` and the integer
`revision` returned by the schedule editor. Approval applies to this
revision and service instance. Revoke it to prevent new runs. A restart
requires fresh approval.

```sh
printf '%s\n' "$schedule_json" | waing-bots bots schedule-approve \
  --approve --provider openai --model gpt-5.4
printf '%s\n' "$schedule_json" | waing-bots bots schedule-revoke
waing bots service stop
waing bots service remove
```

Stopping the service drains active work and disables automatic startup.
Removing it also removes its service definition. Both preserve Bot profiles.

### Choose the optional services

The development checkout supports two independent user services. The Bots
service owns Personal Bots, schedules and inbox watches. The optional
`waingd` process owns supervised coding runs. You can use either one on
its own. Both use your existing user account. Neither service keeps working
while the machine sleeps. After restart, check status and authorize work
again.

<a id="combined-build"></a>

Build these features together at the workspace root, then use the native
staging and installation steps above with the four resulting binaries.

```sh
cargo build --locked --bins -p waing-cli -p waing-bots-host \
  --features waing-cli/google-owner,waing-cli/google-bots,waing-cli/managed-runs,waing-bots-host/google-code
```

To keep a run available after the initiating terminal closes, first create
a run as in the foreground example. Replace `RUN_ID` with its ID.

```sh
waing service start --approve
waing service status
waing orchestration run start --run RUN_ID --managed --approve
waing orchestration run show --run RUN_ID
waing service logs
```

The managed coordinator and foreground coordinator share one profile lock.
Use an explicit run ID for managed work. A managed run has no ambient model
approval. To drain and unenroll this service, use `waing service stop --approve`
and `waing service remove --approve`. Your Bot profile stays in place.

### Gmail events and service lifetime

Starting the Personal Bots service does not connect an inbox. The optional
Google integration needs a verified account, an enabled Bot, an approved
event rule and an active watch in a trusted host. An inbox watch starts
from a Gmail history position, checks new messages from allowed senders
and rejects mail outside the inbox. Repeated events share a receipt.
The following steps require the optional build above. Each command with
`--approve` changes local authority or starts a sign-in. Use a Google
Desktop OAuth client for your own project with the Gmail API enabled.
Keep its JSON outside the repository, readable only by you. The service
checks the project ID against the file. It rejects web clients, service
accounts and saved tokens. Never paste a callback URL or token into a chat.

1. Start the Bots service, choose the Desktop file and review the requested
   identity and Gmail read-only permissions.

   ```sh
   waing bots service start
   waing google setup --client-file "$HOME/private/desktop.json" --project PROJECT_ID --approve
   ```

2. Use the returned setup ID. Replace `ACCOUNT` with your Google address.
   This opens a browser for consent. Wait until status shows `connected`.

   ```sh
   waing google connect --account ACCOUNT --purpose inbox-read --setup SETUP_ID --approve
   waing google status
   ```

   You can now authorize one Code search on this account. This sends the
   query to Gmail. The command reads the query from standard input and
   returns the size of the first page, up to ten threads. It grants no Bot
   access and makes no model request.

   ```sh
   printf '%s\n' 'in:inbox newer_than:1d' | waing google search --account ACCOUNT --approve
   ```

3. Choose the Bot ID from `waing-bots bots list`. Open its Home chat once.
   Allow the Bot, then create a disabled watch in a private directory.
   Replace the sample sender. The request ID is 32 lowercase hexadecimal
   characters. Reuse it only for retries of this creation request.

   ```sh
   waing-bots bots home BOT_ID
   waing bots google allow --bot BOT_ID --account ACCOUNT --purpose inbox-read --approve
   printf '%s\n' '{"sender":"sender@example.org","request":"3a816b5d5c11473d83672c7c06bd48ef"}' > inbox-rule.json
   waing bots watch create --bot BOT_ID --account ACCOUNT --rule-file inbox-rule.json --approve
   ```

4. Check for overlap with existing rules. Enable the watch and wait for
   the first checkpoint before testing with a new incoming conversation.

   ```sh
   waing bots watch enable --watch WATCH_ID --approve
   waing bots watch status --watch WATCH_ID
   waing-bots bots orchestration item list --board BOT_ID
   waing bots activity show --item ITEM_ID
   ```

Use the ID of a watch-created item for `activity show`. The service stores
watch definitions, private message and thread references, checkpoints and
board receipts in your local profile. By default the Google session stays in
memory. When it expires, reconnect, allow the Bot and resume the watch.

### Optional remembered sign-in and unattended watches

To let the managed service renew a read-only account after the terminal
closes or the service restarts, use this form of step 2 with fresh consent.
It requires macOS Keychain or an unlocked Linux Secret Service with
`/usr/bin/secret-tool` and the user session bus. There is no file fallback.

```sh
waing google connect --account ACCOUNT --purpose inbox-read --setup SETUP_ID --remember --approve
```

Check `remembered` in `waing google status`. Complete step 3 as usual.
To let one specific watch resume after a restart, use this form of step 4.

```sh
waing bots watch enable --watch WATCH_ID --unattended --approve
```

For an existing unchanged watch, use
`waing bots watch reconcile --watch WATCH_ID --continue --unattended --approve`
after allowing the Bot. Check `unattended` in watch status. Pausing,
removing or disconnecting clears restart permission. A new sign-in
requires new watch approval. A locked store or network outage can delay
renewal. Check `renewalRetry` for the next attempt in Unix seconds.
Google can revoke access or require fresh consent. External OAuth apps
in Testing typically have a seven-day refresh limit for Gmail scopes.
The managed service must be running for polling to continue.

### Troubleshoot a Gmail watch

- If `google status` reports `service_offline`, check `waing bots service status`
  with the same profile and launcher. Start the service only if intended.
- For `awaiting_consent`, finish the latest browser prompt on this machine
  within five minutes. After a timeout, repeat setup and connect. Never
  share the callback URL. Check the project and selected account if sign-in fails.
- For `renewing`, wait for the current attempt. For `renewal_held`, check
  network access and unlock the OS credential store. On Linux also check
  the session bus and `secret-tool`. Wait for the retry before signing in again.
- For `needs_sign_in`, reconnect, allow the Bot and review the watch
  before continuing. For a gap, review the missing period before resetting.

Waing checks roughly once per minute. It verifies the sender and inbox
membership. A new conversation more than five minutes late is marked
missed. Watch status shows the reason and latest missed message time
in Unix seconds. Waing does not replay missed mail. Late messages in an
open conversation still update the same local item.
The watch gives no approval for model calls, workers, drafts or delivery.
The first checkpoint establishes a starting position. It does not import
older mail. After restart, sign in again for a session-only account.
For a watch without unattended permission, allow the Bot again.
Use `waing bots watch reconcile --watch WATCH_ID --continue --approve`
only for the same account and unchanged watch.

To stop polling, use `waing bots watch pause --watch WATCH_ID --approve`.
A pause or expired history can leave a gap. Investigate missing mail before
choosing `waing bots watch reconcile --watch WATCH_ID --new-baseline --approve`.
This resumes from a new starting point and preserves a record of the reset.
Use `waing bots watch remove --watch WATCH_ID --approve` to retire a watch
or `waing google disconnect --account ACCOUNT --approve` to end local access and queue any saved credential for deletion.
These controls do not revoke a grant in your Google account settings.

## Profiles, upgrades, and removal

Waing stores local state under `~/.waing`. The default agent directory is
`~/.waing/agent`. Set `WAING_CODING_AGENT_DIR` to a separate directory for a
test profile. Application settings use the `WAING_` prefix. Providers keep their
own credential variable names.

Before upgrading, finish or pause active work, stop both enrolled services
and close Waing clients. Back up the entire closed profile, including pending
items, delivery receipts and worker records. Repeat both installation commands
for the selected tag. Check the installed versions before restarting Bots.

For a native upgrade, repeat staging and installation into the same
dedicated prefix after draining work. Confirm that the old processes
have exited and check all four paths before restarting services.
Never point two versions at the same open profile.

For a rollback, preserve the newer profile separately. Restore a matching
binary set and a compatible profile backup. Keep any newer receipts available
for review. Never resend a message simply because an older backup lacks its
receipt. If an operation is unresolved, reconcile it before resuming work.
Keep incompatible state read-only. Do not restore access from a backup
or assume an old watch is still authorized.

To uninstall a Cargo installation, close active sessions, check the package
names and sources, and remove the packages from the same install root.
For the first beta, replace `waing-bots-host` with `bots-host` below.

```sh
cargo install --list
cargo uninstall waing-cli
cargo uninstall waing-bots-host
```

These commands leave your profile and conversation history in place. For a
custom installation, pass the original `--root` to the list and uninstall
commands.

## Troubleshooting

| Symptom | What to check |
| --- | --- |
| `waing: command not found` | For the default install, run `export PATH="$HOME/.cargo/bin:$PATH"` and add that line to your shell startup file if needed. |
| Missing `curl/curl.h`, OpenSSL, or zlib | Install the development packages above and retry the failed Cargo command. |
| Unknown `CURLOPT_PROTOCOLS_STR` | Check `curl-config --version` and upgrade libcurl and its headers to at least 7.85.0. |
| Missing host or runner | Check the paths in step 3. Reinstall both packages from the same tag into the same root. |
| Provider selection or approval required | Use `waing --offline --tools echo` for local echo, or select a provider and model explicitly for a live request. |
| `Packages unavailable` | Check the package store separately from provider credentials. Preserve the profile and include only a redacted error in a report. |

## License

Waing is distributed under the [MIT license](LICENSE). See [NOTICE.md](NOTICE.md)
for attribution.
