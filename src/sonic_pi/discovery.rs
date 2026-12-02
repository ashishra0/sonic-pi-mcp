//! Finding the running Sonic Pi spider runtime: its OSC port and auth token.
//!
//! Sources, in priority order (see docs/RESEARCH.md §2):
//! 1. Explicit override (`--spider-port` + `--token`).
//! 2. Process arguments of `spider-server.rb` (Unix). Authoritative: only lists *running* runtimes.
//! 3. `~/.sonic-pi/log/gui.log` `daemon_stdout:` lines. Works everywhere but may be stale after
//!    Sonic Pi exits, so callers must confirm with a handshake.

use std::fmt;
use std::path::Path;

use serde::Serialize;

use crate::config::Config;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Override,
    ProcessArgs,
    GuiLog,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Endpoint {
    pub spider_port: u16,
    /// Secret-ish: never log or serialize. See `Debug` impl.
    pub token: i32,
    pub cue_port: Option<u16>,
    /// SuperSonic audio engine port (TCP), used for engine-level recording.
    pub engine_port: Option<u16>,
    pub pid: Option<u32>,
    pub source: Source,
}

impl fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Endpoint")
            .field("spider_port", &self.spider_port)
            .field("token", &"<redacted>")
            .field("cue_port", &self.cue_port)
            .field("engine_port", &self.engine_port)
            .field("pid", &self.pid)
            .field("source", &self.source)
            .finish()
    }
}

impl Endpoint {
    /// Identity of a runtime instance. A Sonic Pi restart always changes the token.
    pub fn fingerprint(&self) -> (u16, i32, Option<u32>) {
        (self.spider_port, self.token, self.pid)
    }
}

/// Public, secret-free view of an endpoint.
#[derive(Debug, Clone, Serialize)]
pub struct EndpointInfo {
    pub spider_port: u16,
    pub cue_port: Option<u16>,
    pub engine_port: Option<u16>,
    pub pid: Option<u32>,
    pub source: Source,
    pub token: &'static str,
}

