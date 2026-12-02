# Reliability evidence

What has been verified against a real Sonic Pi 5.0.0 (macOS, Apple Silicon), and the known risks.
The test code is in `tests/real_sonic_pi.rs` (run it with Sonic Pi open; see TESTING.md).

## Verified behaviours

| Capability | Status | Evidence |
|---|---|---|
| Long-form recording | ✅ Verified | `recording_start/status/stop`: TCP to SuperSonic with reply acks, written directly to the destination, progress from file size, `max_seconds` watchdog (≤ 4 h), free-disk check, one recording at a time. Real runtime: progress 2.0 s at 2 s; survives `stop-all-jobs`; watchdog stopped at 6.23 s for `max_seconds` 6 |
| Interrupted-recording recovery | ✅ Verified | Real runtime: graceful quit → `interrupted`, the engine finalised the header itself. **Hard `kill -9` of the engine** → `interrupted`, header repaired, readable WAV (3.03 s). The spider survives an engine crash with the same pid/port/token, so the watchdog detects crashes from file growth: the engine writes ~288 KB/s even in silence (verified 15 s idle). An orphaned recording from a dead server process is found and stopped on the next start (real runtime) |
| Recording provenance | ✅ Verified | Each recording returns Sonic Pi version, the runs sent while recording (time, request id, FNV-1a code hash, status), Sonic Pi runtime errors during the take, and the format |
| Large programs (> 55 KB) | ✅ Verified | Wrapped programs over ~55 KB are written to `<data-dir>/programs/<id>.rb` and started with an acknowledged `run_file` (a normal Sonic Pi Run). Limit 4 MiB, default 256 KiB. Real runtime: a 238 KB program (6000 `define`s) ran confirmed in 0.3–0.5 s; an error on its last line was reported at line 18002 exactly |
| 60-minute soak | ✅ Verified | A real 60-minute take of a 9-layer piece (`SONIC_PI_MCP_SOAK_FILE`), with live hot-swaps during the take. Results: 3600.1 s recorded (1.04 GB WAV, engine-finalised, valid 24-bit/48 kHz); status latency ≤ 85 ms throughout; inter-loop phase error 19–27 ms every minute, with no trend (OSC arrival precision); spider heap 151 k → 163 k with no growth trend; 2 engine `DRIFT` log lines with no measurable effect. Full-file ffmpeg check: no clipping, true peak −7.2 dBFS, −26.4 LUFS integrated |
| Reproducibility | ✅ Verified | Real runtime: the same program and seed, run twice, produced **identical note sequences** at the top level and inside a `live_loop`. Timing matched within the measurement's precision (OSC arrival, worst 32 ms difference between intervals); audio sample timing is not measured by this method |
| Claude Code end-to-end | ✅ Verified | A headless Claude Code session (subscription login) called `sonic_pi_status`, `get_synth_parameters` (now `get_parameters`), `sonic_pi_validate` and `recording_start` with correct results; `recording_start` was correctly refused with BUSY because the soak test held the engine |

## Known risks: long-running sessions and recording

| Risk | Evidence | Mitigation |
|---|---|---|
| Real-time rendering only: a 60-min render takes 60 min, and speakers play throughout (muting the master mutes the recording) | Source- + runtime-verified | Schedule renders; use OS-level output mute or switch the output device (unverified whether that keeps the tap, to test); prevent machine sleep (e.g. `caffeinate`) |
| Agent or session interruption during a render | Client timeouts, rate limits | Recording owned by the server, not the call; provenance metadata to resume or verify |
| Sonic Pi crash or restart mid-render | Restart detection exists; header behaviour runtime-verified | Header repair; mark `interrupted`; never silently treat it as complete |
| Server process dies while the engine keeps recording | Engine recording is independent (runtime-verified) | Watchdog plus orphan detection on server start; document manual stop |
| Disk exhaustion (~1 GB/h; RIFF 4 GiB cap ≈ 4.1 h at 24-bit/48 kHz stereo) | Arithmetic from the verified 288 KB/s | Free-space precheck; refuse > 4 h; convert to FLAC after the render |
| Timing drift over long sessions | Engine `DRIFT … +105 ms` log line observed | Soak test (passed); if it is audible, investigate SuperSonic options before committing to long single-take renders |
| Programs above the 60 KB datagram limit | macOS UDP + SO_SNDBUF verified up to 60 KB | `run_file` for large programs |
| Generated arrangements with Ruby errors late in a 60-min piece (e.g. bar 900) | Errors inside loops surface only in logs (runtime-verified) | Preview runs; `sonic_pi_logs` by request id during the render; `recording_status` reports new runtime errors |
| Non-determinism from `rand` without a seed or from timing-dependent code | Source: seed 0 per run | Always set `use_random_seed` |

## Engine experiments (2026-11-30, Sonic Pi 5.0.0)

| Experiment | Result |
|---|---|
| `/supersonic/record/start` over UDP from an external client | Ignored: no `supersonic.log` entry, no file |
| Same over TCP (4-byte length framing, as Sonic Pi's own TCP client) | `start.reply`, file written at the destination, `stop.reply` |
| File size during recording | 0.42 → 0.71 → 1.01 MB after 1/2/3 s (≈ 288 KB/s); header `riff_len=8, data_len=0` until stop, then correct |
| `/stop-all-jobs` during recording | Recording continued (file kept growing) |
| `/mixer-output-volume 0` during recording | Recording RMS −22.8 dBFS (normal) → digital silence (muted) |
| Composition sync (`real_composition_sync_quantization_and_recording`) | Hot-swap no gap; phase error ≤ 16 ms; 90 BPM tempo estimated 90.7 from a real recording |
| Recording while nothing plays | File grows at ~288 KB/s for 15 s of silence: the engine does not pause while recording |
| Engine replies (TCP) | start ok `[1, path]`; bad path `[0, "unsupported format/bitDepth (or unwritable path): wav/24"]`; busy `[0, "already recording"]`; idle stop `[0, "not recording"]`; recording continues after the TCP connection closes |
| `kill -9` of SuperSonic mid-recording | Spider stays up (same pid/port/token); file frozen with placeholder header; repaired by the server to a readable WAV |
