//! Long-form recording lifecycle (R1/R2) against the simulated Sonic Pi engine.

mod support;

use std::sync::Arc;
use std::time::Duration;

use sonic_pi_mcp::audio::{Recordings, State};
use sonic_pi_mcp::config::{Config, RawConfig};
use sonic_pi_mcp::error::ErrorCode;
use sonic_pi_mcp::sonic_pi::{DEFAULT_WAIT, SonicPi};
use support::Sim;

fn config(home: &std::path::Path) -> Config {
    Config::from_raw(RawConfig {
        sonic_pi_home: Some(home.to_path_buf()),
        sonic_pi_app: Some(home.join("no-app")),
        no_process_scan: true,
        ack_timeout_ms: 400,
        max_code_bytes: 32_768,
        data_dir: Some(home.join("data")),
        ..Default::default()
    })
    .unwrap()
}

async fn setup() -> (tempfile::TempDir, Sim, Arc<SonicPi>, Recordings) {
    let dir = tempfile::tempdir().unwrap();
    let sim = Sim::start_in(dir.path()).await;
    let sp = Arc::new(SonicPi::new(config(dir.path())).await.unwrap());
    let rec = Recordings::new(sp.clone());
    (dir, sim, sp, rec)
}

#[tokio::test]
async fn start_status_stop_with_progress_checks_and_provenance() {
    let (_d, sim, sp, rec) = setup().await;
    let r = rec.start(60.0, Some("take-1".into())).await.unwrap();
    assert_eq!(r.state, State::Recording);
    assert!(sim.is_recording());

    sp.run("play 60", DEFAULT_WAIT).await.unwrap();
    tokio::time::sleep(Duration::from_millis(700)).await;
    let s = rec.status().await.unwrap();
    assert_eq!(s.state, State::Recording);
    assert!(s.seconds > 0.3, "progress from file size: {}", s.seconds);
    assert_eq!(s.provenance.runs.len(), 1);

    let done = rec.stop().await.unwrap();
    assert_eq!(done.state, State::Completed);
    assert!(!done.header_repaired);
    assert!(!sim.is_recording());
    let f = done.format.unwrap();
    assert_eq!(
        (f.sample_rate, f.channels, f.bits_per_sample),
        (48_000, 2, 24)
    );
    assert!(done.seconds > 0.5);
    let checks = done.checks.unwrap();
    assert!(
        (checks.peak_dbfs - -6.0).abs() < 0.3,
        "{}",
        checks.peak_dbfs
    );
    assert_eq!(checks.clipped_samples, 0);
    assert_eq!(done.provenance.runs[0].code_hash.len(), 16);
    assert!(done.path.ends_with("take-1.wav"));
    // A strict reader accepts the file.
    assert!(hound::WavReader::open(&done.path).unwrap().duration() > 24_000);
    assert_eq!(rec.status().await.unwrap().state, State::Completed);
    assert!(
        rec.analyse(None)
            .await
            .unwrap()
            .pitch_note
            .unwrap()
            .starts_with("A4")
    );
}

#[tokio::test]
async fn watchdog_enforces_max_seconds() {
    let (_d, sim, _sp, rec) = setup().await;
    rec.start(1.0, None).await.unwrap();
    tokio::time::sleep(Duration::from_millis(2200)).await;
    let s = rec.status().await.unwrap();
    assert_eq!(s.state, State::Completed);
    assert_eq!(s.stop_reason.as_deref(), Some("max_seconds reached"));
    assert!(!sim.is_recording());
    // Audio written in that second depends on the simulator's pace on slow CI runners; what
    // matters here is that the watchdog ended the take at max_seconds (state and reason above).
    assert!((0.5..1.8).contains(&s.seconds), "{}", s.seconds);
}

#[tokio::test]
async fn stopping_playback_does_not_stop_the_recording() {
    let (_d, sim, sp, rec) = setup().await;
    rec.start(60.0, None).await.unwrap();
    sp.stop().await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(sim.is_recording());
    assert_eq!(rec.status().await.unwrap().state, State::Recording);
    rec.stop().await.unwrap();
}

