//! The Sonic Pi application service: every MCP tool and CLI command calls one method here.

pub mod connection;
pub mod diagnostics;
pub mod discovery;
pub mod engine;
pub mod logs;
pub mod protocol;
pub mod transport;
pub mod validate;

use std::time::{Duration, Instant};

use serde::Serialize;

use crate::config::Config;
use crate::error::{Error, ErrorCode, Result};
use connection::{Connection, Snapshot};
use logs::{EntryKind, LogEntry};
use protocol::AckKind;

/// Longest a caller may ask `run` to wait for the top level to finish.
pub const MAX_WAIT: Duration = Duration::from_secs(30);
pub const DEFAULT_WAIT: Duration = Duration::from_millis(1500);

pub struct SonicPi {
    conn: Connection,
    knowledge: crate::knowledge::Knowledge,
    /// Each validation spawns a Ruby process: cap how many run at once.
    validators: tokio::sync::Semaphore,
    /// Recent executions, for recording provenance (bounded).
    runs: std::sync::Mutex<std::collections::VecDeque<RunLog>>,
}

const MAX_RUN_LOG: usize = 1000;

/// One executed `sonic_pi_run` (or composition push), as provenance for recordings.
#[derive(Debug, Clone, Serialize)]
pub struct RunLog {
    pub unix_ms: u64,
    pub request_id: String,
    /// FNV-1a 64-bit hash of the submitted code: identifies the code, it is not a security hash.
    pub code_hash: String,
    pub code_bytes: usize,
    pub status: RunStatus,
}

pub fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

pub fn fnv1a64(s: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{h:016x}")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    /// Code compiled and the top level finished. live_loops keep playing.
    Completed,
    /// Code compiled and started; the top level was still evaluating when we stopped waiting.
    Running,
    /// Sonic Pi reported a syntax or runtime error.
    Error,
    /// Sent, but Sonic Pi never acknowledged it. It may or may not be playing.
    Unconfirmed,
}

