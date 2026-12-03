//! A simulated Sonic Pi spider runtime for tests.
//!
//! It reproduces the behaviour observed on the real Sonic Pi 5.0 runtime (docs/RESEARCH.md):
//! - `/run-code token code workspace silent` and `/stop-all-jobs token` over UDP on localhost
//! - wrong token: silently ignored + `Invalid token: N - ignoring /run-code API call` in spider.log
//! - wrapped code: replies to the `osc_send` acks embedded in the code (started/evaluated/error/pong)
//! - errors: v5 `[ruby-error]` blocks in spider.log, tagged with the workspace name
//! - discovery: writes `daemon_stdout:` lines to gui.log like the Qt GUI does
//!
//! Scenario markers inside the submitted code select faults:
//! `SIM_DROP` (packet lost), `SIM_SYNTAX`, `SIM_RAISE`, `SIM_SLOW` (top level never finishes),
//! `SIM_EOF` (missing end), `SIM_PREPARSE`, `SIM_DELAY` (acks 300 ms late), `SIM_JUNK` (garbage datagrams first), `SIM_DUP` (acks twice).

#![allow(dead_code)]

pub mod mcp_client;

use std::io::Write;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use rosc::{OscMessage, OscPacket, OscType};
use tokio::net::UdpSocket;
use tokio::task::JoinHandle;

#[derive(Default)]
pub struct Counters {
    /// User code runs accepted (probes excluded).
    pub runs: AtomicUsize,
    pub probes: AtomicUsize,
    pub stops: AtomicUsize,
    pub rejected_tokens: AtomicUsize,
    /// When set, probes are not answered (runtime alive but not responding).
    pub mute_pongs: AtomicBool,
    /// User code received (latest last, bounded).
    pub codes: std::sync::Mutex<Vec<String>>,
}

pub struct Sim {
    pub home: PathBuf,
    pub port: u16,
    pub token: i32,
    pub counters: Arc<Counters>,
    task: Option<JoinHandle<()>>,
    /// Simulated SuperSonic audio engine (TCP, recording).
    pub engine_port: u16,
    engine: Option<JoinHandle<()>>,
    recorder: Arc<std::sync::Mutex<Option<EngineRecording>>>,
    boot: u32,
}

/// An in-progress engine recording: the file and the task appending audio to it.
pub struct EngineRecording {
    pub path: PathBuf,
    writer: JoinHandle<()>,
}

impl Drop for Sim {
    fn drop(&mut self) {
        if let Some(t) = self.task.take() {
            t.abort();
        }
    }
}

fn log_line(home: &Path, text: &str) {
    let path = home.join("log/spider.log");
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    for l in text.lines() {
        writeln!(f, "[12:00:00.000] {l}").unwrap();
    }
}

impl Sim {
    /// Start a runtime whose files live in `home` (created if needed).
    pub async fn start_in(home: &Path) -> Sim {
        std::fs::create_dir_all(home.join("log")).unwrap();
        let mut sim = Sim {
            home: home.to_path_buf(),
            port: 0,
            token: 0,
            counters: Arc::default(),
            task: None,
            engine_port: 0,
            engine: None,
            recorder: Arc::default(),
            boot: 0,
        };
        sim.boot_runtime(0, true).await;
        sim
    }

