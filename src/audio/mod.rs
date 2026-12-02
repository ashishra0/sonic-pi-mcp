//! Long-form recording of Sonic Pi's main output, plus (frozen) signal analysis.
//!
//! Recording talks to Sonic Pi 5's audio engine directly (`engine::record_start/stop`, the same
//! path as Sonic Pi's own `headless-record.rb`): acknowledged, written straight to the
//! destination, growing progressively at `bytes_per_second`. The lifecycle is asynchronous:
//! `start` returns immediately, `status` reports progress from the file size, `stop` finalises.
//! A watchdog task enforces `max_seconds` and detects Sonic Pi stopping or restarting mid-take;
//! interrupted files get their WAV header repaired. An `active.json` marker lets a restarted
//! server recover a recording its previous process left running. See docs/RELIABILITY.md.

pub mod analysis;
pub mod wav;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::task::JoinHandle;

use crate::error::{Error, ErrorCode, Result};
use crate::sonic_pi::logs::{self, LogEntry};
use crate::sonic_pi::{self, RunLog, SonicPi, engine};

/// RIFF sizes are 32-bit: 24-bit/48 kHz stereo hits 4 GiB at ~4.1 h.
pub const MAX_RECORD_SECONDS: f64 = 4.0 * 3600.0;
const KEEP_RECORDINGS: usize = 50;
/// Headroom on top of the estimated file size before we agree to start.
const DISK_HEADROOM: u64 = 64 * 1024 * 1024;
/// Format SuperSonic records in (runtime-verified); used for estimates before the header exists.
const EXPECTED_BYTES_PER_SECOND: u64 = 48_000 * 2 * 3;
const ACTIVE_FILE: &str = "active.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Recording,
    /// Stopped normally (on request or at `max_seconds`); header written by the engine.
    Completed,
    /// Sonic Pi stopped/restarted or the server restarted mid-take; audio up to that point kept.
    Interrupted,
    Failed,
}

#[derive(Debug, Clone, Serialize)]
pub struct Checks {
    pub peak_dbfs: f64,
    pub rms_dbfs: f64,
    pub clipped_samples: u64,
    pub silence_ratio: f64,
    /// Seconds analysed (first 180 s at most).
    pub analysed_s: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Provenance {
    pub sonic_pi_version: Option<String>,
    /// Code executed through this server while recording (newest last, at most 200).
    pub runs: Vec<RunLog>,
    /// Earlier runs may still be playing; callers should keep their own record of what started the piece.
    pub note: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct RecordingInfo {
    pub name: String,
    pub path: String,
    pub state: State,
    pub started_unix_ms: u64,
    pub ended_unix_ms: Option<u64>,
    pub max_seconds: f64,
    /// Audio on disk, in seconds.
    pub seconds: f64,
    pub bytes: u64,
    pub format: Option<wav::WavFormat>,
    pub header_repaired: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    /// Sonic Pi runtime errors logged since the recording started (at most 20).
    pub runtime_errors: Vec<LogEntry>,
    pub provenance: Provenance,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checks: Option<Checks>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ActiveFile {
    name: String,
    path: PathBuf,
    started_unix_ms: u64,
    max_seconds: f64,
    /// The server process that owns the recording.
    owner_pid: u32,
}

struct Active {
    file: ActiveFile,
    started: Instant,
    engine_port: u16,
    log_offset: u64,
    version: Option<String>,
    watchdog: Option<JoinHandle<()>>,
}

/// How a recording came to an end.
#[derive(Clone, Copy, PartialEq)]
enum Ending {
    /// Requested stop or max_seconds: ask the engine to stop and finalise.
    Normal,
    /// The engine process is gone: nothing to stop; repair the file.
    EngineGone,
    /// The engine is reachable but stopped writing: try to stop it, but the take is interrupted.
    Stalled,
}

struct Inner {
    sp: Arc<SonicPi>,
    dir: PathBuf,
    active: tokio::sync::Mutex<Option<Active>>,
    last: std::sync::Mutex<Option<RecordingInfo>>,
    recovered: tokio::sync::Mutex<bool>,
}

pub struct Recordings {
    inner: Arc<Inner>,
}

fn invalid(msg: impl Into<String>) -> Error {
    Error::new(ErrorCode::InvalidInput, msg)
}

fn check_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_');
    if ok {
        Ok(())
    } else {
        Err(invalid(format!(
            "invalid recording name `{name}`: use a-z, 0-9, - and _ (max 64)"
        )))
    }
}

/// Free bytes on the filesystem holding `dir` (Unix `df`); `None` if unknown.
async fn free_bytes(dir: &Path) -> Option<u64> {
    if !cfg!(unix) {
        return None;
    }
    let out = tokio::process::Command::new("df")
        .arg("-Pk")
        .arg(dir)
        .kill_on_drop(true)
        .output()
        .await
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let kb: u64 = text
        .lines()
        .nth(1)?
        .split_whitespace()
        .nth(3)?
        .parse()
        .ok()?;
    Some(kb * 1024)
}

/// Is a process with this pid alive? (Unix `ps`; unknown counts as alive, to be safe.)
async fn process_alive(pid: u32) -> bool {
    if !cfg!(unix) {
        return true;
    }
    match tokio::process::Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "pid="])
        .kill_on_drop(true)
        .output()
        .await
    {
        Ok(o) => !String::from_utf8_lossy(&o.stdout).trim().is_empty(),
        Err(_) => true,
    }
}

