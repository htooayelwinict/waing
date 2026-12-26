# Waing · ဝိုင်း

Waing is a Rust command-line coding assistant with a local Bots host. Its
Cargo workspace contains the CLI, provider adapters, session and coding SDKs,
connectors, optional extensions, and the bot runtime.

## Build and run

Use Rust 1.100 or later and a native C toolchain. The HTTP adapters link
system libcurl. Install the libcurl and zlib development headers on Linux,
or the Xcode command line tools on macOS. Cargo builds the bundled SQLite
dependency. The CLI runs independently of Python, uv and Node.

```sh
cargo build --locked -p waing-cli -p bots-host --bins
./target/debug/waing --version
./target/debug/waing --offline
```

Type a message at the prompt. Use Ctrl-D to exit. For a single offline turn
and a model list, run these commands.

```sh
./target/debug/waing --offline --tools echo --mode json "Hello"
./target/debug/waing --offline --list-models
```

Keep `waing`, `waing-bots-host` and `waing-runner` together. The optional
Personal Bots client builds with the `waing-cli/bots-only` feature. To try it
with a fresh roster, run the following once.

```sh
cargo build --locked -p waing-cli -p bots-host --bins --features waing-cli/bots-only
printf '%s\n' '{"name":"Atlas"}' | ./target/debug/waing-bots bots create
./target/debug/waing-bots bots list
```

Waing stores user state under `~/.waing`. Application configuration variables
use the `WAING_` prefix. Provider-specific variables retain their provider names.
Live provider calls require explicit approval. Keep credentials out of source
control. Google Workspace support is optional and requires its own consent.

## Development

```sh
cargo check --locked --workspace --all-targets --all-features
cargo test --locked -p waing-cli --test entry
```

The inherited application version is 3.3.2. This repository starts a new
development history. See [NOTICE.md](NOTICE.md) for attribution.
