# Testing

```sh
cargo fmt --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-features          # unit + simulator + MCP protocol (no Sonic Pi needed)
cargo audit
```

## Layers

| Suite | What | Needs Sonic Pi |
|---|---|---|
| unit (`src/**`) | Parsers (with real log/ps samples), OSC codec, wrapper, transport routing and bounds, config validation, policy. Property tests: parsers and decoder never panic, ack round-trip | No |
| `tests/runtime_sim.rs` | Service behaviour against the simulated runtime (`tests/support/mod.rs`) | No |
| `tests/recording_sim.rs` | Recording lifecycle against a simulated SuperSonic engine (TCP, placeholder header, progressive writes): progress, watchdog, stop-all independence, crash/restart/engine-only crash, orphan recovery, refusals | No |
| `tests/composition_sim.rs` | Compositions (diff pushes, undo/redo, rollback, resync, save/load, tampered files) and recording against the simulator, which writes a WAV on `recording_save` | No |
| `tests/mcp_protocol.rs` | Spawns the real binary and speaks JSON-RPC over stdio. Every stdout line must parse | No |
| `tests/real_sonic_pi.rs` | `#[ignore]`d. Plays real audio (the knowledge test only reads the installation) | **Yes** |

Knowledge tests: unit tests use `tests/fixtures/catalog.json`, a trimmed real extraction. The protocol
test builds a fake installation whose "bundled Ruby" is a shell script that prints that fixture (Unix
only). The real test checks the extraction, and runs the name checker over every
bundled example to catch false positives.

## The simulator

It reproduces the observed Sonic Pi 5.0 behaviour: token checks with the `Invalid token` log line,
replies to the `osc_send` acks in submitted code, `[ruby-error]` blocks split across a millisecond
boundary like the real log, and `gui.log` discovery. Markers in the submitted code inject faults:
`SIM_DROP`, `SIM_SYNTAX`, `SIM_EOF`, `SIM_PREPARSE`, `SIM_RAISE`, `SIM_SLOW`, `SIM_DELAY`, `SIM_JUNK`, `SIM_DUP`. It can
restart on a new port, restart on the same port with a stale `gui.log`, be killed, or stop answering
probes.

Scenarios covered: unavailable at start, launched after the server, completed / running / runtime
error / syntax error, packet loss (unconfirmed, never retried), delayed acks, malformed and duplicate
responses, restart with a port change (no replay), stale token (reported as not run), unresponsive
runtime, five kill and relaunch cycles, stop confirmation, input and policy rejection, 20 KB+
programs, 24 concurrent runs, 300 sequential runs on one handshake, log filtering, broken audio
engine reported as `degraded`. Protocol tests cover initialize with Sonic Pi closed, tools/list,
unknown method or tool, malformed arguments, malformed JSON, 12 concurrent calls, cancellation,
clean shutdown on stdin close, and logging to stderr only.

## Real runtime (macOS)

```sh
# Sonic Pi open; plays a melody, loops and errors, then stops
cargo test --test real_sonic_pi -- --ignored --test-threads=1 --nocapture real_runtime_end_to_end
# also quits and relaunches Sonic Pi with the MCP server still connected
SONIC_PI_MCP_TEST_RESTART=1 cargo test --test real_sonic_pi -- --ignored --test-threads=1 --nocapture
```

Simulated results show that our logic is correct for the behaviour we modelled. Only the real suite
shows that the model matches Sonic Pi. The first real run found a block-timestamp difference the
simulator had not modelled. It was fixed in both the code and the simulator.

## Last recorded results (2026-11-30, macOS 15, Sonic Pi 5.0.0)

See CHANGELOG.md for counts. All suites passed: 111 automated (unit, runtime/composition/recording simulators, protocol) and 9 real (end-to-end, restart, bundled-Ruby validator, knowledge, composition sync, recording lifecycle, recording crash, large program + reproducibility, soak). The soak runs 60 min by default: `SONIC_PI_MCP_SOAK_SECONDS=3600 cargo test --test real_sonic_pi -- --ignored --nocapture real_soak`. The hard engine-kill variant runs with `SONIC_PI_MCP_TEST_RESTART=1 SONIC_PI_MCP_TEST_HARD_KILL=1`.

### Open issue: one intermittent restart-test failure

On 2026-11-30 at 18:05, one run of `real_runtime_survives_sonic_pi_restart` timed out waiting for
`ready` after Sonic Pi had relaunched and booted normally. The server logs were not captured and the
Sonic Pi logs were overwritten by the next boot. The following 5 runs all passed in about 8 s. One
of them ran in the original order, after the end-to-end test. The cause is unknown. The real tests
now write server debug logs to `$SONIC_PI_MCP_TEST_LOG`, so a recurrence can be diagnosed.
