# Decisions

Lightweight ADRs. Newest last.

### D1. Talk to the spider API with the GUI's token, not the cue port
The `/run-code` endpoint on the spider port is how the official GUI runs code. The alternative,
a runner buffer that `eval`s anything sent to the cue port, needs manual setup and is unsafe because
the cue port may be network-exposed. We use the token-gated API and never touch the cue port.

### D2. In-band acknowledgements through `osc_send`
Sonic Pi sends replies only to its GUI's port (RESEARCH §3). We wrap the user's code with public
`osc_send` calls back to our own socket and use `#__nosave__` so line numbers stay correct
(RESEARCH §4). This is the only way we found to distinguish "sent" from "ran" without patching
Sonic Pi.

### D3. `spider.log` as the second evidence channel
Compile errors produce no ack at all, so we read Sonic Pi 5's `[ruby-error]` blocks, which are
tagged with a per-request workspace name. A wrong token is detected from the exact
`Invalid token: <our token>` line, so another client's mistakes are never attributed to us.

### D4. Discovery order: override → process args → gui.log; always handshake
Process arguments only show *running* runtimes, so they are authoritative. `gui.log` works on every
OS but goes stale. Neither is trusted until a probe has round-tripped.

### D5. No background supervisor task; refresh on demand
Every call re-runs discovery (one `ps` call, about 10–30 ms) and re-handshakes only when the
fingerprint changes. This notices launches and restarts on the next call, with no polling task to
leak or cancel. Sources without a pid are re-verified at most every 10 s.
*Revisit* if we add push notifications (e.g. MCP resource subscriptions for status).

### D6. Never auto-retry an unacknowledged run
UDP plus a live music engine means that a resend could play twice. `unconfirmed` is returned with
explicit guidance, and the connection is re-verified on the next call. A send *error* is definitive
(nothing left the socket), so it is reported as `TRANSPORT_ERROR`.

### D7. Policy guard rail on by default, described as a guard rail
A blocklist of host-access identifiers catches agent mistakes and obvious misuse. It is documented
everywhere as **not a sandbox**. `--allow-unrestricted-ruby` turns it off.

### D8. No output schemas on tools
Failures return `structuredContent` shaped as `{error: {...}}`, while successes return the tool's
report. A declared `outputSchema` would have to cover both. To keep clients that validate output
strictly from rejecting error results, shapes are documented in the tool descriptions and README
instead. *Revisit* when MCP clients handle error-result schemas consistently.

### D9. rmcp without default features
rmcp's default `chrono` feature pulls in RUSTSEC-2026-0543. We enable only `server`,
`transport-io`, `macros` and `schemars`.

### D10. No `MusicEngine` trait yet
There is one engine. The `SonicPi` service has engine-neutral operations. A trait gets extracted
when a second engine exists (ARCHITECTURE.md).

### D11. Raise `SO_SNDBUF` to 64 KiB
macOS limits UDP datagrams to 9216 bytes by default. Without this change, programs over about 9 KB
fail. The code limit is 32 KiB by default and 60 000 bytes at most.

### D12. Leave music playing on server exit
Lifecycles are independent: if the MCP client quits, the user's performance keeps going. Use
`sonic_pi_stop` to stop it.

### D13. License: MIT OR Apache-2.0 (provisional)
This is the Rust ecosystem default and compatible with Sonic Pi (MIT) and all referenced
implementations. **Pending owner confirmation before publishing.**

### D14. Acks are sent `with_real_time`
Plain `osc_send` waits for the schedule-ahead time, which user code can change globally. Sending
acks in real time removes that dependency and the 0.5 s handshake cost (engineering review, M2).

### D15. Unguessable request ids and hardened ack decoding
A random per-process nonce in every id means other local processes can't blindly forge acks. Nested
OSC bundles are rejected before `rosc` decodes them, because a nested bundle crashed the server by
stack overflow (security review, M2/M3). Runtimes owned by other uids are ignored.

### D16. Anything logged for our workspace before `started` = rejected, not unconfirmed
Syntax errors, PreParser errors and our own rejected token are all definitive "did not run". Only
true silence is `unconfirmed` (engineering review, H1).

### D17. Knowledge comes from the installation, not hand-written lists or the runtime
Sonic Pi's bundled Ruby loads `synthinfo.rb`, `scale.rb`, `chord.rb` and the language doc system
offline (as Sonic Pi's `doc.rb` does) and prints JSON. This matches the installed version exactly,
works with Sonic Pi closed, and never adds jobs to the user's running session. The alternative was a
probe job that sends ~0.8 MB back over UDP in chunks, which needs the app running and is fragile.

### D18. Name checks only look at literal symbols, and any finding marks code invalid
`use_synth :x`, `with_fx :x`, `sample :x`, `scale(_, :x)`, `chord(_, :x)` and preparser-reserved
variable names all fail at run time in Sonic Pi, so a finding means the code will not work. Names
held in variables are not followed. Verified with zero false positives on Sonic Pi's 34 bundled examples.

### D19. Compositions generate one namespaced live_loop per track and push diffs
`:<composition>__<track>` loops sync to `:<composition>__clock` on creation. Tempo, root and mode
live in time-state (`set`/`get`), so changing them is a three-line `set` with no loop redefinition.
Every edit diffs the generated loops against what is playing and sends only the changed ones. When
Sonic Pi rejects the code the edit is rolled back. When it is unconfirmed, sync becomes `unknown`
until `composition_play`.

### D20. Mute/solo/sections via a level effect, not by removing loops
A silenced loop keeps running, so unmuting is sample-accurate and nothing has to re-sync. The cost
is CPU for silent loops, which is acceptable at ≤ 32 tracks.

### D21. Recording through Sonic Pi's own functions, measured in Rust
`recording_start/stop/save` run through the acknowledged run path, so every step is confirmed and
errors such as "audio engine rebooting" surface. The analysis is ~300 lines with a small built-in
FFT: one extra crate (`hound`, WAV I/O) instead of a DSP stack. Only the server's own recordings can
be analysed, which avoids becoming a file-reading oracle.

### D22. Record through the audio engine, not the spider (supersedes the recording part of D21)
Sonic Pi's spider `recording_*` functions write to a temp dir and then move the file. For hour-long
files, a move across volumes is a full copy, and the OS may clean the temp dir. Like Sonic Pi's own
`headless-record.rb`, we send `/supersonic/record/start|stop` to SuperSonic over TCP (UDP was ignored).
These calls are acknowledged, written straight to the destination, and do not depend on the spider.
The lifecycle is asynchronous with a watchdog. The engine writes at a constant rate even in silence,
so a stalled file is a reliable crash signal. This matters because the spider survives an engine crash
unchanged. An `active.json` marker plus an owner-pid check lets a restarted server close an orphaned
recording without touching another live session's.

### D23. Large programs go through a file and `run_file`
One UDP datagram caps a program at ~60 KB. Above ~55 KB (wrapped), the server writes the wrapped
program to `<data-dir>/programs/<request-id>.rb` and sends `run_file '<path>'`. Sonic Pi evaluates
it as a normal Run (`__spider_eval` with the path as workspace), so acks, `#__nosave__` line numbers
and log correlation (workspace = path ending in the request id) are unchanged. The file is deleted
after the run. Splitting Ruby code across several datagrams would need a Ruby parser and would
change the program's semantics.
