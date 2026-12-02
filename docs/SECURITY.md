# Security

## Summary

**`sonic_pi_run` executes arbitrary Ruby with your user's privileges.** Sonic Pi has no sandbox, and
neither does this server. Approving a `sonic_pi_run` call is the same as running a script. The
host-access filter catches mistakes and obvious misuse. It is **not** a security boundary.

## Assets

* Your files and credentials.
* The microphone (Sonic Pi can open audio inputs).
* Network egress.
* Your hearing and your speakers.
* The availability of your Sonic Pi session.
* The integrity of what the agent is told.

## Trust boundaries

| Boundary | Trust |
|---|---|
| Human → MCP client approval | **The only real boundary** |
| Agent → server (stdio) | Agent text is untrusted input |
| Server → Sonic Pi (loopback UDP + token) | The token can be read by any local user via `ps`. Sonic Pi itself does not protect it |
| Sonic Pi → ack socket (loopback UDP) | Unauthenticated. Acks are advisory |
| `spider.log` → agent | Untrusted text: running code can write to it |
| Launch config and env (`SONIC_PI_APP`, `SONIC_PI_HOME`, flags) | Fully trusted. Whoever controls it already controls what runs |

## Attackers and mitigations

| Attacker | What they can do | Mitigations | Residual |
|---|---|---|---|
| Mistaken or prompt-injected agent | Submit harmful Ruby | Per-call approval; filter; 32 KiB code cap; 30 s wait cap; instructions tell the agent not to evade the filter | **Full code execution if you auto-approve `sonic_pi_run`** |
| Malicious repo supplying `.mcp.json`/env | Turn the filter off, point the validator at another binary | Unrestricted mode logs a warning and appears in `status`; validator runs with a cleared environment | Equivalent to running their code |
| Another process with your uid | Anything (it is you) | None needed | — |
| Another local user | Run code in *your* Sonic Pi using the token from `ps` (Sonic Pi's design); spray UDP at the ack socket | Discovery ignores runtimes owned by other uids; request ids carry a random per-process nonce, so acks can't be forged blindly; nested OSC bundles are rejected before decoding (a nested bundle previously crashed the server); ack strings capped at 1000 chars, datagrams at 8 KB | Sonic Pi's own token model; prefer single-user machines |
| Remote network | Nothing | Stdio only, no HTTP. The UDP socket binds 127.0.0.1 and only sends to 127.0.0.1. The cue port is not used | Code you run can still use the network (see bypasses) |

## Knowledge extraction

The knowledge tools run Sonic Pi's bundled Ruby on Sonic Pi's own library files, from the installation
chosen by `--sonic-pi-app` (trusted launch config), with a cleared environment and a 30 s timeout. No
user or agent text reaches that process. Example reads are matched against the directory listing, so
ids cannot traverse paths.

## Compositions and recordings

* Track bodies go through the same input limits and host-access filter as `sonic_pi_run`, plus the
  name checks. Composition, track and section names are restricted to `[a-z0-9_]`, and synth,
  effect and option names to identifier characters, so they cannot inject Ruby into the generated code.
* Saved composition files can be edited outside the server, so loading re-validates every name and
  number. All code is still filtered when played.
* Recording names are restricted to `[a-z0-9_-]`, and files are only ever written inside the server's
  recordings directory. `audio_analyze` only opens files there (matched against the listing). At most
  50 recordings are kept.
* Orphan recovery only touches a recording whose marker points inside our recordings directory and
  whose owner process is dead.
* The audio engine's recording commands have no token (Sonic Pi's design): any local process can start
  or stop the single engine recorder.

## Known filter bypasses (non-exhaustive)

Each of these gets past the filter today. They are listed so nobody mistakes it for a sandbox.

* Reaching classes without naming them: `$stdout.class.popen("id")` and `$stdout.class.read("/etc/passwd")`.
* Building names at runtime: `method(("sys"+"tem").to_sym).call("id")`, `binding.receiver.method("ev"+"al")`.
* Sonic Pi's own DSL: `run_code "..."` evaluates a string, and `osc_send "remote.host", ...`
  sends data off the machine.
* Recording: `recording_save "/any/path"` overwrites a file.
* `Thread`, `Marshal`, `Gem`, `RbConfig`, `Signal`, `instance_exec`, `define_singleton_method`.

Growing the denylist will not make it safe. Keep it small and honest.

## Other residual risks

* **Loud audio.** Amplitude warnings only cover literal `amp:` values and `set_volume!`. Sonic Pi's
  mixer limiter is the real protection. Keep your volume low when experimenting.
* **Runtime hangs.** Code such as `loop {}`, memory blow-up or thread spam affects Sonic Pi. The only
  remedies are `sonic_pi_stop` or restarting Sonic Pi.
* **Music keeps playing after the server exits.** This is by design, so there is no dead-man stop.
* **Advisory acknowledgements.** User code runs in the same interpreter as the acks, so it can send
  its own. The wrapper tags every line after the user's code with the nonce, so a heredoc can't
  swallow the acks, and it rescues `Exception`.

## Guidance

1. Do not auto-approve `sonic_pi_run`. Read-only tools (`status`, `discover`, `logs`, `doctor`,
   `validate`) are low risk.
2. Do not enable `--allow-unrestricted-ruby` / `SONIC_PI_MCP_ALLOW_UNRESTRICTED_RUBY` while
   untrusted content (web pages, unknown repos) is in the agent's context.
3. Pass `--token` through the `SONIC_PI_TOKEN` env var, not argv (argv is visible in `ps`). You
   should rarely need it at all.
4. Prefer single-user machines. On shared machines Sonic Pi's token is visible to other users.

## Reporting

Please report vulnerabilities privately to the maintainer. Do not open a public issue.