impl Recordings {
    pub fn new(sp: Arc<SonicPi>) -> Self {
        let dir = sp.connection().config().data_dir.join("recordings");
        Self {
            inner: Arc::new(Inner {
                sp,
                dir,
                active: tokio::sync::Mutex::new(None),
                last: std::sync::Mutex::new(None),
                recovered: tokio::sync::Mutex::new(false),
            }),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.inner.dir
    }

    pub async fn start(&self, max_seconds: f64, name: Option<String>) -> Result<RecordingInfo> {
        let inner = &self.inner;
        inner.recover_orphan().await;
        if !(max_seconds.is_finite() && (1.0..=MAX_RECORD_SECONDS).contains(&max_seconds)) {
            return Err(invalid(format!(
                "max_seconds must be 1-{MAX_RECORD_SECONDS} (WAV files are limited to 4 GiB)"
            )));
        }
        let name = name.unwrap_or_else(|| format!("rec-{}", sonic_pi::unix_ms()));
        check_name(&name)?;
        std::fs::create_dir_all(&inner.dir)
            .map_err(|e| invalid(format!("cannot create {}: {e}", inner.dir.display())))?;
        let path = inner.dir.join(format!("{name}.wav"));
        if path.exists() {
            return Err(invalid(format!("recording `{name}` already exists"))
                .with_hint("choose another name"));
        }

        let need = (max_seconds * EXPECTED_BYTES_PER_SECOND as f64) as u64 + DISK_HEADROOM;
        let mut notes = Vec::new();
        match free_bytes(&inner.dir).await {
            Some(free) if free < need => {
                return Err(invalid(format!(
                    "not enough disk space: {max_seconds} s needs ~{} MB, {} MB free in {}",
                    need / 1_000_000,
                    free / 1_000_000,
                    inner.dir.display()
                )));
            }
            Some(_) => {}
            None => notes.push("free disk space could not be checked".to_string()),
        }

        let mut active = inner.active.lock().await;
        if active.is_some() {
            return Err(
                Error::new(ErrorCode::Busy, "a recording is already running")
                    .with_hint("recording_status / recording_stop"),
            );
        }
        let ep = inner.sp.connection().ensure_ready().await?;
        let port = ep.engine_port.ok_or_else(|| {
            Error::new(
                ErrorCode::SonicPiNotRunning,
                "the audio engine port is unknown for this runtime",
            )
            .with_hint("recording needs automatic discovery (not --spider-port/--token)")
        })?;
        let log_offset = logs::file_len(
            &inner
                .sp
                .connection()
                .config()
                .log_dir()
                .join(logs::SPIDER_LOG),
        );
        let path_str = path.display().to_string();
        let reply = engine::record_start(port, &path_str).await?;
        if !reply.ok {
            let busy = reply.message.contains("already recording");
            return Err(Error::new(
                if busy { ErrorCode::Busy } else { ErrorCode::InvalidInput },
                format!("Sonic Pi's audio engine refused to record: {}", reply.message),
            )
            .with_hint(if busy {
                "another recording is running (another sonic-pi-mcp session, or Sonic Pi's own Rec button)"
            } else {
                "check the data directory is writable"
            }));
        }

        let file = ActiveFile {
            name: name.clone(),
            path: path.clone(),
            started_unix_ms: sonic_pi::unix_ms(),
            max_seconds,
            owner_pid: std::process::id(),
        };
        if let Ok(text) = serde_json::to_string(&file) {
            let _ = std::fs::write(inner.dir.join(ACTIVE_FILE), text);
        }
        let snapshot = inner.sp.connection().snapshot();
        let watchdog = tokio::spawn(watchdog(Arc::downgrade(inner)));
        let a = Active {
            file,
            started: Instant::now(),
            engine_port: port,
            log_offset,
            version: snapshot.runtime.map(|r| r.sonic_pi_version),
            watchdog: Some(watchdog),
        };
        let mut info = inner.live_info(&a);
        info.notes = notes;
        *active = Some(a);
        tracing::info!(name = %name, max_seconds, "recording started");
        Ok(info)
    }

    pub async fn status(&self) -> Result<RecordingInfo> {
        let inner = &self.inner;
        inner.recover_orphan().await;
        if let Some(a) = inner.active.lock().await.as_ref() {
            return Ok(inner.live_info(a));
        }
        inner
            .last
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
            .ok_or_else(|| {
                Error::new(ErrorCode::NotFound, "no recording yet")
                    .with_hint("start one with recording_start")
            })
    }

    pub async fn stop(&self) -> Result<RecordingInfo> {
        let inner = &self.inner;
        let taken = inner.active.lock().await.take();
        let Some(mut a) = taken else {
            return Err(Error::new(ErrorCode::NotFound, "no recording is running")
                .with_hint("recording_status shows the last one"));
        };
        if let Some(w) = a.watchdog.take() {
            w.abort();
        }
        Ok(inner.finish(a, "stopped on request", Ending::Normal).await)
    }

    pub fn list(&self) -> Vec<String> {
        self.inner.list()
    }

    /// Recover an orphaned recording from a previous server process (normally done lazily).
    pub async fn recover_on_start(&self) {
        self.inner.recover_orphan().await;
    }

    /// Full (frozen) signal analysis of one of *our* recordings (by name, or the latest).
    pub async fn analyse(&self, name: Option<&str>) -> Result<analysis::Analysis> {
        let list = self.inner.list();
        let pick = match name {
            None | Some("latest") => list.last().cloned(),
            Some(n) => list
                .iter()
                .find(|x| x.as_str() == n || x.trim_end_matches(".wav") == n)
                .cloned(),
        };
        let Some(file) = pick else {
            return Err(
                Error::new(ErrorCode::NotFound, "no such recording").with_hint(
                    if list.is_empty() {
                        "make one with recording_start".into()
                    } else {
                        format!("recordings: {}", list.join(", "))
                    },
                ),
            );
        };
        let path = self.inner.dir.join(file);
        tokio::task::spawn_blocking(move || analysis::analyse_file(&path))
            .await
            .map_err(|e| invalid(e.to_string()))?
    }
}

impl Inner {
    fn list(&self) -> Vec<String> {
        let mut v: Vec<(std::time::SystemTime, String)> = std::fs::read_dir(&self.dir)
            .map(|d| {
                d.filter_map(|e| e.ok())
                    .filter_map(|e| {
                        let name = e
                            .file_name()
                            .to_str()
                            .filter(|n| n.ends_with(".wav"))?
                            .to_string();
                        let t = e.metadata().and_then(|m| m.modified()).ok()?;
                        Some((t, name))
                    })
                    .collect()
            })
            .unwrap_or_default();
        v.sort();
        v.into_iter().map(|(_, n)| n).collect()
    }

