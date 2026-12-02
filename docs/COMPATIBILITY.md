# Compatibility

| Platform / version | Build | Simulator tests | Real Sonic Pi | Notes |
|---|---|---|---|---|
| macOS 15 (Darwin 24.6), Apple Silicon, Sonic Pi **5.0.0** | ✅ local | ✅ local | ✅ **runtime-verified** | Discovery from process args |
| macOS Intel | CI only | CI only | ❌ unverified | Same code paths |
| Linux (x86_64) | CI configured | CI configured | ❌ unverified | Process args expected to match macOS; set `--sonic-pi-app` for syntax validation |
| Windows | CI configured | CI configured | ❌ unverified | No process scan, so discovery uses `gui.log` (re-verified every 10 s) |
| Sonic Pi 4.x | n/a | n/a | ❌ unverified | Same `/run-code` API and gui.log format, per source knowledge. No `[ruby-error]` log blocks, so syntax errors show up as `unconfirmed` |
| Sonic Pi ≤ 3.x | n/a | n/a | ❌ unsupported | Different boot and auth model |

"CI configured" means the GitHub Actions matrix is written but has not been run yet, because the
repository has not been pushed.

## MCP clients

| Client | Status |
|---|---|
| Claude Code (stdio) | ✅ verified: registered (user scope), health check connects, and tools called from an in-session headless run (status, knowledge, validate, recording refusal) |
| Raw JSON-RPC over stdio (test harness) | ✅ verified (local test suite) |
| Codex CLI 0.172 | `codex mcp add` syntax verified; end-to-end session not run |
| Cursor | Not tested (standard stdio config) |

## Capability matrix

| Capability | Status |
|---|---|
| Run code with confirmed start and completion | Runtime-verified |
| Top-level runtime errors with class, message and line | Runtime-verified |
| Syntax errors with line and parser message | Runtime-verified (Sonic Pi 5) |
| Errors inside live_loop threads (via logs) | Runtime-verified |
| Hot-swapping live_loops | Runtime-verified |
| Stop all | Runtime-verified (confirmed by a follow-up probe) |
| Restart and port/token change recovery | Runtime-verified |
| Broken audio engine detection | Runtime-verified (observed in the wild) |
| Programs up to 60 KB | Runtime-verified |
| Stopping a single job | Unsupported (job ids only go to the GUI) |
| Knowing that audio is audible | Unsupported |
| Recording / WAV export | Runtime-verified: async engine-level recording, progress, watchdog, survives stop-all, orphan recovery |
| Recording interruption recovery | Runtime-verified: graceful quit and hard `kill -9` of the engine (header repaired) |
| Audio analysis (levels, spectrum, onsets, tempo, pitch) | Unit-verified on synthetic signals; tempo verified on a real recording |
| Composition sync: hot-swap without gaps, tempo change, sections, per-composition stop | Runtime-verified with timestamped events |
| Synth/FX/sample/scale/chord/function knowledge | Verified against the real 5.0.0 installation (macOS layout). Linux/Windows install layouts assumed (`app/server/...`), unverified |
| Programs up to 4 MiB (via `run_file`) | Runtime-verified at 238 KB, including error line numbers |
| Reproducibility (same code + seed) | Runtime-verified: identical note sequences |
| 60-minute recording under load | Runtime-verified: 3600.1 s, valid WAV, server responsive (≤ 85 ms), no timing or memory trend |
| Name validation (no false positives) | Verified on all 34 bundled examples |