impl From<&Endpoint> for EndpointInfo {
    fn from(e: &Endpoint) -> Self {
        Self {
            spider_port: e.spider_port,
            cue_port: e.cue_port,
            engine_port: e.engine_port,
            pid: e.pid,
            source: e.source,
            token: "<redacted>",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Discovery {
    /// The endpoint we will use, if any.
    #[serde(skip)]
    pub endpoint: Option<Endpoint>,
    pub chosen: Option<EndpointInfo>,
    /// Human-readable notes on each source that was consulted.
    pub notes: Vec<String>,
}

/// Parse one line of `ps -axo pid=,uid=,args=` output, keeping only processes owned by `uid`
/// (another logged-in user's Sonic Pi must never receive our code).
pub fn parse_ps_line(line: &str, uid: Option<u32>) -> Option<Endpoint> {
    let mut parts = line.trim_start().splitn(2, char::is_whitespace);
    let pid: u32 = parts.next()?.parse().ok()?;
    let rest = parts.next()?.trim_start();
    let (owner, args) = rest.split_once(char::is_whitespace)?;
    let owner: u32 = owner.parse().ok()?;
    if uid.is_some_and(|u| u != owner) {
        return None;
    }
    let (_, rest) = args.split_once("spider-server.rb")?;
    let mut it = rest.split_whitespace();
    if !matches!(it.next()?, "-u" | "-t") {
        return None;
    }
    let nums: Vec<&str> = it.take(6).collect();
    if nums.len() != 6 {
        return None;
    }
    Some(Endpoint {
        spider_port: nums[0].parse().ok().filter(|p| *p != 0)?,
        cue_port: nums[4].parse().ok(),
        engine_port: nums[2].parse().ok(),
        token: nums[5].parse().ok()?,
        pid: Some(pid),
        source: Source::ProcessArgs,
    })
}

/// Parse the GUI log written at each Sonic Pi boot. The daemon prints
/// `daemon gui-listen spider scsynth osc-cues [..v4 extras..] token`; the GUI logs each value
/// as `daemon_stdout: N`. We take the last complete group so a log with several boots works.
pub fn parse_gui_log(text: &str) -> Option<Endpoint> {
    let mut groups: Vec<Vec<i64>> = Vec::new();
    let mut in_group = false;
    for line in text.lines() {
        if let Some((_, values)) = line.split_once("daemon_stdout:") {
            if !in_group {
                groups.push(Vec::new());
                in_group = true;
            }
            let group = groups.last_mut()?;
            group.extend(
                values
                    .split_whitespace()
                    .filter_map(|v| v.parse::<i64>().ok()),
            );
        } else {
            in_group = false;
        }
    }
    let g = groups.into_iter().rev().find(|g| g.len() >= 6)?;
    let port = |v: i64| u16::try_from(v).ok().filter(|p| *p != 0);
    Some(Endpoint {
        spider_port: port(g[2])?,
        cue_port: port(g[4]),
        engine_port: port(g[3]),
        token: i32::try_from(*g.last()?).ok()?,
        pid: None,
        source: Source::GuiLog,
    })
}

/// Our own uid, read from the home directory's owner (no unsafe/libc needed).
#[cfg(unix)]
fn own_uid() -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    std::env::home_dir()
        .and_then(|h| std::fs::metadata(h).ok())
        .map(|m| m.uid())
}
#[cfg(not(unix))]
fn own_uid() -> Option<u32> {
    None
}

async fn scan_processes() -> std::io::Result<Vec<Endpoint>> {
    let out = tokio::process::Command::new("ps")
        .args(["-axo", "pid=,uid=,args="])
        .kill_on_drop(true)
        .output()
        .await?;
    // A failing ps must not be mistaken for "Sonic Pi is not running".
    if !out.status.success() {
        return Err(std::io::Error::other(format!(
            "ps exited with {}",
            out.status
        )));
    }
    let uid = own_uid();
    let text = String::from_utf8_lossy(&out.stdout);
    Ok(text.lines().filter_map(|l| parse_ps_line(l, uid)).collect())
}

fn read_gui_log(log_dir: &Path) -> std::io::Result<Option<Endpoint>> {
    // gui.log is small (a few hundred KB at most); cap the read defensively.
    let text = crate::sonic_pi::logs::read_tail(&log_dir.join("gui.log"), 2 * 1024 * 1024)?;
    Ok(parse_gui_log(&text))
}

pub async fn discover(cfg: &Config) -> Discovery {
    let mut d = Discovery::default();

    if let Some((spider_port, token)) = cfg.endpoint_override {
        d.notes
            .push("using explicit --spider-port/--token override".into());
        d.endpoint = Some(Endpoint {
            spider_port,
            token,
            cue_port: None,
            engine_port: None,
            pid: None,
            source: Source::Override,
        });
    } else {
        // Set when a working process scan positively found no runtime.
        let mut scan_says_not_running = false;
        if cfg!(unix) && cfg.process_scan {
            match scan_processes().await {
                Ok(mut found) if !found.is_empty() => {
                    if found.len() > 1 {
                        d.notes.push(format!(
                            "{} Sonic Pi runtimes are running; using the newest (highest pid)",
                            found.len()
                        ));
                    }
                    found.sort_by_key(|e| e.pid);
                    d.notes.push("found spider-server process".into());
                    d.endpoint = found.pop();
                }
                Ok(_) => {
                    scan_says_not_running = true;
                    d.notes.push("no spider-server process is running".into());
                }
                Err(e) => d.notes.push(format!("process scan failed: {e}")),
            }
        } else {
            d.notes
                .push("process scan disabled or unsupported on this OS".into());
        }

        // gui.log fallback only when process scanning could not answer: if the scan positively
        // found no runtime, a gui.log entry would just be the stale previous session.
        if d.endpoint.is_none() && !scan_says_not_running {
            match read_gui_log(&cfg.log_dir()) {
                Ok(Some(ep)) => {
                    d.notes.push(
                        "read ports and token from gui.log (may be stale until handshake)".into(),
                    );
                    d.endpoint = Some(ep);
                }
                Ok(None) => d
                    .notes
                    .push("gui.log has no daemon port/token lines".into()),
                Err(e) => d.notes.push(format!(
                    "cannot read {}: {e}",
                    cfg.log_dir().join("gui.log").display()
                )),
            }
        }
    }

    d.chosen = d.endpoint.as_ref().map(EndpointInfo::from);
    d
}

#[cfg(test)]
mod tests {
    use super::*;

    const PS: &str = "83683 501 /Applications/Sonic Pi.app/Contents/Resources/app/server/native/ruby/bin/ruby --disable=gems --enable-frozen-string-literal -E utf-8 --yjit /Applications/Sonic Pi.app/Contents/Resources/app/server/ruby/bin/spider-server.rb -u 33471 33472 33473 33473 4560 -1122311793";

    #[test]
    fn parses_real_ps_line_with_negative_token() {
        let e = parse_ps_line(PS, Some(501)).unwrap();
        assert_eq!(e.spider_port, 33471);
        assert_eq!(e.token, -1_122_311_793);
        assert_eq!(e.cue_port, Some(4560));
        assert_eq!(e.engine_port, Some(33473));
        assert_eq!(e.pid, Some(83683));
    }

    #[test]
    fn ignores_unrelated_and_truncated_lines() {
        assert!(parse_ps_line("123 501 /usr/bin/vim spider-server.rb", None).is_none());
        assert!(parse_ps_line("123 501 ruby spider-server.rb -u 1 2 3", None).is_none());
        assert!(parse_ps_line("abc 501 ruby spider-server.rb -u 1 2 3 4 5 6", None).is_none());
        assert!(parse_ps_line("", None).is_none());
    }

    #[test]
    fn other_users_runtimes_are_ignored() {
        assert!(parse_ps_line(PS, Some(502)).is_none());
        assert!(parse_ps_line(PS, None).is_some());
    }

    #[test]
    fn parses_real_gui_log_and_takes_last_boot() {
        let log = "\
[16:27:48.163] [API] [INFO ] : Reading Boot Daemon output...
[16:27:48.265] [API] [INFO ] : daemon_stdout: 37165
[16:27:48.265] [API] [INFO ] : daemon_stdout: 37162
[16:27:48.265] [API] [INFO ] : daemon_stdout: 37161
[16:27:48.265] [API] [INFO ] : daemon_stdout: 37163
[16:27:48.265] [API] [INFO ] : daemon_stdout: 4560
[16:27:48.265] [API] [INFO ] : daemon_stdout: 65377150
[16:27:48.265] [API] [INFO ] : Setting up OSC sender to Spider on port 37161
[16:30:00.000] [API] [INFO ] : daemon_stdout: 1 2 40001 4 4561 -5
";
        let e = parse_gui_log(log).unwrap();
        assert_eq!(
            (e.spider_port, e.token, e.cue_port),
            (40001, -5, Some(4561))
        );
    }

    #[test]
    fn gui_log_without_complete_group_is_none() {
        assert!(parse_gui_log("daemon_stdout: 1\ndaemon_stdout: 2\n").is_none());
        assert!(parse_gui_log("nothing here").is_none());
    }

    #[test]
    fn debug_never_prints_token() {
        let e = parse_ps_line(PS, Some(501)).unwrap();
        assert!(!format!("{e:?}").contains("1122311793"));
    }

    proptest::proptest! {
        #[test]
        fn parsers_never_panic(s in "\\PC*") {
            let _ = parse_ps_line(&s, Some(1));
            let _ = parse_gui_log(&s);
        }
    }
}