    fn runtime_errors(&self, offset: u64) -> Vec<LogEntry> {
        let path = self
            .sp
            .connection()
            .config()
            .log_dir()
            .join(logs::SPIDER_LOG);
        let text = logs::read_range(&path, offset, 512 * 1024).unwrap_or_default();
        let mut e = logs::parse_entries(&text);
        let skip = e.len().saturating_sub(20);
        e.drain(..skip);
        e
    }

    fn provenance(&self, started_unix_ms: u64, version: Option<String>) -> Provenance {
        let mut runs = self.sp.runs_since(started_unix_ms);
        let skip = runs.len().saturating_sub(200);
        runs.drain(..skip);
        Provenance {
            sonic_pi_version: version,
            runs,
            note: "only code sent while recording is listed; music started earlier keeps playing",
        }
    }

    fn live_info(&self, a: &Active) -> RecordingInfo {
        let header = wav::read_header(&a.file.path).ok();
        let bytes = std::fs::metadata(&a.file.path)
            .map(|m| m.len())
            .unwrap_or(0);
        RecordingInfo {
            name: a.file.name.clone(),
            path: a.file.path.display().to_string(),
            state: State::Recording,
            started_unix_ms: a.file.started_unix_ms,
            ended_unix_ms: None,
            max_seconds: a.file.max_seconds,
            seconds: header.map_or(0.0, |h| (h.seconds_on_disk() * 10.0).round() / 10.0),
            bytes,
            format: header.map(|h| h.format),
            header_repaired: false,
            stop_reason: None,
            runtime_errors: self.runtime_errors(a.log_offset),
            provenance: self.provenance(a.file.started_unix_ms, a.version.clone()),
            checks: None,
            notes: vec![format!(
                "{:.0} s elapsed, stops automatically at {} s",
                a.started.elapsed().as_secs_f64(),
                a.file.max_seconds
            )],
        }
    }

