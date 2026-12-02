# AGENTS.md

Guidance for AI agents working **on** this repository. (Agents *using* the server get
their instructions from the MCP `initialize` response; see `INSTRUCTIONS` in src/mcp/mod.rs.)

## Scope
An engine-generic MCP server for Sonic Pi: reliable execution, diagnostics, knowledge of the installed
version, and long-form recording. Keep it that way:
- No genre, style or business logic. Musical taste belongs in applications built on top.
- Every new capability needs a concrete, engine-level requirement. Prefer fewer, sharper tools.
- The composition model (src/composition) and musical analysis (src/audio/analysis.rs) are frozen:
  fix bugs, don't extend.
- Reliability evidence and known risks: docs/RELIABILITY.md.

## Ground rules
- stdout is the MCP protocol in `serve`. Never `println!` outside `src/cli.rs` non-serve commands; log with `tracing` (stderr).
- No `unwrap`/`expect`/indexing that external input can reach (OSC packets, logs, `ps`, tool args). Tests may unwrap.
- Never log, serialize or return the Sonic Pi token. `Endpoint`'s `Debug` redacts it; use `EndpointInfo` for output.
- Never add automatic retries of `/run-code`. Ambiguous = `unconfirmed`.
- Every wait has a timeout; every collection that grows from external input has a bound.
- Error codes in `src/error.rs` are a public contract: add, never rename.

## Before committing
```sh
cargo fmt --check && cargo clippy --all-targets --all-features -- -D warnings && cargo test --all-features
```
If you changed protocol, discovery or log parsing, also run the real suite with Sonic Pi open
(docs/TESTING.md) and update the simulator if Sonic Pi behaved differently from it.

## Map
See docs/ARCHITECTURE.md. Research evidence for every Sonic Pi behaviour we rely on: docs/RESEARCH.md.