    async fn boot_runtime(&mut self, port: u16, write_gui_log: bool) {
        self.kill();
        // Let the aborted tasks drop their sockets so the port can be rebound.
        tokio::task::yield_now().await;
        self.boot += 1;
        let engine = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        self.engine_port = engine.local_addr().unwrap().port();
        self.engine = Some(tokio::spawn(serve_engine(engine, self.recorder.clone())));
        let socket = loop {
            match UdpSocket::bind((Ipv4Addr::LOCALHOST, port)).await {
                Ok(s) => break s,
                Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        };
        self.port = socket.local_addr().unwrap().port();
        // Real tokens are random signed int32 and often negative.
        self.token = -(1_000_000 + i32::from(self.port) * 7 + i32::try_from(self.boot).unwrap());
        if write_gui_log {
            self.write_gui_log();
        }
        log_line(&self.home, "Spider - Booted Successfully.");
        let state = Arc::new(Runtime {
            home: self.home.clone(),
            token: self.token,
            counters: self.counters.clone(),
        });
        self.task = Some(tokio::spawn(serve(socket, state)));
    }

    pub fn write_gui_log(&self) {
        let text = format!(
            "[12:00:00.000] [API] [INFO ] : Reading Boot Daemon output...\n\
             [12:00:00.000] [API] [INFO ] : daemon_stdout: 1\n\
             [12:00:00.000] [API] [INFO ] : daemon_stdout: 2\n\
             [12:00:00.000] [API] [INFO ] : daemon_stdout: {}\n\
             [12:00:00.000] [API] [INFO ] : daemon_stdout: {}\n\
             [12:00:00.000] [API] [INFO ] : daemon_stdout: 4560\n\
             [12:00:00.000] [API] [INFO ] : daemon_stdout: {}\n\
             [12:00:00.000] [API] [INFO ] : Setting up OSC sender to Spider\n",
            self.port, self.engine_port, self.token
        );
        std::fs::write(self.home.join("log/gui.log"), text).unwrap();
    }

    /// Simulate a Sonic Pi restart: new port and token, gui.log rewritten.
    pub async fn restart(&mut self) {
        self.boot_runtime(0, true).await;
    }

    /// Restart on the same port with a new token, leaving gui.log at the old token
    /// (the GUI hasn't rewritten it yet).
    pub async fn restart_same_port_keeping_stale_gui_log(&mut self) {
        self.boot_runtime(self.port, false).await;
    }

    /// Quit Sonic Pi: socket closed, gui.log left behind (stale), like the real app.
    /// Quit/crash Sonic Pi: spider and engine gone, gui.log left behind (stale), and any
    /// recording left with its placeholder header, like the real thing.
    pub fn kill(&mut self) {
        if let Some(t) = self.task.take() {
            t.abort();
        }
        if let Some(t) = self.engine.take() {
            t.abort();
        }
        if let Some(r) = self.recorder.lock().unwrap().take() {
            r.writer.abort();
        }
    }

    /// Only the audio engine crashes (SIGKILL): the spider keeps running with the same
    /// port and token, and the recording is left with placeholder header sizes.
    pub fn crash_engine(&mut self) {
        if let Some(t) = self.engine.take() {
            t.abort();
        }
        if let Some(r) = self.recorder.lock().unwrap().take() {
            r.writer.abort();
        }
    }

    pub fn is_recording(&self) -> bool {
        self.recorder.lock().unwrap().is_some()
    }

    pub fn append_log(&self, text: &str) {
        log_line(&self.home, text);
    }

    pub fn runs(&self) -> usize {
        self.counters.runs.load(Ordering::SeqCst)
    }

    pub fn codes(&self) -> Vec<String> {
        self.counters.codes.lock().unwrap().clone()
    }

    pub fn last_code(&self) -> String {
        self.codes().last().cloned().unwrap_or_default()
    }

    pub fn stops(&self) -> usize {
        self.counters.stops.load(Ordering::SeqCst)
    }
}

struct Runtime {
    home: PathBuf,
    token: i32,
    counters: Arc<Counters>,
}

async fn serve(socket: UdpSocket, rt: Arc<Runtime>) {
    let socket = Arc::new(socket);
    let mut buf = vec![0u8; 65_536];
    while let Ok((n, _)) = socket.recv_from(&mut buf).await {
        let Ok((_, OscPacket::Message(m))) = rosc::decoder::decode_udp(&buf[..n]) else {
            continue;
        };
        let token = match m.args.first() {
            Some(OscType::Int(t)) => *t,
            _ => continue,
        };
        if token != rt.token {
            rt.counters.rejected_tokens.fetch_add(1, Ordering::SeqCst);
            log_line(
                &rt.home,
                &format!("Invalid token: {token} - ignoring {} API call", m.addr),
            );
            continue;
        }
        match m.addr.as_str() {
            "/stop-all-jobs" => {
                rt.counters.stops.fetch_add(1, Ordering::SeqCst);
            }
            "/run-code" => {
                let (Some(OscType::String(code)), Some(OscType::String(ws))) =
                    (m.args.get(1), m.args.get(2))
                else {
                    continue;
                };
                // Like Sonic Pi's `run_file`: a new Run whose workspace is the file path.
                let (code, ws) = match code
                    .strip_prefix("run_file '")
                    .and_then(|r| r.strip_suffix('\''))
                {
                    Some(path) => match std::fs::read_to_string(path) {
                        Ok(c) => (c, path.to_string()),
                        Err(_) => continue,
                    },
                    None => (code.clone(), ws.clone()),
                };
                // Each job evaluates concurrently in Sonic Pi, so don't block the API loop.
                tokio::spawn(run_code(socket.clone(), rt.clone(), code, ws));
            }
            _ => {}
        }
    }
}

/// Extract (ack port, request id) from the first `osc_send` in wrapped/probe code.
fn ack_target(code: &str) -> Option<(u16, String)> {
    let rest = code.split_once("osc_send \"127.0.0.1\", ")?.1;
    let (port, rest) = rest.split_once(',')?;
    let rest = rest.split_once("\", \"")?.1;
    let id = rest.split('"').next()?;
    Some((port.trim().parse().ok()?, id.to_string()))
}

async fn send(socket: &UdpSocket, port: u16, path: &str, args: Vec<String>) {
    let msg = OscPacket::Message(OscMessage {
        addr: format!("/sonic-pi-mcp/{path}"),
        args: args.into_iter().map(OscType::String).collect(),
    });
    let bytes = rosc::encoder::encode(&msg).unwrap();
    let _ = socket
        .send_to(&bytes, SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
        .await;
}

async fn run_code(socket: Arc<UdpSocket>, rt: Arc<Runtime>, code: String, ws: String) {
    let Some((port, id)) = ack_target(&code) else {
        return;
    };

    if code.contains("/sonic-pi-mcp/pong") {
        rt.counters.probes.fetch_add(1, Ordering::SeqCst);
        if !rt.counters.mute_pongs.load(Ordering::SeqCst) {
            send(
                &socket,
                port,
                "pong",
                vec![id, "v5.0-sim".into(), "4.0.5".into()],
            )
            .await;
        }
        return;
    }

    rt.counters.runs.fetch_add(1, Ordering::SeqCst);
    {
        let mut codes = rt.counters.codes.lock().unwrap();
        codes.push(code.clone());
        if codes.len() > 500 {
            codes.remove(0);
        }
    }
    // Like Sonic Pi 5: recording_save writes the recorded main mix as a 24-bit WAV.
    if let Some(rest) = code.split_once("recording_save '").map(|(_, r)| r)
        && let Some(path) = rest.split('\'').next()
    {
        write_test_wav(std::path::Path::new(path));
    }
    if code.contains("SIM_DROP") {
        return;
    }
    if code.contains("SIM_SYNTAX") {
        log_line(
            &rt.home,
            &format!(
                "[ruby-error] SyntaxError job=9 line=2: Syntax Error Sonic Pi couldn't read your code\n\
                 \n\
                 buffer {ws}, line 2\n\
                 SyntaxError: unexpected end-of-input\n\
                 [ruby-error]   play 60 do"
            ),
        );
        return;
    }
    if code.contains("SIM_PREPARSE") {
        log_line(
            &rt.home,
            &format!(
                "[ruby-error] Exception job=9 line=0: Runtime Error\n\
                 You may not use the built-in fn names as variable names. (SonicPi::PreParser::PreParseError)\n\
                 You attempted to use: scale (line 4)\n\
                 buffer {ws}, line 0"
            ),
        );
        return;
    }
    if code.contains("SIM_EOF") {
        // Real Ruby reports a missing `end` against our wrapper's `begin` line (0).
        log_line(
            &rt.home,
            &format!(
                "[ruby-error] SyntaxError job=9 line=0: Syntax Error Sonic Pi couldn't read your code\n\
                 buffer {ws}, line 0\n\
                 SyntaxError: expected an `end` to close the `begin` statement\n\
                 [ruby-error]   begin #__nosave__"
            ),
        );
        return;
    }
    if code.contains("SIM_DELAY") {
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    if code.contains("SIM_JUNK") {
        let _ = socket
            .send_to(b"\xff\x00garbage", ("127.0.0.1", port))
            .await;
        send(&socket, port, "started", vec!["someone-elses-id".into()]).await;
        send(&socket, port, "nonsense", vec![id.clone()]).await;
    }
    let times = if code.contains("SIM_DUP") { 2 } else { 1 };
    for _ in 0..times {
        send(&socket, port, "started", vec![id.clone()]).await;
    }
    if code.contains("SIM_SLOW") {
        return;
    }
    if code.contains("SIM_RAISE") {
        log_line(
            &rt.home,
            &format!(
                "[ruby-error] Exception job=9 line=3: Runtime Error Invalid note: :nope\n\
                 buffer {ws}, line 3\n\
                 [ruby-error]   /sim/frame.rb:1:in 'x'"
            ),
        );
        send(
            &socket,
            port,
            "error",
            vec![id, "RuntimeError".into(), "Invalid note: :nope".into()],
        )
        .await;
        return;
    }
    for _ in 0..times {
        send(&socket, port, "evaluated", vec![id.clone()]).await;
    }
}

/// One second of a 440 Hz tone at -6 dBFS, stereo 24-bit like SuperSonic's recorder.
pub fn write_test_wav(path: &std::path::Path) {
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: 48_000,
        bits_per_sample: 24,
        sample_format: hound::SampleFormat::Int,
    };
    let mut w = hound::WavWriter::create(path, spec).unwrap();
    for i in 0..48_000 {
        let v = (0.5
            * (2.0 * std::f64::consts::PI * 440.0 * f64::from(i) / 48_000.0).sin()
            * 8_388_607.0) as i32;
        w.write_sample(v).unwrap();
        w.write_sample(v).unwrap();
    }
    w.finalize().unwrap();
}

// ------------------------------------------------------------------------------------------
// Simulated SuperSonic engine: TCP, 4-byte big-endian length prefix, `<addr>.reply [ok, msg]`.

const BYTES_PER_CHUNK: usize = 2400 * 6; // 50 ms of 48 kHz stereo 24-bit

fn placeholder_header() -> Vec<u8> {
    let mut b = Vec::new();
    b.extend_from_slice(b"RIFF");
    b.extend_from_slice(&8u32.to_le_bytes());
    b.extend_from_slice(b"WAVEfmt ");
    b.extend_from_slice(&16u32.to_le_bytes());
    b.extend_from_slice(&1u16.to_le_bytes());
    b.extend_from_slice(&2u16.to_le_bytes());
    b.extend_from_slice(&48_000u32.to_le_bytes());
    b.extend_from_slice(&(48_000u32 * 6).to_le_bytes());
    b.extend_from_slice(&6u16.to_le_bytes());
    b.extend_from_slice(&24u16.to_le_bytes());
    b.extend_from_slice(b"data");
    b.extend_from_slice(&0u32.to_le_bytes());
    b
}

fn tone_chunk(offset: usize) -> Vec<u8> {
    let mut b = Vec::with_capacity(BYTES_PER_CHUNK);
    for i in 0..2400 {
        let t = (offset * 2400 + i) as f64 / 48_000.0;
        let v = (0.5 * (2.0 * std::f64::consts::PI * 440.0 * t).sin() * 8_388_607.0) as i32;
        for _ in 0..2 {
            b.extend_from_slice(&v.to_le_bytes()[..3]);
        }
    }
    b
}

fn finalize(path: &Path) {
    let len = std::fs::metadata(path).unwrap().len();
    let mut f = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    use std::io::{Seek, SeekFrom};
    f.seek(SeekFrom::Start(4)).unwrap();
    f.write_all(&((len - 8) as u32).to_le_bytes()).unwrap();
    f.seek(SeekFrom::Start(40)).unwrap();
    f.write_all(&((len - 44) as u32).to_le_bytes()).unwrap();
}

async fn serve_engine(
    listener: tokio::net::TcpListener,
    rec: Arc<std::sync::Mutex<Option<EngineRecording>>>,
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    while let Ok((mut s, _)) = listener.accept().await {
        let rec = rec.clone();
        tokio::spawn(async move {
            loop {
                let mut len = [0u8; 4];
                if s.read_exact(&mut len).await.is_err() {
                    return;
                }
                let mut buf = vec![0u8; u32::from_be_bytes(len) as usize];
                if s.read_exact(&mut buf).await.is_err() {
                    return;
                }
                let Ok((_, OscPacket::Message(m))) = rosc::decoder::decode_udp(&buf) else {
                    continue;
                };
                let (ok, msg) = match m.addr.as_str() {
                    "/supersonic/record/start" => {
                        let path = match m.args.first() {
                            Some(OscType::String(p)) => PathBuf::from(p),
                            _ => continue,
                        };
                        let mut r = rec.lock().unwrap();
                        if r.is_some() {
                            (0, "already recording".to_string())
                        } else if std::fs::write(&path, placeholder_header()).is_err() {
                            (
                                0,
                                "unsupported format/bitDepth (or unwritable path): wav/24"
                                    .to_string(),
                            )
                        } else {
                            let p = path.clone();
                            let writer = tokio::spawn(async move {
                                // Real-time like the engine: write every 50 ms chunk that wall-clock
                                // time says is due, so coarse timers (Windows: ~15.6 ms ticks, busy
                                // CI runners) don't make the simulated recording fall behind.
                                // Bounded: 1 hour of simulated audio at most.
                                let start = std::time::Instant::now();
                                let mut k = 0usize;
                                while k < 72_000 {
                                    tokio::time::sleep(Duration::from_millis(50)).await;
                                    let due = (start.elapsed().as_millis() / 50) as usize;
                                    let mut f =
                                        std::fs::OpenOptions::new().append(true).open(&p).unwrap();
                                    while k < due.min(72_000) {
                                        f.write_all(&tone_chunk(k)).unwrap();
                                        k += 1;
                                    }
                                }
                            });
                            *r = Some(EngineRecording {
                                path: path.clone(),
                                writer,
                            });
                            (1, path.display().to_string())
                        }
                    }
                    "/supersonic/record/stop" => match rec.lock().unwrap().take() {
                        Some(r) => {
                            r.writer.abort();
                            finalize(&r.path);
                            (1, r.path.display().to_string())
                        }
                        None => (0, "not recording".to_string()),
                    },
                    _ => continue,
                };
                let reply = rosc::encoder::encode(&OscPacket::Message(OscMessage {
                    addr: format!("{}.reply", m.addr),
                    args: vec![OscType::Int(ok), OscType::String(msg)],
                }))
                .unwrap();
                let _ = s.write_all(&(reply.len() as u32).to_be_bytes()).await;
                let _ = s.write_all(&reply).await;
            }
        });
    }
}
