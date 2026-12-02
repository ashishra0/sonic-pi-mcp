# Troubleshooting

Start with `sonic-pi-mcp doctor`. Each failing check suggests a fix.

| Symptom | Cause | Fix |
|---|---|---|
| Client shows `CONNECTION_CLOSED` / "Failed to connect" | The server binary path is wrong, or something wrote to stdout | `claude mcp get sonic-pi` and check that the command exists. Run `sonic-pi-mcp version`. This server never writes logs to stdout |
| `SONIC_PI_NOT_RUNNING` | Sonic Pi is closed or still booting | Start Sonic Pi, wait for the window to finish loading, then retry. The next call reconnects automatically |
| `HANDSHAKE_FAILED` | Sonic Pi is booting, frozen, or the port in gui.log is stale | Wait and retry `sonic_pi_reconnect`, or restart Sonic Pi |
| `STALE_CREDENTIALS` | Sonic Pi restarted and rejected an old token | Nothing ran. Retry: the server rediscovers on the next call |
| `status: degraded`, audio engine `failed` | Sonic Pi 5 gave up initialising audio (`reinit still incomplete` in spider.log). Seen right after boot | Quit and relaunch Sonic Pi. Check the output device in Sonic Pi's audio preferences |
| `RubyRuntimeError: StudioCurrentlyRebootingError` | The audio engine is reinitialising after a device change | Wait a few seconds. If it persists, see `degraded` above |
| Run returns `unconfirmed` | No acknowledgement from Sonic Pi (lost packet, frozen runtime, or an older Sonic Pi without error logs) | Don't resend straight away. Check `sonic_pi_status` and `sonic_pi_logs` with the `request_id`, or ask what you can hear |
| Run returns `running` | The top level is still evaluating (sleeps outside live_loops) | Normal. Pass a larger `wait_seconds` (≤30) if you want `completed` |
| `POLICY_VIOLATION` | The code uses host APIs (`File`, `system`, `require`, …), possibly only in a comment | Rewrite with Sonic Pi functions. Only if you really need it, start with `--allow-unrestricted-ruby` |
| `INVALID_INPUT: code is N bytes` | Code is over `--max-code-bytes` (default 256 KiB) | Raise it (up to 4 MiB) or split the program. Large programs are sent via a file automatically |
| Claude Code: "API usage limits" / connectors disabled | `ANTHROPIC_API_KEY` in your environment takes precedence over your claude.ai login | Start Claude Code with `env -u ANTHROPIC_API_KEY claude`, and run `claude auth login` if your sign-in has expired |
| Syntax validation "unavailable" | Sonic Pi's bundled Ruby was not found | Pass `--sonic-pi-app "/path/to/Sonic Pi.app"` |
| Composition `sync: unknown` | An update wasn't acknowledged, so the music may not match the model | `composition_play` resends everything |
| `track_add`: "body never sleeps" | Every loop must `sleep` | End the body with `sleep <beats>` |
| Recording notes say it is silent | Nothing was playing, or the audio engine is down | `sonic_pi_status`; play something first |
| `recording_start`: BUSY, "already recording" | Another session, or Sonic Pi's own Rec button, is recording (there is one engine recorder) | Stop that recording first |
| `recording_start`: not enough disk space | ~288 KB per second is needed (≈1 GB/hour) | Lower `max_seconds` or free space in the data directory |
| Recording state `interrupted` | Sonic Pi quit, restarted, or its audio engine crashed mid-take; or this server restarted | The audio up to that point is kept (header repaired). Re-record if you need the full take |
| A recording keeps growing after `sonic_pi_stop` | By design: recording is independent of playback | `recording_stop`, or wait for `max_seconds` |
| Music keeps playing after the client quits | By design: the server never stops your performance on exit | Call `sonic_pi_stop` or press Stop in Sonic Pi |

## Notes

* **Logs**: the server logs to stderr. Use `--log-level debug` to see more. Claude Code keeps server
  stderr in its MCP logs (`claude --debug`).
* **Several Sonic Pi instances**: the newest one (highest pid) is used, and `sonic_pi_discover`
  says so.
* **Quitting Sonic Pi from a script**: `osascript -e 'quit app "Sonic Pi"'` prints `User cancelled
  (-128)` but does quit. Wait until the `Sonic Pi.app/Contents/MacOS/Sonic Pi` process has gone
  before running `open -a "Sonic Pi"`. Otherwise the relaunch is ignored.
* **Fixed ports or tokens**: only use `--spider-port`/`--token` for unusual setups. The values change
  on every Sonic Pi boot.