    /// Finalise a recording that is no longer active.
    async fn finish(&self, a: Active, reason: &str, ending: Ending) -> RecordingInfo {
        // Finalising takes a moment (engine stop, header, checks): never let status report
        // "no recording" in between.
        let mut provisional = self.live_info(&a);
        provisional.notes = vec![format!("finalising ({reason})")];
        *self.last.lock().unwrap_or_else(|p| p.into_inner()) = Some(provisional);

        let mut notes = Vec::new();
        let mut state = if ending == Ending::Normal {
            State::Completed
        } else {
            State::Interrupted
        };
        if ending != Ending::EngineGone {
            match engine::record_stop(a.engine_port).await {
                Ok(r) if r.ok => {}
                Ok(r) => notes.push(format!("engine: {} (it had already stopped)", r.message)),
                Err(e) => {
                    state = State::Interrupted;
                    notes.push(format!("could not reach the audio engine to stop: {e}"));
                }
            }
        }
        // Wait for the engine to write the final header.
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut header = wav::read_header(&a.file.path).ok();
        while state == State::Completed
            && header.is_some_and(|h| h.needs_repair())
            && Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(200)).await;
            header = wav::read_header(&a.file.path).ok();
        }
        let mut repaired = false;
        if header.is_some_and(|h| h.needs_repair()) {
            match wav::repair(&a.file.path) {
                Ok(h) => {
                    header = Some(h);
                    repaired = true;
                    notes.push("WAV header rewritten from the audio on disk".into());
                }
                Err(e) => {
                    state = State::Failed;
                    notes.push(format!("header repair failed: {e}"));
                }
            }
        }
        if header.is_none() {
            state = State::Failed;
            notes.push("no readable WAV file was produced".into());
        }

