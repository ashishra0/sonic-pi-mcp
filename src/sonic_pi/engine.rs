//! Minimal client for SuperSonic, Sonic Pi 5's audio engine, used for engine-level recording.
//!
//! Runtime-verified (docs/RELIABILITY.md, engine experiments): the engine accepts commands over TCP with
//! a 4-byte big-endian length prefix per OSC packet (UDP commands were ignored), replies
//! `<address>.reply [ok:int, path-or-message:string]`, and keeps recording after the connection
//! closes. Sonic Pi's own `headless-record.rb` records the same way.

use std::time::Duration;

use rosc::{OscMessage, OscPacket, OscType};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::error::{Error, ErrorCode, Result};

const TIMEOUT: Duration = Duration::from_secs(3);
const MAX_REPLY: usize = 64 * 1024;

/// Outcome of one engine command: SuperSonic's `ok` flag and its message (path or reason).
#[derive(Debug, Clone, PartialEq)]
pub struct Reply {
    pub ok: bool,
    pub message: String,
}

fn transport(msg: impl Into<String>) -> Error {
    Error::new(ErrorCode::TransportError, msg)
        .with_hint("is Sonic Pi running? check sonic_pi_status")
}

/// Send `addr args` to the engine and wait for `addr.reply`.
pub async fn command(port: u16, addr: &str, args: Vec<OscType>) -> Result<Reply> {
    let packet = rosc::encoder::encode(&OscPacket::Message(OscMessage {
        addr: addr.to_string(),
        args,
    }))
    .map_err(|e| transport(format!("OSC encode failed: {e}")))?;
    let expect = format!("{addr}.reply");
    let fut = async {
        let mut s = TcpStream::connect(("127.0.0.1", port)).await?;
        let len = u32::try_from(packet.len()).map_err(std::io::Error::other)?;
        s.write_all(&len.to_be_bytes()).await?;
        s.write_all(&packet).await?;
        loop {
            let mut len = [0u8; 4];
            s.read_exact(&mut len).await?;
            let n = u32::from_be_bytes(len) as usize;
            if n > MAX_REPLY {
                return Err(std::io::Error::other("oversized reply"));
            }
            let mut buf = vec![0u8; n];
            s.read_exact(&mut buf).await?;
            // Other traffic on the connection (notifications) is skipped.
            if let Some(r) = parse_reply(&buf, &expect) {
                return Ok(r);
            }
        }
    };
    match tokio::time::timeout(TIMEOUT, fut).await {
        Ok(Ok(r)) => Ok(r),
        Ok(Err(e)) => Err(transport(format!("audio engine on 127.0.0.1:{port}: {e}"))),
        Err(_) => Err(transport(format!(
            "audio engine did not answer {addr} within {}s",
            TIMEOUT.as_secs()
        ))),
    }
}

fn parse_reply(buf: &[u8], expect: &str) -> Option<Reply> {
    // The length-prefixed payload is a plain OSC packet.
    let Ok((_, OscPacket::Message(m))) = rosc::decoder::decode_udp(buf) else {
        return None;
    };
    if m.addr != expect {
        return None;
    }
    let ok = matches!(m.args.first(), Some(OscType::Int(1)));
    let message = match m.args.get(1) {
        Some(OscType::String(s)) => s.chars().take(1000).collect(),
        _ => String::new(),
    };
    Some(Reply { ok, message })
}

pub async fn record_start(port: u16, path: &str) -> Result<Reply> {
    command(
        port,
        "/supersonic/record/start",
        vec![
            OscType::String(path.to_string()),
            OscType::String("wav".into()),
            OscType::Int(24),
        ],
    )
    .await
}

pub async fn record_stop(port: u16) -> Result<Reply> {
    command(port, "/supersonic/record/stop", vec![]).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(addr: &str, ok: i32, msg: &str) -> Vec<u8> {
        rosc::encoder::encode(&OscPacket::Message(OscMessage {
            addr: addr.into(),
            args: vec![OscType::Int(ok), OscType::String(msg.into())],
        }))
        .unwrap()
    }

    #[test]
    fn parses_verified_reply_shapes() {
        let r = parse_reply(
            &reply("/supersonic/record/start.reply", 1, "/x.wav"),
            "/supersonic/record/start.reply",
        );
        assert_eq!(
            r,
            Some(Reply {
                ok: true,
                message: "/x.wav".into()
            })
        );
        let r = parse_reply(
            &reply("/supersonic/record/stop.reply", 0, "not recording"),
            "/supersonic/record/stop.reply",
        );
        assert!(!r.unwrap().ok);
        assert!(parse_reply(&reply("/other", 1, ""), "/supersonic/record/stop.reply").is_none());
        assert!(parse_reply(b"\x00\x01junk", "/a.reply").is_none());
    }

    #[tokio::test]
    async fn closed_port_is_a_transport_error() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        drop(l);
        assert_eq!(
            record_stop(port).await.unwrap_err().code,
            ErrorCode::TransportError
        );
    }
}
