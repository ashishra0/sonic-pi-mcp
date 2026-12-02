# Execution plan

## Phase 1: MVP (done)

| # | Ticket | Acceptance | Status |
|---|---|---|---|
| T1 | Technical discovery and runtime experiments | RESEARCH.md with evidence labels | ✅ |
| T2 | Crate, CLI, config (fail fast), errors with stable codes | `CONFIG_INVALID` exit 2, unit tests | ✅ |
| T3 | Discovery: process args, gui.log, override | Real ps/gui.log fixtures parsed, negative tokens | ✅ |
| T4 | OSC protocol and ack wrapper | Round-trip and property tests; real line numbers preserved | ✅ |
| T5 | UDP transport: bounded waiters, 64 KiB datagrams | Routing, capacity, garbage and 60 KB tests | ✅ |
| T6 | Connection supervisor and handshake | States and stale-token handling, simulator tests | ✅ |
| T7 | spider.log parsing and engine health | Real log samples, including a block split across milliseconds | ✅ |
| T8 | 8 MCP tools with typed inputs, structured output, cancellation | Protocol tests over stdio against the real binary | ✅ |
| T9 | Simulated runtime and resilience suite | 23 scenario tests | ✅ |
| T10 | Real macOS run: melody, loops, hot-swap, errors, stop, restart | `tests/real_sonic_pi.rs` passing | ✅ |
| T11 | Independent engineering and security reviews and fixes | No open critical/high findings | see CHANGELOG |
| T12 | Docs, CI, Claude Code registration, demo | README install reproducible | ✅ |

## Phase 2: composition management (done)

Verified on Sonic Pi 5.0 (`real_composition_sync_quantization_and_recording`):

| Measurement | Result |
|---|---|
| Kick intervals at 120 BPM | 0.49–0.51 s |
| Hat off-beat phase error | ≤ 16 ms |
| Kick across a hat hot-swap | **no gap** |
| After `tempo_set 90` | 0.66 s intervals, phase error 13 ms |
| Section switch in real recordings | 6–20 kHz energy ×4.5 |
| `composition_stop` | stops only its own loops |

Design as built:

**Model is the source of truth; Sonic Pi code is derived.**

```
Composition { id, bpm, key, scale, sections[], tracks[], revisions[] }
Track { name, kind: synth|sample|raw, instrument, pattern, fx[], amp, muted, solo }
Section { name, bars, active_tracks[] }
```

* Each track becomes one `live_loop :<composition>__<track>` that syncs to a shared metronome
  `live_loop :<composition>__clock` (verified: redefining a loop hot-swaps it at its next iteration
  while the others keep playing, RESEARCH §5).
* `track_update` regenerates and runs **only that track's loop**. Mute, solo and sections set the
  track's `with_fx :level` amp to 0, so the loop keeps running and keeps phase. `track_remove`
  replaces the body with `stop`.
* `tempo_set` changes a shared `set :bpm` value that every loop reads with `use_bpm get(:bpm)`, so
  the change lands at loop boundaries.
* `section_transition` silences the tracks outside the section; each change lands at that loop's
  next iteration.
* `undo`/`redo` work on the revision list. Every change stores the model, not the code.
* Storage is JSON under the platform data dir (`~/Library/Application Support/sonic-pi-mcp`).
* Raw code escape hatch: a `raw` track holds user code verbatim inside its loop.
* Known limit: a tempo change lands at each loop's next iteration, so loops of *different lengths*
  can be out of phase for up to one iteration of the longest loop. Equal-length loops stay aligned
  (verified).

## Phase 3: music knowledge (done)

| # | Ticket | Acceptance | Status |
|---|---|---|---|
| K1 | Offline extraction with Sonic Pi's bundled Ruby (`src/knowledge/extract.rb`) | Real 5.0.0: 66 synths, 42 FX, 206 samples, 157 scales, 85 chords, 238 functions, no warnings, 0.3 s | ✅ |
| K2 | In-memory catalog cache keyed by the installation's `VERSION` | Second call < 50 ms | ✅ |
| K3 | Tools: list_catalog, get_parameters (consolidated in 0.1.0 from seven list/parameter tools), get_documentation, get_examples | Protocol test against a fake installation; real installation | ✅ |
| K4 | Name checks in `sonic_pi_validate` (unknown synth/FX/sample/scale/chord, reserved variable names) | Zero false positives on all 34 bundled examples | ✅ |
| K5 | Resources (guide, reference sheets, examples). The 6 genre prompts were removed in R3: genre guidance belongs in applications built on top | — | ✅ |

The extraction loads Sonic Pi's library files the same way Sonic Pi's own `doc.rb` generator does.
It never contacts the running app and runs with a cleared environment.

## Phase 4: audio feedback (done)

Built with `recording_start`/`recording_stop`/`recording_save` (Sonic Pi language functions, routed to
SuperSonic's JUCE recorder: a 24-bit WAV of the main mix) through the acknowledged run path, plus analysis
in Rust. Verified on the real runtime: recordings are not silent, and the tempo of a 90 BPM piece is
estimated as 90.7 BPM.

Original notes:

* Recording: spider `/start-recording`, `/stop-recording`, `/save-recording <path>` exist
  (source-verified). Completion is only reported to the GUI, so the server would poll for the
  file. Unresolved: whether SuperSonic's recorder writes WAV directly.
* Analysis in Rust on the WAV: RMS and peak, clipping counts, silence detection, spectrum (FFT),
  onsets (spectral flux), tempo (autocorrelation), pitch (YIN). Each result is a number with
  stated uncertainty.
* Honesty rule: these metrics give the agent signals (levels, clipping, silence, tempo drift). They
  do not tell it whether the music is good, and tool descriptions must say so.