#[derive(Debug, Clone, Serialize)]
pub struct RubyError {
    pub code: ErrorCode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub class: Option<String>,
    pub message: String,
    /// Line in the submitted code, when Sonic Pi's log reported it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub details: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RunReport {
    /// Also the Sonic Pi workspace name: use it to filter `sonic_pi_logs`.
    pub request_id: String,
    pub status: RunStatus,
    /// True when Sonic Pi itself acknowledged the outcome.
    pub confirmed: bool,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<RubyError>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct StopReport {
    pub sent: bool,
    /// Sonic Pi processed a probe sent after the stop with the same token, so it accepted the stop.
    pub confirmed: bool,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ValidationReport {
    /// No problem found by the checks that ran. If `syntax_checked` is false, syntax was NOT checked.
    pub valid: bool,
    pub syntax_checked: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_error: Option<Error>,
    pub policy_enforced: bool,
    pub policy_findings: Vec<validate::PolicyFinding>,
    /// `None` when Sonic Pi's bundled Ruby could not be found.
    pub syntax: Option<validate::SyntaxCheck>,
    pub syntax_checker: String,
    /// Names that don't exist in the installed Sonic Pi, and reserved variable names.
    pub knowledge_findings: Vec<crate::knowledge::check::Finding>,
    /// False when Sonic Pi's metadata couldn't be read, so names were NOT checked.
    pub names_checked: bool,
    pub warnings: Vec<String>,
    pub limitations: Vec<&'static str>,
}

#[derive(Debug, Clone, Serialize)]
pub struct LogsReport {
    pub log_file: String,
    pub entries: Vec<LogEntry>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub raw_tail: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct LogsQuery {
    pub limit: usize,
    pub request_id: Option<String>,
    pub raw_lines: usize,
}

const VALIDATION_LIMITS: &[&str] = &[
    "Syntax is checked with Sonic Pi's bundled Ruby (`ruby -c`); it does not apply Sonic Pi's preparser, so rare preparser-only errors are not caught.",
    "Synth, FX, sample, scale and chord names are checked against the installed Sonic Pi only when written as literal symbols (`use_synth :tb303`), not when held in variables.",
    "Note names, option names and option values are only checked when the code runs.",
    "Timing problems (e.g. a live_loop without sleep) are not detected.",
    "The policy check is a guard rail against obvious host access, not a security sandbox.",
];

/// Line from a PreParser message such as "You attempted to use: scale (line 3)".
fn preparser_line(details: &[String]) -> Option<u32> {
    let d = details
        .iter()
        .find(|d| d.starts_with("You attempted to use:"))?;
    d.rsplit_once("(line ")?
        .1
        .trim_end_matches(')')
        .parse()
        .ok()
}

/// Log entries name the run's workspace: our request id, or for large programs the file
/// `<data-dir>/programs/<request id>.rb` that `run_file` evaluated.
pub fn workspace_matches(ws: Option<&str>, id: &str) -> bool {
    match ws {
        Some(w) => {
            w == id
                || w.strip_suffix(".rb")
                    .is_some_and(|p| p.ends_with(&format!("/{id}")))
        }
        None => false,
    }
}

/// Wrapped programs above this go through a file + `run_file` (one UDP datagram tops out at 64 KiB).
const DATAGRAM_CODE_LIMIT: usize = 56_000;

/// Sonic Pi logs the rejected token value, so this matches *our* request specifically.
fn invalid_token_line(token: i32) -> String {
    format!("Invalid token: {token} - ignoring /run-code")
}

impl SonicPi {
    pub async fn new(cfg: Config) -> std::io::Result<Self> {
        Ok(Self {
            knowledge: crate::knowledge::Knowledge::new(cfg.clone()),
            validators: tokio::sync::Semaphore::new(2),
            runs: std::sync::Mutex::default(),
            conn: Connection::new(cfg).await?,
        })
    }

    pub fn knowledge(&self) -> &crate::knowledge::Knowledge {
        &self.knowledge
    }

    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    fn spider_log(&self) -> std::path::PathBuf {
        self.conn.config().log_dir().join(logs::SPIDER_LOG)
    }

    /// Refresh (cheap when nothing changed) and report the connection state. Never fails.
    pub async fn status(&self) -> Snapshot {
        let _ = self.conn.ensure_ready().await;
        self.conn.snapshot()
    }

    pub async fn discover(&self) -> discovery::Discovery {
        discovery::discover(self.conn.config()).await
    }

    pub async fn reconnect(&self) -> Result<Snapshot> {
        self.conn.reconnect().await?;
        Ok(self.conn.snapshot())
    }

    pub async fn run(&self, code: &str, wait: Duration) -> Result<RunReport> {
        let cfg = self.conn.config();
        validate::check_input(code, cfg.max_code_bytes)?;
        if !cfg.allow_unrestricted_ruby {
            let findings = validate::policy_findings(code);
            if !findings.is_empty() {
                return Err(validate::policy_error(&findings));
            }
        }
        let warnings = validate::amplitude_warnings(code);
        let ep = self.conn.ensure_ready().await?;

        let started_at = Instant::now();
        let sent_unix_ms = unix_ms();
        let id = self.conn.next_request_id();
        let mut pending = self.conn.transport().register(id.clone(), false)?;
        let log_offset = logs::file_len(&self.spider_log());

        let wrapped = protocol::wrap_code(code, self.conn.transport().ack_port(), &id);
        // Large programs: Sonic Pi reads them from a file (`run_file`, a normal Run with the file
        // as workspace), so only a tiny command crosses UDP. Acks and line numbers work the same.
        let program_file = if wrapped.len() > DATAGRAM_CODE_LIMIT {
            Some(self.write_program_file(&id, &wrapped)?)
        } else {
            None
        };
        let to_send = match &program_file {
            Some(p) => format!("run_file '{}'", p.display().to_string().replace('\\', "/")),
            None => wrapped,
        };
        let bytes = protocol::encode_run_code(ep.token, &to_send, &id, false)
            .map_err(|e| Error::new(ErrorCode::TransportError, e))?;
        // A send failure is definitive: nothing reached Sonic Pi, so the caller may retry.
        self.conn.transport().send(ep.spider_port, &bytes).await?;
        tracing::info!(request_id = %id, bytes = bytes.len(), "sent /run-code");

        let mut report = RunReport {
            request_id: id.clone(),
            status: RunStatus::Unconfirmed,
            confirmed: false,
            message: String::new(),
            error: None,
            warnings,
            elapsed_ms: 0,
        };

        let wait = wait.min(MAX_WAIT);
        let mut next = self
            .wait_for_first_ack(&mut pending, log_offset, &id, ep.token)
            .await;
        let mut started = false;
        loop {
            match next {
                Some(AckKind::Started) => started = true,
                Some(AckKind::Evaluated) => {
                    report.status = RunStatus::Completed;
                    break;
                }
                Some(AckKind::Error { class, message }) => {
                    report.status = RunStatus::Error;
                    report.error = Some(RubyError {
                        code: ErrorCode::RubyRuntimeError,
                        class: Some(class),
                        message,
                        line: None,
                        details: vec![],
                    });
                    break;
                }
                Some(AckKind::Pong { .. }) => {}
                None => {
                    if started {
                        report.status = RunStatus::Running;
                    }
                    break;
                }
            }
            next = pending.next(wait).await;
        }

        match report.status {
            RunStatus::Completed => {
                report.confirmed = true;
                report.message =
                    "Sonic Pi evaluated the code. Any live_loops are now playing; re-run code \
                                  with the same live_loop names to change them without stopping."
                        .into();
            }
            RunStatus::Running => {
                report.confirmed = true;
                report.message = format!(
                    "Sonic Pi started the code; its top level was still running after {} ms (e.g. sleeps \
                     outside live_loops). Errors raised later appear in sonic_pi_logs for request_id {id}.",
                    wait.as_millis()
                );
            }
            RunStatus::Error => {
                report.confirmed = true;
                // Enrich with the line number from the log; Sonic Pi writes it as it reports the error.
                tokio::time::sleep(Duration::from_millis(150)).await;
                if let (Some(err), Some(entry)) =
                    (report.error.as_mut(), self.find_log_entry(log_offset, &id))
                {
                    err.line = entry.line;
                    err.details = entry.details;
                }
                report.message =
                    "Sonic Pi raised an error while running the code. Fix it and run again.".into();
            }
            RunStatus::Unconfirmed => {
                self.explain_missing_ack(
                    &mut report,
                    log_offset,
                    &id,
                    ep.token,
                    code.lines().count(),
                );
            }
        }
        report.elapsed_ms = u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
        if let Some(p) = &program_file {
            // Once the run started (or was rejected) Sonic Pi has read it. An unconfirmed run may still
            // be queued, so keep that file; old files are swept by write_program_file.
            if report.status != RunStatus::Unconfirmed {
                let _ = std::fs::remove_file(p);
            }
        }
        {
            let mut runs = self.runs.lock().unwrap_or_else(|p| p.into_inner());
            runs.push_back(RunLog {
                unix_ms: sent_unix_ms,
                request_id: report.request_id.clone(),
                code_hash: fnv1a64(code),
                code_bytes: code.len(),
                status: report.status,
            });
            if runs.len() > MAX_RUN_LOG {
                runs.pop_front();
            }
        }
        Ok(report)
    }

    fn write_program_file(&self, id: &str, wrapped: &str) -> Result<std::path::PathBuf> {
        let dir = self.conn.config().data_dir.join("programs");
        let err = |e: std::io::Error| {
            Error::new(
                ErrorCode::TransportError,
                format!("cannot write program file in {}: {e}", dir.display()),
            )
        };
        std::fs::create_dir_all(&dir).map_err(err)?;
        // Sweep leftovers (unconfirmed, cancelled or crashed runs): they hold user code.
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for e in entries.flatten() {
                let old = e
                    .metadata()
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.elapsed().ok())
                    .is_some_and(|age| age > Duration::from_secs(600));
                if old && e.path().extension().is_some_and(|x| x == "rb") {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
        let path = dir.join(format!("{id}.rb"));
        if path.display().to_string().contains(['\'', '\n', '\r']) {
            return Err(Error::new(
                ErrorCode::ConfigInvalid,
                "data directory path contains a quote or newline",
            ));
        }
        std::fs::write(&path, wrapped).map_err(err)?;
        Ok(path)
    }

    /// Executions sent at or after `since_unix_ms` (oldest first).
    pub fn runs_since(&self, since_unix_ms: u64) -> Vec<RunLog> {
        let runs = self.runs.lock().unwrap_or_else(|p| p.into_inner());
        runs.iter()
            .filter(|r| r.unix_ms >= since_unix_ms)
            .cloned()
            .collect()
    }

    /// Wait for the first ack. A compile error produces no ack at all, so meanwhile poll the log
    /// for one: syntax errors then come back in ~150 ms instead of after the full timeout.
    async fn wait_for_first_ack(
        &self,
        pending: &mut transport::Pending,
        log_offset: u64,
        id: &str,
        token: i32,
    ) -> Option<AckKind> {
        let until = Instant::now() + self.conn.config().ack_timeout;
        loop {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            if let Some(ack) = pending.next(left.min(Duration::from_millis(150))).await {
                return Some(ack);
            }
            // Anything Sonic Pi logged for this request, or a rejection of our token, settles it.
            let text =
                logs::read_range(&self.spider_log(), log_offset, 512 * 1024).unwrap_or_default();
            if text.contains(&invalid_token_line(token))
                || logs::parse_entries(&text)
                    .iter()
                    .any(|e| workspace_matches(e.workspace.as_deref(), id))
            {
                return None;
            }
        }
    }

    fn find_log_entry(&self, offset: u64, id: &str) -> Option<LogEntry> {
        let text = logs::read_range(&self.spider_log(), offset, 512 * 1024).ok()?;
        logs::parse_entries(&text)
            .into_iter()
            .find(|e| workspace_matches(e.workspace.as_deref(), id))
    }

    fn explain_missing_ack(
        &self,
        report: &mut RunReport,
        offset: u64,
        id: &str,
        token: i32,
        user_lines: usize,
    ) {
        let text = logs::read_range(&self.spider_log(), offset, 512 * 1024).unwrap_or_default();
        let entries = logs::parse_entries(&text);

        // No `started` ack but a log entry for our workspace: Sonic Pi rejected the code before
        // running it (syntax error, or a PreParser error such as `scale = ...`).
        if let Some(e) = entries
            .iter()
            .find(|e| workspace_matches(e.workspace.as_deref(), id))
        {
            let syntax = e.kind == EntryKind::SyntaxError;
            // Never show our hidden wrapper lines to the agent.
            let mut details: Vec<String> = e
                .details
                .iter()
                .filter(|d| !d.contains("#__nosave__") && !d.contains(id))
                .cloned()
                .collect();
            let mut line = e.line;
            if let Some(l) = preparser_line(&details) {
                // The PreParser counts our 2 prefix lines: "You attempted to use: scale (line 3)".
                let user = l.saturating_sub(protocol::WRAPPER_PREFIX_LINES).max(1);
                line = Some(user);
                for d in &mut details {
                    if d.starts_with("You attempted to use:") {
                        *d = d.replace(&format!("(line {l})"), &format!("(line {user})"));
                    }
                }
            } else if line.is_some_and(|l| l == 0 || l as usize > user_lines) {
                // Errors at the very end of the code are reported on our wrapper lines
                // (0 = our `begin`, or past the end). Point at the user's last line instead.
                line = u32::try_from(user_lines).ok();
                details.insert(
                    0,
                    "the code ends inside an unclosed block, bracket or string: check for a missing `end`, `)` or quote".into(),
                );
            }
            report.status = RunStatus::Error;
            report.confirmed = true;
            report.error = Some(RubyError {
                code: if syntax {
                    ErrorCode::RubySyntaxError
                } else {
                    ErrorCode::RubyRuntimeError
                },
                class: syntax.then(|| "SyntaxError".to_string()),
                message: e.message.clone(),
                line,
                details,
            });
            report.message = "Sonic Pi rejected the code before running it; nothing was played. Fix it and run again.".into();
            return;
        }

        // Sonic Pi logs the rejected token value, so this matches *our* request specifically.
        if text.contains(&invalid_token_line(token)) {
            self.conn.invalidate(Error::new(
                ErrorCode::StaleCredentials,
                "Sonic Pi rejected our token",
            ));
            report.message = "Sonic Pi rejected the request's token, so the code did NOT run. Sonic Pi has \
                              probably restarted; credentials were reset and the next call will rediscover it. \
                              It is safe to run the code again."
                .into();
            report.status = RunStatus::Error;
            report.confirmed = true;
            report.error = Some(RubyError {
                code: ErrorCode::StaleCredentials,
                class: None,
                message: "invalid token".into(),
                line: None,
                details: vec![],
            });
            return;
        }

        self.conn.invalidate(Error::new(
            ErrorCode::HandshakeFailed,
            "a request went unacknowledged",
        ));
        report.message = format!(
            "The code was sent but Sonic Pi did not acknowledge it within {} ms. It may or may not be \
             playing. This request was NOT retried. Check sonic_pi_status / sonic_pi_logs (request_id {id}) \
             or ask the user what they hear before sending it again.",
            self.conn.config().ack_timeout.as_millis()
        );
    }

    pub async fn stop(&self) -> Result<StopReport> {
        let ep = match self.conn.ensure_ready().await {
            Ok(ep) => ep,
            // Emergency path: a busy Sonic Pi (runaway code) may be too slow to answer the probe, which
            // is exactly when the user needs stop. The port and token are still known from discovery,
            // and /stop-all-jobs is idempotent, so send it anyway; it is reported unconfirmed below
            // unless Sonic Pi answers afterwards.
            Err(e) if e.code != ErrorCode::SonicPiNotRunning => {
                match discovery::discover(self.conn.config()).await.endpoint {
                    Some(ep) => {
                        tracing::warn!("sending stop without a verified handshake: {e}");
                        ep
                    }
                    None => return Err(e),
                }
            }
            Err(e) => return Err(e),
        };
        let bytes = protocol::encode_stop_all(ep.token)
            .map_err(|e| Error::new(ErrorCode::TransportError, e))?;
        self.conn.transport().send(ep.spider_port, &bytes).await?;
        tracing::info!("sent /stop-all-jobs");
        Ok(match self.conn.handshake(&ep).await {
            Ok(_) => StopReport {
                sent: true,
                confirmed: true,
                message: "Sonic Pi accepted the stop: all runs and live_loops were stopped and scheduled \
                          sounds flushed. (Audio output itself cannot be observed.)"
                    .into(),
            },
            Err(e) => {
                if e.code != ErrorCode::Busy {
                    self.conn.invalidate(e.clone());
                }
                StopReport {
                    sent: true,
                    confirmed: false,
                    message: format!(
                        "The stop was sent but Sonic Pi did not answer afterwards ({e}). It may not have \
                         stopped; sending stop again is safe."
                    ),
                }
            }
        })
    }

    async fn syntax_check_limited(
        &self,
        ruby: &std::path::Path,
        code: &str,
    ) -> Result<validate::SyntaxCheck> {
        let _permit = self.validators.acquire().await;
        validate::ruby_syntax_check(ruby, code).await
    }

    pub async fn validate(&self, code: &str) -> ValidationReport {
        let cfg = self.conn.config();
        let input_error = validate::check_input(code, cfg.max_code_bytes).err();
        let policy_findings = validate::policy_findings(code);
        let policy_enforced = !cfg.allow_unrestricted_ruby;

        let (syntax, syntax_checker) = match (&input_error, cfg.bundled_ruby()) {
            (Some(_), _) => (None, "skipped: input invalid".to_string()),
            (None, None) => (
                None,
                "unavailable: Sonic Pi's bundled Ruby was not found (set --sonic-pi-app)".into(),
            ),
            (None, Some(ruby)) => match self.syntax_check_limited(&ruby, code).await {
                Ok(check) => (Some(check), ruby.display().to_string()),
                Err(e) => (None, format!("unavailable: {e}")),
            },
        };

        let (knowledge_findings, names_checked) =
            match (&input_error, self.knowledge.catalog().await) {
                (None, Ok(cat)) => (crate::knowledge::check::check(code, &cat), true),
                _ => (Vec::new(), false),
            };

        let valid = input_error.is_none()
            && (policy_findings.is_empty() || !policy_enforced)
            && syntax.as_ref().is_none_or(|s| s.ok)
            && knowledge_findings.is_empty();
        ValidationReport {
            valid,
            syntax_checked: syntax.is_some(),
            knowledge_findings,
            names_checked,
            input_error,
            policy_enforced,
            policy_findings,
            syntax,
            syntax_checker,
            warnings: validate::amplitude_warnings(code),
            limitations: VALIDATION_LIMITS.to_vec(),
        }
    }

    pub fn logs(&self, q: &LogsQuery) -> Result<LogsReport> {
        let path = self.spider_log();
        let text = logs::read_tail(&path, 1024 * 1024).map_err(|e| {
            Error::new(ErrorCode::LogUnavailable, format!("cannot read {}: {e}", path.display()))
                .with_hint("Has Sonic Pi been started at least once? Use --sonic-pi-home if it lives elsewhere.")
        })?;
        let mut entries: Vec<LogEntry> = logs::parse_entries(&text)
            .into_iter()
            .filter(|e| {
                q.request_id
                    .as_ref()
                    .is_none_or(|id| workspace_matches(e.workspace.as_deref(), id))
            })
            .collect();
        let skip = entries.len().saturating_sub(q.limit);
        entries.drain(..skip);

        let raw: Vec<String> = text
            .lines()
            .filter(|l| !l.contains("HEAP: live="))
            // Runtime code can write arbitrary text to the log: cap each line.
            .map(|l| l.chars().take(2000).collect::<String>())
            .map(|l| match l.split_once("Invalid token: ") {
                Some((pre, rest)) => format!(
                    "{pre}Invalid token: <redacted>{}",
                    rest.find(' ').map_or("", |i| &rest[i..])
                ),
                None => l,
            })
            .collect();
        let raw_tail = raw[raw.len().saturating_sub(q.raw_lines)..].to_vec();

        Ok(LogsReport {
            log_file: path.display().to_string(),
            entries,
            raw_tail,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspaces_match_ids_and_program_files() {
        assert!(workspace_matches(
            Some("sonic-pi-mcp-ab-1"),
            "sonic-pi-mcp-ab-1"
        ));
        assert!(workspace_matches(
            Some("/data/programs/sonic-pi-mcp-ab-1.rb"),
            "sonic-pi-mcp-ab-1"
        ));
        assert!(!workspace_matches(
            Some("/data/programs/sonic-pi-mcp-ab-12.rb"),
            "sonic-pi-mcp-ab-1"
        ));
        assert!(!workspace_matches(
            Some("x-sonic-pi-mcp-ab-1"),
            "sonic-pi-mcp-ab-1"
        ));
        assert!(!workspace_matches(None, "a"));
    }

    #[test]
    fn fnv_is_stable() {
        assert_eq!(fnv1a64(""), "cbf29ce484222325");
        assert_ne!(fnv1a64("play 60"), fnv1a64("play 61"));
    }
}