#[tokio::test]
async fn sonic_pi_crash_mid_recording_is_interrupted_and_repaired() {
    let (_d, mut sim, _sp, rec) = setup().await;
    rec.start(60.0, None).await.unwrap();
    tokio::time::sleep(Duration::from_millis(600)).await;
    sim.kill(); // engine gone: header keeps its placeholder sizes
    let mut s = rec.status().await.unwrap();
    for _ in 0..40 {
        if s.state != State::Recording {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
        s = rec.status().await.unwrap();
    }
    assert_eq!(s.state, State::Interrupted, "{s:?}");
    assert!(s.header_repaired);
    assert!(s.seconds > 0.3);
    assert!(hound::WavReader::open(&s.path).unwrap().duration() > 10_000);
}

#[tokio::test]
async fn sonic_pi_restart_mid_recording_is_interrupted() {
    let (_d, mut sim, _sp, rec) = setup().await;
    rec.start(60.0, None).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    sim.restart().await;
    let mut s = rec.status().await.unwrap();
    for _ in 0..40 {
        if s.state != State::Recording {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
        s = rec.status().await.unwrap();
    }
    assert_eq!(s.state, State::Interrupted);
    assert!(s.stop_reason.unwrap().contains("restarted"));
    assert!(s.header_repaired || s.seconds > 0.0);
}

#[tokio::test]
async fn one_recording_at_a_time_and_engine_refusals() {
    let (_d, sim, _sp, rec) = setup().await;
    rec.start(60.0, None).await.unwrap();
    assert_eq!(
        rec.start(60.0, None).await.unwrap_err().code,
        ErrorCode::Busy
    );
    rec.stop().await.unwrap();

    // Someone else (Sonic Pi's Rec button, another session) is recording.
    let other = _d.path().join("other.wav");
    sonic_pi_mcp::sonic_pi::engine::record_start(sim.engine_port, &other.display().to_string())
        .await
        .unwrap();
    let e = rec.start(60.0, None).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::Busy);
    assert!(e.hint.unwrap().contains("Rec button"));
    assert_eq!(rec.stop().await.unwrap_err().code, ErrorCode::NotFound);
}

#[tokio::test]
async fn server_restart_recovers_an_orphaned_recording() {
    let (d, sim, _sp, rec) = setup().await;
    rec.start(600.0, Some("long".into())).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    drop(rec); // the server process "dies"; the engine keeps recording
    assert!(sim.is_recording());

    let sp2 = Arc::new(SonicPi::new(config(d.path())).await.unwrap());
    let rec2 = Recordings::new(sp2);
    let s = rec2.status().await.unwrap();
    assert_eq!(s.state, State::Interrupted);
    assert_eq!(s.name, "long");
    assert!(s.notes.iter().any(|n| n.contains("has been stopped")));
    assert!(!sim.is_recording());
    assert!(hound::WavReader::open(&s.path).unwrap().duration() > 0);
}

#[tokio::test]
async fn invalid_requests() {
    let (_d, _sim, _sp, rec) = setup().await;
    for secs in [0.0, -1.0, 20_000.0, f64::NAN] {
        assert_eq!(
            rec.start(secs, None).await.unwrap_err().code,
            ErrorCode::InvalidInput,
            "{secs}"
        );
    }
    for name in ["../x", "A", "a b"] {
        assert_eq!(
            rec.start(10.0, Some(name.into())).await.unwrap_err().code,
            ErrorCode::InvalidInput
        );
    }
    rec.start(10.0, Some("dup".into())).await.unwrap();
    rec.stop().await.unwrap();
    assert_eq!(
        rec.start(10.0, Some("dup".into())).await.unwrap_err().code,
        ErrorCode::InvalidInput
    );
    assert_eq!(
        rec.analyse(Some("../../etc/passwd"))
            .await
            .unwrap_err()
            .code,
        ErrorCode::NotFound
    );

    let empty = tempfile::tempdir().unwrap();
    let lonely = Recordings::new(Arc::new(SonicPi::new(config(empty.path())).await.unwrap()));
    assert_eq!(
        lonely.start(10.0, None).await.unwrap_err().code,
        ErrorCode::SonicPiNotRunning
    );
}

#[tokio::test]
async fn engine_crash_with_spider_alive_is_detected_from_file_growth() {
    // Found on the real runtime: after `kill -9` of SuperSonic the spider keeps its pid,
    // port and token, so only the stalled file reveals the crash.
    let (_d, mut sim, sp, rec) = setup().await;
    rec.start(600.0, None).await.unwrap();
    tokio::time::sleep(Duration::from_millis(600)).await;
    sim.crash_engine();
    let mut s = rec.status().await.unwrap();
    for _ in 0..40 {
        if s.state != State::Recording {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
        s = rec.status().await.unwrap();
    }
    assert_eq!(s.state, State::Interrupted, "{s:?}");
    assert!(s.stop_reason.unwrap().contains("audio engine"));
    assert!(s.header_repaired);
    assert!(hound::WavReader::open(&s.path).unwrap().duration() > 10_000);
    // The runtime itself is still fine.
    assert_eq!(
        sp.status().await.state,
        sonic_pi_mcp::sonic_pi::connection::State::Ready
    );
}

#[tokio::test]
async fn busy_spider_does_not_end_a_recording() {
    // A spider that stops answering probes says nothing about the engine, which keeps writing.
    let (_d, sim, sp, rec) = setup().await;
    rec.start(60.0, None).await.unwrap();
    sim.counters
        .mute_pongs
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let _ = sp.reconnect().await; // fails: the connection is now unavailable
    tokio::time::sleep(Duration::from_secs(5)).await;
    let s = rec.status().await.unwrap();
    assert_eq!(s.state, State::Recording, "{s:?}");
    assert!(sim.is_recording());
    sim.counters
        .mute_pongs
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let done = rec.stop().await.unwrap();
    assert_eq!(done.state, State::Completed, "{done:?}");
    assert!(!done.header_repaired);
}
