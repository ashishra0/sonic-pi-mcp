//! Reading Sonic Pi's `spider.log`: runtime errors, rejected tokens and audio engine health.
//!
//! Sonic Pi 5 writes each runtime error as a block of lines sharing one timestamp:
//! ```text
//! [16:44:07.081] [ruby-error] Exception job=3 line=3: Runtime Error Invalid note: :x
//! [16:44:07.081] buffer mcp-probe, line 3 - thread :live_loop_mcp_c
//! [16:44:07.081] [ruby-error]   /path/to/frame.rb:12:in ...
//! ```
//! All reads are bounded so a huge log can never exhaust memory.

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use serde::Serialize;

pub const SPIDER_LOG: &str = "spider.log";

/// Read at most the last `max_bytes` of a file (lossy UTF-8).
pub fn read_tail(path: &Path, max_bytes: u64) -> std::io::Result<String> {
    let len = std::fs::metadata(path)?.len();
    read_range(path, len.saturating_sub(max_bytes), max_bytes)
}

/// Read up to `max_bytes` starting at byte `offset`. A file that shrank (rotated) is read from 0.
pub fn read_range(path: &Path, offset: u64, max_bytes: u64) -> std::io::Result<String> {
    let mut f = std::fs::File::open(path)?;
    let len = f.metadata()?.len();
    let start = if offset > len { 0 } else { offset };
    f.seek(SeekFrom::Start(start))?;
    let mut buf = Vec::new();
    f.take(max_bytes).read_to_end(&mut buf)?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

pub fn file_len(path: &Path) -> u64 {
    std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryKind {
    SyntaxError,
    RuntimeError,
    InvalidToken,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LogEntry {
    pub time: String,
    pub kind: EntryKind,
    /// First line of the error, e.g. `Runtime Error Invalid note: :x`.
    pub message: String,
    /// Further non-stacktrace lines (Sonic Pi's hints, the parser message, ...).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub details: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thread: Option<String>,
}

/// `HH:MM:SS.mmm` → milliseconds since midnight.
fn time_ms(t: &str) -> Option<u64> {
    let (hms, ms) = t.split_once('.')?;
    let mut parts = hms.split(':').map(|p| p.parse::<u64>().ok());
    let (h, m, s) = (parts.next()??, parts.next()??, parts.next()??);
    Some(((h * 60 + m) * 60 + s) * 1000 + ms.parse::<u64>().ok()?)
}

/// An error block's lines are written together but can straddle a millisecond boundary
/// (observed: header at .273, `buffer` line at .274).
const BLOCK_WINDOW_MS: u64 = 100;

fn split_time(line: &str) -> Option<(&str, &str)> {
    let rest = line.strip_prefix('[')?;
    let (time, body) = rest.split_once("] ")?;
    Some((time, body))
}

/// Parse error-relevant entries out of a chunk of spider.log, oldest first.
pub fn parse_entries(text: &str) -> Vec<LogEntry> {
    let mut entries: Vec<LogEntry> = Vec::new();
    // Index of the entry currently collecting continuation lines, and its timestamp.
    let mut open: Option<(usize, Option<u64>)> = None;

    for raw in text.lines() {
        let Some((time, body)) = split_time(raw) else {
            continue;
        };

        if let Some(rest) = body.strip_prefix("Invalid token:") {
            // Redact the number: it may be a previous session's real token.
            let what = rest.split_once(" - ").map(|(_, w)| w).unwrap_or("").trim();
            entries.push(LogEntry {
                time: time.into(),
                kind: EntryKind::InvalidToken,
                message: format!("Invalid token: <redacted> - {what}"),
                details: vec![],
                workspace: None,
                line: None,
                thread: None,
            });
            open = None;
            continue;
        }

        if let Some(header) = body.strip_prefix("[ruby-error] ") {
            if !header.starts_with(' ') && header.contains(" job=") {
                let kind = if header.starts_with("SyntaxError") {
                    EntryKind::SyntaxError
                } else {
                    EntryKind::RuntimeError
                };
                let line = header
                    .split_once(" line=")
                    .and_then(|(_, r)| r.split(|c: char| !c.is_ascii_digit()).next())
                    .and_then(|n| n.parse().ok());
                let message = header
                    .split_once(": ")
                    .map(|(_, m)| m)
                    .unwrap_or(header)
                    .trim()
                    .to_string();
                entries.push(LogEntry {
                    time: time.into(),
                    kind,
                    message,
                    details: vec![],
                    workspace: None,
                    line,
                    thread: None,
                });
                open = Some((entries.len() - 1, time_ms(time)));
                continue;
            }
        }

        // Continuation of the open error block: same timestamp, not a stack frame.
        if let Some((idx, start)) = &open {
            let in_window = matches!((start, time_ms(time)), (Some(a), Some(b)) if b >= *a && b - a <= BLOCK_WINDOW_MS);
            // Ordinary runtime messages end a block even inside the window.
            let other_message = ["Spider - ", "Studio - ", "scsynth - "]
                .iter()
                .any(|p| body.starts_with(p));
            if !in_window || other_message {
                open = None;
                continue;
            }
            let e = &mut entries[*idx];
            if body.starts_with("[ruby-error]") || body.trim().is_empty() {
                // Stack frames and blank lines are noise for agents; the line number is enough.
                if e.kind == EntryKind::SyntaxError && e.details.len() < 8 {
                    // Except: for syntax errors this is the offending source line.
                    let src = body.trim_start_matches("[ruby-error]").trim();
                    if !src.is_empty() && !src.starts_with('/') {
                        e.details.push(format!("source: {src}"));
                    }
                }
                continue;
            }
            if let Some(b) = body.strip_prefix("buffer ") {
                // "buffer <ws>, line 3 - thread :live_loop_x"
                let (ws, rest) = b.split_once(", line ").unwrap_or((b, ""));
                e.workspace = Some(ws.to_string());
                if let Some((_, th)) = rest.split_once(" - thread ") {
                    e.thread = Some(th.trim().to_string());
                }
                continue;
            }
            if e.details.len() < 8 {
                e.details.push(body.trim().to_string());
            }
        }
    }
    entries
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EngineHealth {
    Ready,
    /// Sonic Pi gave up initialising audio ("reinit still incomplete").
    Failed,
    /// Initialisation in progress or log inconclusive.
    Unknown,
}

/// Infer audio engine state from the latest relevant spider.log line.
pub fn engine_health(text: &str) -> EngineHealth {
    let mut health = EngineHealth::Unknown;
    for line in text.lines() {
        if line.contains("Reinitialisation complete")
            || line.contains("Spider - Booted Successfully")
        {
            health = EngineHealth::Ready;
        } else if line.contains("reinit still incomplete") {
            health = EngineHealth::Failed;
        } else if line.contains("cold swap reinit starting") {
            health = EngineHealth::Unknown;
        }
    }
    health
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOG: &str = "\
[16:39:38.131] [ruby-error] Exception job=1 line=1: Runtime Error The audio engine is still reinitialising
[16:39:38.131] Example: `play :e3, release: 0.5`
[16:39:38.131] Docs: play
[16:39:38.131]
[16:39:38.131] buffer mcp-probe, line 1
[16:39:38.131] [ruby-error]   /Applications/Sonic Pi.app/x.rb:332:in 'trigger_synth'
[16:40:42.465] Invalid token: 12345 - ignoring /run-code API call
[16:40:49.203] [ruby-error] SyntaxError job=2 line=1: Syntax Error Sonic Pi couldn't read your code
[16:40:49.203]
[16:40:49.203] buffer sonic-pi-mcp-7-1, line 1
[16:40:49.203] SyntaxError: unexpected local variable or method, expecting end-of-input
[16:40:49.203] [ruby-error]   play 60 amp: 0.3 do
[16:41:10.028] Studio - Pausing SuperSonic Audio Server
[16:44:07.081] [ruby-error] Exception job=3 line=3: Runtime Error Invalid note: :definitely_not_a_note
[16:44:07.081] buffer mcp-probe, line 3 - thread :live_loop_mcp_c
[16:44:07.081] [ruby-error]   mcp-probe:3:in 'block (3 levels)'
";

    #[test]
    fn parses_real_v5_error_blocks() {
        let e = parse_entries(LOG);
        assert_eq!(e.len(), 4);

        assert_eq!(e[0].kind, EntryKind::RuntimeError);
        assert_eq!(e[0].line, Some(1));
        assert_eq!(e[0].workspace.as_deref(), Some("mcp-probe"));
        assert!(e[0].message.contains("audio engine"));
        assert!(e[0].details.iter().any(|d| d.starts_with("Example:")));

        assert_eq!(e[1].kind, EntryKind::InvalidToken);
        assert!(!e[1].message.contains("12345"));

        assert_eq!(e[2].kind, EntryKind::SyntaxError);
        assert_eq!(e[2].workspace.as_deref(), Some("sonic-pi-mcp-7-1"));
        assert!(
            e[2].details
                .iter()
                .any(|d| d.contains("unexpected local variable"))
        );
        assert!(
            e[2].details
                .iter()
                .any(|d| d == "source: play 60 amp: 0.3 do")
        );

        assert_eq!(e[3].thread.as_deref(), Some(":live_loop_mcp_c"));
        assert_eq!(e[3].line, Some(3));
        assert!(
            e.iter()
                .all(|x| x.details.iter().all(|d| !d.contains(".rb:")))
        );
    }

    #[test]
    fn engine_health_follows_latest_marker() {
        assert_eq!(
            engine_health("Spider - Booted Successfully."),
            EngineHealth::Ready
        );
        assert_eq!(
            engine_health(
                "Spider - Booted Successfully.\nSpider - cold swap reinit starting\nSpider - reinit still incomplete after 4 retries"
            ),
            EngineHealth::Failed
        );
        assert_eq!(
            engine_health(
                "Spider - reinit still incomplete after 4\nStudio - Reinitialisation complete (0.3s)"
            ),
            EngineHealth::Ready
        );
        assert_eq!(engine_health(""), EngineHealth::Unknown);
    }

    #[test]
    fn read_range_handles_rotation_and_bounds() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x.log");
        std::fs::write(&p, "hello world").unwrap();
        assert_eq!(read_range(&p, 6, 100).unwrap(), "world");
        assert_eq!(read_range(&p, 999, 5).unwrap(), "hello"); // shrank: restart from 0
        assert_eq!(read_tail(&p, 5).unwrap(), "world");
    }

    proptest::proptest! {
        #[test]
        fn parser_never_panics(s in "\\PC*") {
            let _ = parse_entries(&s);
            let _ = engine_health(&s);
        }
    }
}
