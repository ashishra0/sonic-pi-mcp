# Research findings

Investigated 2026-11-30 against **Sonic Pi 5.0.0** (macOS 15 / Darwin 24.6, Apple Silicon),
its bundled Ruby 4.0.5, and SuperSonic v0.71.0 (the v5 audio engine that replaces scsynth).

Evidence labels used throughout:

| Label | Meaning |
|---|---|
| **Documented** | Stated in official Sonic Pi docs / tutorial |
| **Source-verified** | Read in the installed v5.0.0 source (`/Applications/Sonic Pi.app/Contents/Resources/app/server/ruby`) |
| **Runtime-verified** | Observed on the live runtime on this Mac with a throwaway OSC probe |
| **Unsupported** | Not possible through any interface found |
| **Unresolved** | Not yet determined |

## 1. Process architecture (v5)

```
Sonic Pi.app (Qt GUI)
  └─ daemon.rb  ── prints ports + token on stdout to the GUI, owns a kill switch
       ├─ "Sonic Pi - SuperSonic"   audio engine (replaces scsynth), TCP+UDP on one port
       └─ spider-server.rb          Ruby language runtime ("Spider"), UDP OSC API
```

* The GUI must send `/daemon/keep-alive` to the daemon or everything is torn down. **Source-verified**
  (`daemon.rb` kill switch). We are *not* the GUI, so we never send keep-alives; our lifecycle never
  extends or shortens Sonic Pi's.
* All ports are dynamic. Observed across three boots: spider `37161 → 38215 → 33471`. **Runtime-verified.**
  The cue port stayed 4560.
* Token: `@daemon_token = rand(-2147483647..2147483647)` — a **signed** int32 that **can be negative**
  (observed `-1122311793`). **Source- and runtime-verified.** A heuristic such as "token > 65535"
  would fail on ~50% of boots.

## 2. Runtime discovery

| Source | How | Status |
|---|---|---|
| Process arguments | `spider-server.rb -u <spider> <gui> <synth> <synth-send> <cues> <token>` visible in `ps` | Runtime-verified (macOS). Linux expected identical. Not available on Windows. |
| `~/.sonic-pi/log/gui.log` | Six `daemon_stdout: N` lines, order `daemon gui-listen spider scsynth osc-cues token` (`daemon.rb:266`) | Source- + runtime-verified. Rewritten each boot; **stale after Sonic Pi exits**. |
| `spider.log` "Ports:" line | Commented out in v5 (`spider-server.rb:147`) | **Unsupported in v5** |

Credentials are only trusted after a **handshake** (§4) succeeds.

## 3. Spider OSC API (UDP, 127.0.0.1)

Every endpoint takes the token as first arg; a wrong token is silently ignored except for a line in
`spider.log`: `Invalid token: 12345 - ignoring /run-code API call`. **Runtime-verified.**

| Address | Args | Notes |
|---|---|---|
| `/run-code` | token, code, [workspace], [silent 0/1] | Evaluates code as a new job. **Runtime-verified.** |
| `/stop-all-jobs` | token | Kills all jobs and flushes scheduled OSC/MIDI. **Runtime-verified** (scheduled ticks never arrived). |
| `/stop-job` | token, job id | Job ids are only reported to the GUI, so unusable for us. |
| `/ping` | token, id | Replies `/ack` **to the GUI port**, not to the sender. Unusable. **Source-verified.** |
| `/version`, `/start-recording`, `/stop-recording`, `/save-recording`, mixer… | token… | Replies go to the GUI port. |

**Key constraint (Source-verified):** every reply (`/ack`, `/error`, `/syntax_error`, `/run/started`,
`/log/*`) is sent to the fixed GUI port, which the Qt GUI has bound. An external client **cannot**
receive Sonic Pi's own acknowledgements. Every existing MCP implementation therefore reports
"sent" as if it were "played".

## 4. Execution acknowledgement (our design, runtime-verified)

Sonic Pi code is Ruby evaluated with the runtime as `self`, and `osc_send host, port, path, *args`
is public, documented API (since v3.0.0). We wrap user code:

```ruby
with_real_time { osc_send "127.0.0.1", <our_port>, "/sonic-pi-mcp/started", "<id>" } #__nosave__
begin #__nosave__
<user code>
with_real_time { osc_send ..., "/sonic-pi-mcp/evaluated", "<id>" } # <id>
rescue SonicPi::Stop # <id>
  raise # <id>
rescue Exception => __sonic_pi_mcp_e # <id>
  with_real_time { osc_send ..., "/sonic-pi-mcp/error", "<id>", e.class.name, e.message } # <id>
  raise # <id>
end # <id>
```

