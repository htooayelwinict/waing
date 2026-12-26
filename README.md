# Waing · ဝိုင်း

Waing is a terminal coding assistant with a local host for Personal Bots.
Use it to trace a bug through a codebase, work on a change across several
sessions, or keep a Bot's conversations and assigned work together. You choose
the model, decide which tools it can use, and keep conversation history on
your machine.

Waing is written in Rust and runs without Python, uv, or Node.js.

**First beta · v3.3.2-beta.1** · [Release notes](https://github.com/htooayelwinict/waing/releases/tag/v3.3.2-beta.1)

This is a source release for macOS and Linux. The CLI reports `waing 3.3.2`.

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
Interactive chat by Bot name, managed background services, and unattended
delivery are still in development.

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
and check the versions. If rustup already manages your toolchain, you can update
it with `rustup update stable`.

```sh
git --version
rustc --version
cargo --version
```

### 2. Install the beta directly from GitHub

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

Use this alternative to inspect the source or work on Waing locally.

```sh
git clone --branch v3.3.2-beta.1 --depth 1 https://github.com/htooayelwinict/waing.git
cd waing
cargo build --locked -p waing-cli -p bots-host --bins --features waing-cli/bots-only
./target/debug/waing --offline --tools echo
```

If you set `CARGO_TARGET_DIR`, use its `debug` directory instead. To install
from this checkout, run both commands at the workspace root.

```sh
cargo install --locked --path crates/bots-host
cargo install --locked --path crates/waing-cli --features bots-only
```

For development, run the CLI entry tests and workspace checks. Add `--offline`
to Cargo commands when the locked dependencies are already cached.

```sh
cargo test --locked -p waing-cli --test entry
cargo check --locked --workspace --all-targets --all-features
```

## Profiles, upgrades, and removal

Waing stores local state under `~/.waing`. The default agent directory is
`~/.waing/agent`. Set `WAING_CODING_AGENT_DIR` to a separate directory for a
test profile. Application settings use the `WAING_` prefix. Providers keep their
own credential variable names.

To upgrade, close active Waing sessions and repeat both installation commands
with the new tag. If either step fails, finish installing a matching pair
before starting Bots. To roll back, reinstall both packages at the previous
known-good tag.

To uninstall a Cargo installation, close active sessions, check the package
names and sources, and remove the packages from the same install root.

```sh
cargo install --list
cargo uninstall waing-cli
cargo uninstall bots-host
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
