//! UDP transport: sends OSC to Sonic Pi and routes acknowledgements back to waiting requests.
//!
//! One socket bound to 127.0.0.1 is used for both directions. A single receiver task decodes
//! incoming datagrams and forwards each [`Ack`](super::protocol::Ack) to the request that registered its id. The
//! waiter map is bounded (`MAX_PENDING`) and entries are removed when the waiter is dropped,
//! so timeouts and cancelled MCP requests cannot leak memory.

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};

use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::error::{Error, ErrorCode, Result};
use crate::sonic_pi::protocol::{self, AckKind};

pub const MAX_PENDING: usize = 32;
/// Extra slots only handshake probes may use, so a burst of long runs can't make
/// `stop`/`status` misreport Sonic Pi as unresponsive.
const PROBE_RESERVE: usize = 4;
/// Each request gets at most started + evaluated/error, or a pong. Extra acks are dropped.
const PER_REQUEST_CAPACITY: usize = 4;
/// macOS caps UDP datagrams at 9216 bytes unless SO_SNDBUF is raised (RESEARCH.md §7).
const SEND_BUFFER_BYTES: usize = 64 * 1024;

type Waiters = Arc<Mutex<HashMap<String, mpsc::Sender<AckKind>>>>;

pub struct Transport {
    socket: Arc<UdpSocket>,
    ack_port: u16,
    waiters: Waiters,
    receiver: JoinHandle<()>,
}

/// A registered request. Dropping it unregisters the id.
#[derive(Debug)]
pub struct Pending {
    id: String,
    rx: mpsc::Receiver<AckKind>,
    waiters: Waiters,
}

impl Pending {
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Next ack for this request, or `None` on timeout.
    pub async fn next(&mut self, timeout: std::time::Duration) -> Option<AckKind> {
        tokio::time::timeout(timeout, self.rx.recv())
            .await
            .ok()
            .flatten()
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        lock(&self.waiters).remove(&self.id);
    }
}

impl Drop for Transport {
    fn drop(&mut self) {
        self.receiver.abort();
    }
}

/// Poison-tolerant lock: a panic elsewhere must not take the transport down.
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl Transport {
    pub async fn bind() -> std::io::Result<Self> {
        let std_socket = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
        socket2::SockRef::from(&std_socket).set_send_buffer_size(SEND_BUFFER_BYTES)?;
        std_socket.set_nonblocking(true)?;
        let socket = Arc::new(UdpSocket::from_std(std_socket)?);
        let ack_port = socket.local_addr()?.port();
        let waiters: Waiters = Arc::default();
        let receiver = tokio::spawn(receive_loop(socket.clone(), waiters.clone()));
        Ok(Self {
            socket,
            ack_port,
            waiters,
            receiver,
        })
    }

    pub fn ack_port(&self) -> u16 {
        self.ack_port
    }

    pub fn register(&self, id: String, probe: bool) -> Result<Pending> {
        let mut map = lock(&self.waiters);
        let limit = if probe {
            MAX_PENDING + PROBE_RESERVE
        } else {
            MAX_PENDING
        };
        if map.len() >= limit {
            return Err(
                Error::new(ErrorCode::Busy, "too many Sonic Pi requests in flight")
                    .with_hint("wait for earlier requests to finish and try again"),
            );
        }
        let (tx, rx) = mpsc::channel(PER_REQUEST_CAPACITY);
        map.insert(id.clone(), tx);
        Ok(Pending {
            id,
            rx,
            waiters: self.waiters.clone(),
        })
    }

    pub async fn send(&self, port: u16, bytes: &[u8]) -> Result<()> {
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        match self.socket.send_to(bytes, addr).await {
            Ok(n) if n == bytes.len() => Ok(()),
            Ok(n) => Err(Error::new(
                ErrorCode::TransportError,
                format!("partial send: {n} of {} bytes", bytes.len()),
            )),
            Err(e) => Err(Error::new(
                ErrorCode::TransportError,
                format!("failed to send OSC to 127.0.0.1:{port}: {e}"),
            )),
        }
    }

    #[cfg(test)]
    fn pending_count(&self) -> usize {
        lock(&self.waiters).len()
    }
}

async fn receive_loop(socket: Arc<UdpSocket>, waiters: Waiters) {
    let mut buf = vec![0u8; 65_536];
    loop {
        let (n, from) = match socket.recv_from(&mut buf).await {
            Ok(v) => v,
            Err(e) => {
                // Transient (e.g. ICMP-induced) errors: log and back off briefly instead of spinning.
                tracing::debug!("ack socket receive error: {e}");
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                continue;
            }
        };
        if !from.ip().is_loopback() {
            continue;
        }
        for ack in protocol::decode_acks(&buf[..n]) {
            let tx = lock(&waiters).get(&ack.id).cloned();
            match tx {
                // try_send: never block the receiver on a slow or full waiter.
                Some(tx) => {
                    let _ = tx.try_send(ack.kind);
                }
                None => tracing::debug!(id = %ack.id, "ack for unknown or expired request"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    async fn send_ack(port: u16, addr: &str, id: &str) {
        let bytes = rosc::encoder::encode(&rosc::OscPacket::Message(rosc::OscMessage {
            addr: addr.into(),
            args: vec![rosc::OscType::String(id.into())],
        }))
        .unwrap();
        let s = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        s.send_to(&bytes, ("127.0.0.1", port)).await.unwrap();
    }

    #[tokio::test]
    async fn routes_acks_to_the_right_waiter() {
        let t = Transport::bind().await.unwrap();
        let mut a = t.register("a".into(), false).unwrap();
        let mut b = t.register("b".into(), false).unwrap();
        send_ack(t.ack_port(), "/sonic-pi-mcp/started", "b").await;
        send_ack(t.ack_port(), "/sonic-pi-mcp/evaluated", "a").await;
        assert_eq!(b.next(Duration::from_secs(1)).await, Some(AckKind::Started));
        assert_eq!(
            a.next(Duration::from_secs(1)).await,
            Some(AckKind::Evaluated)
        );
        assert_eq!(a.next(Duration::from_millis(50)).await, None);
    }

    #[tokio::test]
    async fn dropping_pending_unregisters_and_capacity_is_bounded() {
        let t = Transport::bind().await.unwrap();
        let all: Vec<_> = (0..MAX_PENDING)
            .map(|i| t.register(i.to_string(), false).unwrap())
            .collect();
        assert_eq!(
            t.register("x".into(), false).unwrap_err().code,
            ErrorCode::Busy
        );
        let probe = t
            .register("probe".into(), true)
            .expect("probes have reserved slots");
        drop(probe);
        drop(all);
        assert_eq!(t.pending_count(), 0);
        assert!(t.register("x".into(), false).is_ok());
    }

    #[tokio::test]
    async fn sends_datagrams_larger_than_macos_default_limit() {
        let t = Transport::bind().await.unwrap();
        let sink = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = sink.local_addr().unwrap().port();
        t.send(port, &vec![b'x'; 60_000]).await.unwrap();
    }

    #[tokio::test]
    async fn survives_garbage_datagrams() {
        let t = Transport::bind().await.unwrap();
        let s = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        for junk in [&b""[..], b"\xff\xff", b"/sonic-pi-mcp/started\0\0\0"] {
            s.send_to(junk, ("127.0.0.1", t.ack_port())).await.unwrap();
        }
        let mut p = t.register("ok".into(), false).unwrap();
        send_ack(t.ack_port(), "/sonic-pi-mcp/started", "ok").await;
        assert_eq!(p.next(Duration::from_secs(1)).await, Some(AckKind::Started));
    }
}