`<id>` contains a random per-process nonce. Every line after the user's code ends with it, so a user
heredoc cannot use one of our lines as its terminator. `with_real_time` makes acks independent of the
user-settable schedule-ahead time, and it cut confirmation latency from ~500 ms to ~30 ms on the
real runtime.

* `__spider_eval` subtracts leading lines containing `#__nosave__` from line numbers
  (`runtime.rb:1355`), so **error line numbers still match the user's code**. Source- and runtime-verified
  (`line=1` reported for a user line-1 error).
* `SonicPi::Stop < StandardError` (`runtime.rb:50`), so it must be re-raised before the generic rescue.
* Plain `osc_send` is scheduled at logical time + sched-ahead (≈0.5 s). The first experiments saw
  `started` arrive 0.49 s after send, hence `with_real_time`. Runtime-verified.
* Observed outcomes:
  * success → `started` then `evaluated`
  * runtime error at top level → `started` then `error(class, message)` — caught
    `SonicPi::StudioCurrentlyRebootingError` on a broken audio engine (runtime-verified)
  * syntax/preparse error → **nothing** is acked (the whole job fails to compile), but `spider.log` gets
    `[ruby-error] SyntaxError job=N line=L … buffer <workspace>, line L`
  * wrong token → nothing, `spider.log` gets `Invalid token: …`
* We give each request a unique workspace name so `spider.log` errors (including errors raised later
  inside `live_loop` threads: `buffer <ws>, line 3 - thread :live_loop_x`) can be correlated.
  Runtime-verified.

Semantics we can honestly claim: *started* = the code compiled and began evaluating;
*evaluated* = the top level ran to completion (live_loops are now running in their own threads).
We **cannot** observe that audio was audible.

* Compile-time quirks (runtime-verified): a missing `end` is reported as `line=0` against our wrapper's
  `begin`, and we map it to the user's last line. PreParser errors (`scale = scale(...)`) are reported as
  `line=0` with the real position in the text as `(line N)`, counted including our 2 prefix lines.
  A `[ruby-error]` block can straddle a millisecond boundary.

## 5. Live loop semantics (runtime-verified)

Re-running a buffer that redefines `live_loop :a` replaces its body at the next iteration with **no
restart**: the `tick` counter continued 3, 4, 5… with the new body. Loops not mentioned in the new code
(`:b`) keep running. This is the foundation for Phase 2 per-track updates.

## 6. Logs

* `~/.sonic-pi/log/spider.log` — runtime stdout incl. `[ruby-error]` blocks (v5 feature), invalid tokens,
  audio-engine (re)initialisation. Runtime-verified.
* `daemon.log`, `gui.log`, `supersonic.log` — boot info, device info.
* Audio engine health: v5 can boot with a broken engine:
  `Spider - reinit still incomplete after 4 retries - waiting for next device event`; success prints
  `Reinitialisation complete`. We hit this on the first boot; a restart fixed it. Runtime-verified.

## 7. Transport limits

* macOS `net.inet.udp.maxdgram = 9216`: any UDP datagram > 9216 B fails with `EMSGSIZE` unless the
  socket's `SO_SNDBUF` is raised. Raising it to 64 KiB allowed **60 KiB programs** to run.
  Runtime-verified. (Any client that doesn't do this silently can't send programs > ~9 KB.)
* OSC over UDP: no delivery guarantee; on loopback loss is extremely rare but possible.

## 8. Security-relevant facts

* Code is arbitrary Ruby with the user's privileges (`system`, backticks, `File`, sockets). Sonic Pi
  has no sandbox. **Source-verified.**
* Token is readable by any local user via `ps`; it gates the API but is not a secret from local users.
* The spider API port binds localhost; the cue port (4560) can be opened to the network by a GUI setting.
* Evaluating any string sent to the cue port would be remote code execution once remote OSC is
  enabled. We do not use the cue port.

## 9. Versions and OS differences

| Area | Status |
|---|---|
| Sonic Pi 5.0 macOS | Runtime-verified |
| Sonic Pi 4.x | Source knowledge only: same spider `/run-code` token API and gui.log format; no `[ruby-error]` log blocks → syntax errors report as *unconfirmed*. Unresolved at runtime. |
| Linux | Process-arg discovery expected to work (same `ps` output); Unresolved at runtime. |
| Windows | No `ps`; `gui.log` discovery only; Unresolved at runtime. |
| Recording (`/start-recording`, `/save-recording`) | Endpoints exist (Source-verified); completion is reported only to the GUI. Phase 4. |
| Synth/FX/sample metadata | Present in `lib/sonicpi/synths/synthinfo.rb` and the doc system; Phase 3. |

## 10. Unresolved

* Whether UDP packet reordering between `/stop-all-jobs` and a following probe can occur on loopback
  (we rely on order only for a "runtime responsive after stop" statement, never for correctness).
* Behaviour on Sonic Pi 4.x and on Linux/Windows at runtime.