        let checks = if state != State::Failed {
            let p = a.file.path.clone();
            tokio::task::spawn_blocking(move || analysis::analyse_file(&p))
                .await
                .ok()
                .and_then(|r| r.ok())
                .map(|x| Checks {
                    peak_dbfs: x.peak_dbfs,
                    rms_dbfs: x.rms_dbfs,
                    clipped_samples: x.clipped_samples,
                    silence_ratio: x.silence_ratio,
                    analysed_s: x.analysed_s,
                })
        } else {
            None
        };
        if let Some(c) = &checks {
            if c.peak_dbfs < -80.0 {
                notes.push(
                    "the recording is silent: was anything playing, and is the audio engine ready?"
                        .into(),
                );
            }
            if c.clipped_samples > 0 {
                notes.push(format!(
                    "{} clipped samples in the first {} s",
                    c.clipped_samples, c.analysed_s
                ));
            }
        }

        let info = RecordingInfo {
            name: a.file.name.clone(),
            path: a.file.path.display().to_string(),
            state,
            started_unix_ms: a.file.started_unix_ms,
            ended_unix_ms: Some(sonic_pi::unix_ms()),
            max_seconds: a.file.max_seconds,
            seconds: header.map_or(0.0, |h| (h.seconds_on_disk() * 1000.0).round() / 1000.0),
            bytes: std::fs::metadata(&a.file.path)
                .map(|m| m.len())
                .unwrap_or(0),
            format: header.map(|h| h.format),
            header_repaired: repaired,
            stop_reason: Some(reason.to_string()),
            runtime_errors: self.runtime_errors(a.log_offset),
            provenance: self.provenance(a.file.started_unix_ms, a.version.clone()),
            checks,
            notes,
        };
        let _ = std::fs::remove_file(self.dir.join(ACTIVE_FILE));
        self.prune();
        tracing::info!(name = %info.name, state = ?info.state, seconds = info.seconds, "recording finished");
        *self.last.lock().unwrap_or_else(|p| p.into_inner()) = Some(info.clone());
        info
    }

    fn prune(&self) {
        let list = self.list();
        for old in list.iter().take(list.len().saturating_sub(KEEP_RECORDINGS)) {
            let _ = std::fs::remove_file(self.dir.join(old));
        }
    }

    /// Once per process: close out a recording left behind by a previous server process.
    async fn recover_orphan(&self) {
        let mut done = self.recovered.lock().await;
        if *done {
            return;
        }
        *done = true;
        let marker = self.dir.join(ACTIVE_FILE);
        let Ok(text) = std::fs::read_to_string(&marker) else {
            return;
        };
        let Ok(file) = serde_json::from_str::<ActiveFile>(&text) else {
            let _ = std::fs::remove_file(&marker);
            return;
        };
        if file.owner_pid != std::process::id() && process_alive(file.owner_pid).await {
            // Another live server (e.g. another Claude Code session) owns it: leave it alone.
            return;
        }
        // Only touch files inside our recordings directory.
        if file.path.parent() != Some(self.dir.as_path()) {
            let _ = std::fs::remove_file(&marker);
            return;
        }
        let mut engine_gone = true;
        let mut port = 0;
        // The engine cannot be asked what it is recording, and record_stop stops whatever it is.
        // Only send it if our file is still growing (the engine writes ~288 KB/s even in silence);
        // otherwise a stale marker could stop an unrelated recording (e.g. Sonic Pi's Rec button).
        let size0 = std::fs::metadata(&file.path).map(|m| m.len()).unwrap_or(0);
        tokio::time::sleep(Duration::from_millis(1200)).await;
        let growing = std::fs::metadata(&file.path).map(|m| m.len()).unwrap_or(0) > size0;
        if !growing {
            tracing::info!(
                "orphaned recording {} is not growing; not stopping the engine",
                file.path.display()
            );
        } else if let Ok(ep) = self.sp.connection().ensure_ready().await {
            if let Some(p) = ep.engine_port {
                port = p;
                // Stop it only if the engine says it is recording *this* file.
                if let Ok(r) = engine::record_stop(p).await {
                    engine_gone = !(r.ok && r.message == file.path.display().to_string());
                    if r.ok && engine_gone {
                        tracing::warn!(
                            "stopped an unrelated engine recording during orphan recovery: {}",
                            r.message
                        );
                    }
                }
            }
        }
        let a = Active {
            file,
            started: Instant::now(),
            engine_port: port,
            // Errors from before this process started can't be attributed reliably: report none.
            log_offset: logs::file_len(
                &self
                    .sp
                    .connection()
                    .config()
                    .log_dir()
                    .join(logs::SPIDER_LOG),
            ),
            version: None,
            watchdog: None,
        };
        let mut info = self
            .finish(
                a,
                "the server restarted while recording",
                Ending::EngineGone,
            )
            .await;
        if !engine_gone {
            info.notes
                .push("the recording was still running and has been stopped".into());
        }
        *self.last.lock().unwrap_or_else(|p| p.into_inner()) = Some(info);
    }
}

