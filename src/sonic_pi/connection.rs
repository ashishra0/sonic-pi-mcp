//! Connection supervisor: owns the discovered runtime credentials and the connection state.
//!
//! There is no background polling. Every operation calls [`Connection::ensure_ready`], which
//! re-runs discovery (one `ps` call or one small log read) and re-handshakes only when the
//! runtime's fingerprint changed or the previous attempt failed. That is enough to notice
//! launches, restarts and port changes on the next call, without any task to leak.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use serde::Serialize;

use crate::config::Config;
use crate::error::{Error, ErrorCode, Result};
use crate::sonic_pi::discovery::{self, Endpoint, EndpointInfo};
use crate::sonic_pi::logs::{self, EngineHealth};
use crate::sonic_pi::protocol::{self, AckKind};
use crate::sonic_pi::transport::Transport;

/// Sources without a pid (gui.log, override) can't prove the runtime is still alive, so a
/// cached handshake is only trusted this long before re-probing.
const UNVERIFIABLE_SOURCE_TTL: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Undiscovered,
    Discovering,
    Connecting,
    Ready,
    Degraded,
    Unavailable,
    Reconnecting,
}

#[derive(Debug, Clone, Serialize)]
pub struct RuntimeInfo {
    pub sonic_pi_version: String,
    pub ruby_version: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Snapshot {
    pub state: State,
    /// True when started with --allow-unrestricted-ruby (host-access guard rail off).
    pub unrestricted_ruby: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<EndpointInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime: Option<RuntimeInfo>,
    pub audio_engine: EngineHealth,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<Error>,
    /// Seconds since the Unix epoch of the last state change.
    pub since: u64,
    pub handshakes: u64,
    /// Times a different runtime instance replaced a previous one (restarts, port changes).
    pub runtime_changes: u64,
}

struct Inner {
    state: State,
    endpoint: Option<Endpoint>,
    runtime: Option<RuntimeInfo>,
    audio_engine: EngineHealth,
    last_error: Option<Error>,
    since: SystemTime,
    verified_at: Option<Instant>,
    /// Fingerprint of the last runtime that passed a handshake; survives "not running" periods
    /// so a quit + relaunch still counts as a runtime change.
    verified_fp: Option<(u16, i32, Option<u32>)>,
    handshakes: u64,
    runtime_changes: u64,
}

pub struct Connection {
    cfg: Config,
    transport: Transport,
    inner: Mutex<Inner>,
    /// Serialises discovery + handshake so concurrent calls don't probe Sonic Pi twice.
    refresh: tokio::sync::Mutex<()>,
    counter: AtomicU64,
    /// Random per process: makes request ids unguessable, so other local processes can't
    /// forge acknowledgements for them.
    nonce: u64,
}

impl Connection {
    pub async fn new(cfg: Config) -> std::io::Result<Self> {
        Ok(Self {
            cfg,
            transport: Transport::bind().await?,
            inner: Mutex::new(Inner {
                state: State::Undiscovered,
                endpoint: None,
                runtime: None,
                audio_engine: EngineHealth::Unknown,
                last_error: None,
                since: SystemTime::now(),
                verified_at: None,
                verified_fp: None,
                handshakes: 0,
                runtime_changes: 0,
            }),
            refresh: tokio::sync::Mutex::new(()),
            counter: AtomicU64::new(0),
            nonce: {
                use std::hash::{BuildHasher, Hasher};
                // RandomState is seeded from the OS RNG per process.
                let mut h = std::collections::hash_map::RandomState::new().build_hasher();
                h.write_u128(
                    SystemTime::now()
                        .duration_since(SystemTime::UNIX_EPOCH)
                        .map(|d| d.as_nanos())
                        .unwrap_or(0),
                );
                h.finish()
            },
        })
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    pub fn transport(&self) -> &Transport {
        &self.transport
    }

    /// Unique per process and per call; also used as the Sonic Pi workspace name so log
    /// entries can be matched to requests.
    pub fn next_request_id(&self) -> String {
        let n = self.counter.fetch_add(1, Ordering::Relaxed) + 1;
        format!("sonic-pi-mcp-{:016x}-{n}", self.nonce)
    }

    fn inner(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn set_state(&self, state: State) {
        let mut i = self.inner();
        if i.state != state {
            tracing::info!(from = ?i.state, to = ?state, "connection state change");
            i.state = state;
            i.since = SystemTime::now();
        }
    }

    pub fn snapshot(&self) -> Snapshot {
        let i = self.inner();
        Snapshot {
            state: i.state,
            unrestricted_ruby: self.cfg.allow_unrestricted_ruby,
            endpoint: i.endpoint.as_ref().map(EndpointInfo::from),
            runtime: i.runtime.clone(),
            audio_engine: i.audio_engine,
            last_error: i.last_error.clone(),
            since: i
                .since
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
            handshakes: i.handshakes,
            runtime_changes: i.runtime_changes,
        }
    }

    /// Forget cached credentials, e.g. after Sonic Pi rejected our token or stopped answering.
    pub fn invalidate(&self, err: Error) {
        tracing::warn!("invalidating Sonic Pi connection: {err}");
        self.set_state(State::Unavailable);
        self.inner().last_error = Some(err);
        // Keep `endpoint` so a later discovery of the same instance counts as unchanged-but-retry
        // and a different one counts as a runtime change.
    }

    /// Make sure we have a verified runtime and return its endpoint.
    pub async fn ensure_ready(&self) -> Result<Endpoint> {
        self.refresh_inner(false).await
    }

    /// Like `ensure_ready` but always re-handshakes.
    pub async fn reconnect(&self) -> Result<Endpoint> {
        self.refresh_inner(true).await
    }

    async fn refresh_inner(&self, force: bool) -> Result<Endpoint> {
        let _guard = self.refresh.lock().await;

        let (prev_state, prev_fp, verified_at) = {
            let i = self.inner();
            (
                i.state,
                i.endpoint.as_ref().map(Endpoint::fingerprint),
                i.verified_at,
            )
        };
        if prev_state == State::Undiscovered {
            self.set_state(State::Discovering);
        }

        let found = discovery::discover(&self.cfg).await;
        let Some(ep) = found.endpoint else {
            let err = Error::new(
                ErrorCode::SonicPiNotRunning,
                "no running Sonic Pi runtime was found",
            )
            .with_hint(format!(
                "Start Sonic Pi and wait for it to finish booting, then retry. Discovery notes: {}",
                found.notes.join("; ")
            ));
            let mut i = self.inner();
            if i.state != State::Unavailable {
                i.state = State::Unavailable;
                i.since = SystemTime::now();
            }
            i.endpoint = None;
            i.runtime = None;
            i.audio_engine = EngineHealth::Unknown;
            i.last_error = Some(err.clone());
            return Err(err);
        };

        let last_verified = self.inner().verified_fp;
        let changed = last_verified.is_some_and(|fp| fp != ep.fingerprint());
        let healthy = matches!(prev_state, State::Ready | State::Degraded);
        let fresh =
            ep.pid.is_some() || verified_at.is_some_and(|t| t.elapsed() < UNVERIFIABLE_SOURCE_TTL);
        if !force && !changed && healthy && prev_fp.is_some() && fresh {
            self.update_engine_health();
            return Ok(ep);
        }

        if changed {
            tracing::info!(
                "Sonic Pi runtime changed (restart or port change); discarding old credentials"
            );
            self.inner().runtime = None;
        }
        self.set_state(if prev_fp.is_some() {
            State::Reconnecting
        } else {
            State::Connecting
        });
        self.inner().endpoint = Some(ep.clone());

        match self.handshake(&ep).await {
            Ok(info) => {
                {
                    let mut i = self.inner();
                    i.runtime = Some(info);
                    i.last_error = None;
                    i.handshakes += 1;
                    i.verified_at = Some(Instant::now());
                    // Count a change once, when the new runtime is actually verified.
                    if changed {
                        i.runtime_changes += 1;
                    }
                    i.verified_fp = Some(ep.fingerprint());
                }
                self.update_engine_health();
                Ok(ep)
            }
            // BUSY is our own back-pressure, not a statement about Sonic Pi.
            Err(err) if err.code == ErrorCode::Busy => Err(err),
            Err(err) => {
                self.set_state(State::Unavailable);
                self.inner().last_error = Some(err.clone());
                Err(err)
            }
        }
    }

    fn update_engine_health(&self) {
        let path = self.cfg.log_dir().join(logs::SPIDER_LOG);
        let health = logs::read_tail(&path, 1024 * 1024)
            .map(|t| logs::engine_health(&t))
            .unwrap_or(EngineHealth::Unknown);
        let mut i = self.inner();
        i.audio_engine = health;
        let state = if health == EngineHealth::Failed {
            State::Degraded
        } else {
            State::Ready
        };
        if i.state != state {
            i.state = state;
            i.since = SystemTime::now();
        }
    }

    /// Run a silent probe and wait for its pong. Proves the token is valid and that the runtime
    /// can reach our ack socket.
    pub async fn handshake(&self, ep: &Endpoint) -> Result<RuntimeInfo> {
        let id = self.next_request_id();
        let mut pending = self.transport.register(id.clone(), true)?;
        let log_path = self.cfg.log_dir().join(logs::SPIDER_LOG);
        let log_offset = logs::file_len(&log_path);

        let code = protocol::probe_code(self.transport.ack_port(), &id);
        let bytes = protocol::encode_run_code(ep.token, &code, &id, true)
            .map_err(|e| Error::new(ErrorCode::TransportError, e))?;
        self.transport.send(ep.spider_port, &bytes).await?;

        if let Some(AckKind::Pong {
            sonic_pi_version,
            ruby_version,
        }) = pending.next(self.cfg.ack_timeout).await
        {
            return Ok(RuntimeInfo {
                sonic_pi_version,
                ruby_version,
            });
        }

        let new_log = logs::read_range(&log_path, log_offset, 256 * 1024).unwrap_or_default();
        if new_log.contains(&format!("Invalid token: {} - ignoring", ep.token)) {
            return Err(Error::new(
                ErrorCode::StaleCredentials,
                "Sonic Pi rejected the discovered token (the credentials belong to an older session)",
            )
            .with_hint("Sonic Pi probably restarted; call sonic_pi_reconnect, or restart Sonic Pi if this persists"));
        }
        Err(Error::new(
            ErrorCode::HandshakeFailed,
            format!(
                "Sonic Pi did not answer the handshake on 127.0.0.1:{} within {} ms",
                ep.spider_port,
                self.cfg.ack_timeout.as_millis()
            ),
        )
        .with_hint(
            "Sonic Pi may still be booting, or the discovered port is stale. Wait for the Sonic Pi \
             window to finish loading and retry; run sonic_pi_doctor for details",
        ))
    }
}
