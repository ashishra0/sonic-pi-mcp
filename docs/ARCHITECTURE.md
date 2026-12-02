# Architecture

```
MCP client (Claude Code, Codex, Cursor)
    │  JSON-RPC over stdio (stdout = protocol only; all logs → stderr)
src/mcp/            rmcp ServerHandler + 8 tools. Thin: map input → service call → CallToolResult
    │
src/sonic_pi/mod.rs SonicPi service: status, discover, run, stop, validate, logs, reconnect, doctor
    │
    ├─ connection.rs   Connection supervisor: state machine, credential cache, handshake
    ├─ discovery.rs    Find spider port + token (override → process args → gui.log)
    ├─ protocol.rs     OSC encode/decode, ack-wrapping of user code, probe code
    ├─ transport.rs    One UDP socket: send (64 KiB SO_SNDBUF) + ack receiver task + bounded waiter map
    ├─ logs.rs         spider.log tail/parse: [ruby-error] blocks, invalid-token lines, engine health
    ├─ validate.rs     Input limits, policy guard rail, Ruby syntax check via Sonic Pi's bundled Ruby
    └─ diagnostics.rs  `doctor` checks
src/knowledge/      Catalog from the installed Sonic Pi (bundled Ruby + extract.rb), cached per VERSION;
    └─ check.rs        name checks for validate
src/composition/    Phase 2: model.rs (model → generated loops, diff), mod.rs (Studio: revisions, live sync, JSON files)
src/audio/          Recording (R1/R2): engine-level, async, watchdog, orphan recovery; wav.rs header repair; analysis.rs (frozen)
src/sonic_pi/engine.rs  SuperSonic TCP client (length-prefixed OSC, reply acks)
src/mcp/resources.rs  guide, reference sheets, examples
    │
Sonic Pi spider runtime (UDP /run-code, /stop-all-jobs)  ──osc_send──▶ our ack socket
```

## Lifecycle independence

The MCP server never starts, stops, keeps alive or depends on Sonic Pi. Nothing in startup touches
Sonic Pi: `initialize` and `tools/list` succeed with Sonic Pi closed. Each tool call that needs the
runtime calls `Connection::ensure_ready()`, which re-runs discovery (cheap: one `ps` call or a log
read) and only re-handshakes when the runtime fingerprint (pid, port, token) changed or the last
attempt failed. A restart therefore shows up as a new fingerprint on the next call: cached credentials
are discarded, the new runtime is handshaked, nothing is replayed.

## Connection states

| State | Meaning |
|---|---|
| `undiscovered` | No attempt yet (fresh server) |
| `discovering` / `connecting` / `reconnecting` | Transient, held only inside a refresh. Tools snapshot after the refresh, so in practice you see them only if a refresh was cancelled midway |
| `ready` | Handshake succeeded, audio engine not reported broken |
| `degraded` | Handshake succeeded but `spider.log` says the audio engine failed to initialise |
| `unavailable` | No runtime found, or handshake failed (with reason + error code) |

Refreshes are serialised by an async mutex. State reads use a short std mutex and never block on I/O.
If the transient states turn out to be noise, collapsing them into `unavailable` is a safe simplification
(engineering review, finding 8).

## Execution confirmation

See RESEARCH.md §4. `sonic_pi_run` returns one of:

| status | confirmed | Meaning |
|---|---|---|
| `completed` | yes | Code compiled, top level finished (live_loops keep running) |
| `running` | yes | Code started; top level still evaluating when the wait ended |
| `error` | yes | Sonic Pi reported a Ruby syntax/runtime error (class, message, line) |
| `unconfirmed` | no | Sent, but no acknowledgement. **Never retried automatically.** |

`rejected` failures (invalid input, policy) happen before anything is sent.

## Engine boundary

The only engine today is Sonic Pi, so there is no `MusicEngine` trait yet: the MCP layer talks to one
concrete `SonicPi` service with engine-neutral method names and result types. When a second engine
appears, extracting a trait from that service is a mechanical change confined to `src/mcp/`.

## Future phases (designed, not built)

See EXECUTION.md for Phase 2 (composition model: composition → generated per-track `live_loop`s,
relying on the verified hot-replace semantics), Phase 3 (knowledge from `synthinfo.rb` / doc system),
Phase 4 (recording via `/start-recording` + analysis).