/// The engine writes ~288 KB/s continuously, even in silence (runtime-verified), so a file that
/// stops growing means the engine crashed or stalled.
const STALL_PROBE: Duration = Duration::from_secs(3);
const STALL_GIVE_UP: Duration = Duration::from_secs(6);

/// Enforce `max_seconds`; detect Sonic Pi stopping, restarting or its engine crashing mid-take.
async fn watchdog(inner: Weak<Inner>) {
    let mut last_size = 0u64;
    let mut last_growth = Instant::now();
    loop {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let Some(inner) = inner.upgrade() else { return };
        let (expired, path, port) = {
            let guard = inner.active.lock().await;
            let Some(a) = guard.as_ref() else { return };
            (
                a.started.elapsed().as_secs_f64() >= a.file.max_seconds,
                a.file.path.clone(),
                a.engine_port,
            )
        };

        let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        if size > last_size {
            last_size = size;
            last_growth = Instant::now();
        }
        let mut ending: Option<(Ending, &str)> = None;
        let stalled_for = last_growth.elapsed();
        if !expired && stalled_for >= STALL_PROBE {
            let reachable = tokio::time::timeout(
                Duration::from_secs(1),
                tokio::net::TcpStream::connect(("127.0.0.1", port)),
            )
            .await
            .is_ok_and(|c| c.is_ok());
            if !reachable {
                ending = Some((
                    Ending::EngineGone,
                    "Sonic Pi's audio engine went away during the recording (Sonic Pi quit, restarted or crashed)",
                ));
            } else if stalled_for >= STALL_GIVE_UP {
                ending = Some((
                    Ending::Stalled,
                    "Sonic Pi's audio engine stopped writing the recording",
                ));
            }
        }
        // Deliberately no spider/handshake check here: a busy or briefly unreachable spider says
        // nothing about the engine, and treating it as "engine gone" used to truncate a file the
        // engine was still writing. A real engine crash or Sonic Pi restart shows up above as a
        // file that stops growing (and usually an unreachable engine port).
        if expired && ending.is_none() {
            ending = Some((Ending::Normal, "max_seconds reached"));
        }
        if let Some((how, reason)) = ending {
            let taken = inner.active.lock().await.take();
            if let Some(mut a) = taken {
                a.watchdog = None; // this task; it ends right after finishing
                inner.finish(a, reason, how).await;
            }
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_restricted() {
        assert!(check_name("take-1_a").is_ok());
        for bad in ["", "A", "../x", "a b", "a.wav", &"a".repeat(65)] {
            assert!(check_name(bad).is_err(), "{bad}");
        }
    }

    #[tokio::test]
    async fn df_parses_free_space() {
        if cfg!(unix) {
            assert!(free_bytes(Path::new("/")).await.unwrap_or(0) > 0);
        }
    }
}
