# Contributing

Thanks for helping make Sonic Pi easier to drive from AI agents.

## Ground rules
Read [AGENTS.md](AGENTS.md). The short version:
- **Reliability first.** Report what Sonic Pi actually did. Never automatically retry `/run-code`: ambiguity is `unconfirmed`.
- **stdout is the protocol.** Log with `tracing` (stderr) only.
- **No panics on external input**: OSC packets, logs, `ps` output, tool arguments.
- **The token never leaves the process**: not in logs, errors or tool output.
- **Engine-generic.** No genre or style logic; error codes in `src/error.rs` are a public contract.

## Development
```sh
cargo fmt --check && cargo clippy --all-targets --all-features -- -D warnings && cargo test --all-features
```
The default suite uses a simulated Sonic Pi, so it needs no installation. Changes to protocol,
discovery, log parsing or recording also need the real suite (Sonic Pi open, audio is produced):
```sh
cargo test --test real_sonic_pi -- --ignored --test-threads=1
```
See [docs/TESTING.md](docs/TESTING.md). If real Sonic Pi behaves differently from the simulator,
fix the simulator in the same change.

## Platform reports wanted
Verified so far: macOS (Apple Silicon) with Sonic Pi 5.0.0. Linux and Windows reports are very
welcome. Run `sonic-pi-mcp doctor` and the real suite, then open an issue with the output.

## Licence
By contributing, you agree that your contribution is dual-licensed under MIT or Apache-2.0, like the
rest of the project.
