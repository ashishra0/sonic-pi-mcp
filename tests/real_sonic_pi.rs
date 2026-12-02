//! Real-runtime integration tests. They play audible music on the machine running them, so they
//! are `#[ignore]`d and never run in CI. Run with Sonic Pi open:
//!
//! ```sh
//! cargo test --test real_sonic_pi -- --ignored --test-threads=1 --nocapture
//! # also quit and relaunch Sonic Pi (macOS) while the MCP server stays connected:
//! SONIC_PI_MCP_TEST_RESTART=1 cargo test --test real_sonic_pi -- --ignored --test-threads=1 --nocapture
//! ```

mod support;

use std::time::{Duration, Instant};

use serde_json::{Value, json};
use support::mcp_client::Mcp;

/// Server debug logs go to $SONIC_PI_MCP_TEST_LOG (or /dev/null) for post-mortems.
async fn connect() -> Mcp {
    let path = std::env::var("SONIC_PI_MCP_TEST_LOG").unwrap_or_else(|_| "/dev/null".into());
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    let mut mcp =
        Mcp::spawn_with_stderr(&["serve", "--log-level", "sonic_pi_mcp=debug"], file.into()).await;
    mcp.initialize().await;
    mcp
}

fn content(r: &Value) -> &Value {
    &r["result"]["structuredContent"]
}

async fn wait_for_state(mcp: &mut Mcp, id: &mut u64, want: &str, timeout: Duration) -> Value {
    let start = Instant::now();
    loop {
        *id += 1;
        let s = mcp.call(*id, "sonic_pi_status", json!({})).await;
        if content(&s)["state"] == want {
            return s;
        }
        assert!(start.elapsed() < timeout, "state never became {want}: {s}");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

#[tokio::test]
#[ignore = "plays audio on a real Sonic Pi"]
async fn real_runtime_end_to_end() {
    let mut mcp = connect().await;
    let mut id = 0;
    let s = wait_for_state(&mut mcp, &mut id, "ready", Duration::from_secs(5)).await;
    println!("status: {}", content(&s));

    // A basic melody with top-level sleeps: should complete once the sleeps finish.
    let melody = "use_synth :piano\nplay_pattern_timed [60, 64, 67, 72], [0.25], amp: 0.6";
    let r = mcp
        .call(
            10,
            "sonic_pi_run",
            json!({"code": melody, "wait_seconds": 3}),
        )
        .await;
    println!("melody: {}", content(&r));
    assert_eq!(content(&r)["status"], "completed");

    // Multiple live loops.
    let loops = "use_bpm 110\n\
                 live_loop :mcp_kick do\n  sample :bd_haus, amp: 0.6\n  sleep 1\nend\n\
                 live_loop :mcp_hats do\n  sample :drum_cymbal_closed, amp: 0.3\n  sleep 0.5\nend\n\
                 live_loop :mcp_bass do\n  use_synth :tb303\n  play :e2, release: 0.2, cutoff: 70, amp: 0.4\n  sleep 0.5\nend";
    let r = mcp.call(11, "sonic_pi_run", json!({"code": loops})).await;
    println!("loops: {}", content(&r));
    assert_eq!(content(&r)["status"], "completed");
    tokio::time::sleep(Duration::from_secs(3)).await;

    // Hot-swap one loop.
    let swap = "live_loop :mcp_bass do\n  use_synth :tb303\n  play (ring :e2, :g2, :a2).tick, release: 0.2, cutoff: 90, amp: 0.4\n  sleep 0.5\nend";
    let r = mcp.call(12, "sonic_pi_run", json!({"code": swap})).await;
    assert_eq!(content(&r)["status"], "completed");
    tokio::time::sleep(Duration::from_secs(3)).await;

    // Syntax error: reported with the user's line number, nothing played.
    let r = mcp
        .call(
            13,
            "sonic_pi_run",
            json!({"code": "play 60\nplay 62 amp: 0.3 do"}),
        )
        .await;
    println!("syntax: {}", content(&r));
    assert_eq!(r["result"]["isError"], true);
    assert_eq!(content(&r)["error"]["code"], "RUBY_SYNTAX_ERROR");
    assert_eq!(content(&r)["error"]["line"], 2);

    // PreParser rejection (built-in fn name used as a variable): an error, not "unconfirmed".
    let r = mcp
        .call(
            30,
            "sonic_pi_run",
            json!({"code": "scale = scale(:c, :major)\nplay 60"}),
        )
        .await;
    println!("preparse: {}", content(&r));
    assert_eq!(content(&r)["status"], "error");
    assert_eq!(content(&r)["error"]["line"], 1);
    assert!(content(&r)["elapsed_ms"].as_u64().unwrap() < 1500);

    // Missing `end`: points at the user's last line, not our hidden wrapper.
    let r = mcp
        .call(
            31,
            "sonic_pi_run",
            json!({"code": "live_loop :mcp_x do\n  play 60\n  sleep 1"}),
        )
        .await;
    println!("missing end: {}", content(&r));
    assert_eq!(content(&r)["error"]["code"], "RUBY_SYNTAX_ERROR");
    assert_eq!(content(&r)["error"]["line"], 3);
    assert!(!content(&r).to_string().contains("__nosave__"));

    // Runtime error at the top level.
    let r = mcp
        .call(
            14,
            "sonic_pi_run",
            json!({"code": "play 60, amp: 0.2\nplay :not_a_note"}),
        )
        .await;
    println!("runtime: {}", content(&r));
    assert_eq!(content(&r)["error"]["code"], "RUBY_RUNTIME_ERROR");
    assert_eq!(content(&r)["error"]["line"], 2);

    // Error raised later inside a live_loop thread: found via logs by request_id.
    let r = mcp.call(15, "sonic_pi_run", json!({"code": "live_loop :mcp_broken do\n  sleep 0.25\n  play :still_not_a_note\nend"})).await;
    assert_eq!(content(&r)["status"], "completed");
    let req = content(&r)["request_id"].clone();
    tokio::time::sleep(Duration::from_secs(1)).await;
    let logs = mcp
        .call(16, "sonic_pi_logs", json!({"request_id": req}))
        .await;
    println!("loop error logs: {}", content(&logs));
    let entries = content(&logs)["entries"].as_array().unwrap();
    assert!(
        entries
            .iter()
            .any(|e| e["thread"] == ":live_loop_mcp_broken" && e["line"] == 3)
    );

    let r = mcp.call(17, "sonic_pi_stop", json!({})).await;
    println!("stop: {}", content(&r));
    assert_eq!(content(&r)["confirmed"], true);

    let r = mcp.call(18, "sonic_pi_doctor", json!({})).await;
    println!("doctor: {}", content(&r));
    assert_eq!(content(&r)["ok"], true);
}

#[tokio::test]
#[ignore = "quits and relaunches the real Sonic Pi app (macOS)"]
async fn real_runtime_survives_sonic_pi_restart() {
    if std::env::var("SONIC_PI_MCP_TEST_RESTART").as_deref() != Ok("1") {
        eprintln!("set SONIC_PI_MCP_TEST_RESTART=1 to run");
        return;
    }
    let mut mcp = connect().await;
    let mut id = 0;
    let before = wait_for_state(&mut mcp, &mut id, "ready", Duration::from_secs(5)).await;
    let old_port = content(&before)["endpoint"]["spider_port"].clone();
    let r = mcp
        .call(
            100,
            "sonic_pi_run",
            json!({"code": "live_loop :mcp_pre do\n  play 72, amp: 0.3\n  sleep 1\nend"}),
        )
        .await;
    assert_eq!(content(&r)["status"], "completed");

    let quit = std::process::Command::new("osascript")
        .args(["-e", "quit app \"Sonic Pi\""])
        .status()
        .unwrap();
    println!("osascript quit exit: {quit}");
    let s = wait_for_state(&mut mcp, &mut id, "unavailable", Duration::from_secs(60)).await;
    println!("while closed: {}", content(&s));

    assert!(
        std::process::Command::new("open")
            .args(["-a", "Sonic Pi"])
            .status()
            .unwrap()
            .success()
    );
    let after = wait_for_state(&mut mcp, &mut id, "ready", Duration::from_secs(120)).await;
    println!("after restart: {}", content(&after));
    assert_ne!(content(&after)["endpoint"]["spider_port"], old_port);
    assert_eq!(content(&after)["runtime_changes"], 1);

    // The same MCP connection works against the new runtime; nothing was replayed.
    let r = mcp
        .call(200, "sonic_pi_run", json!({"code": "play 67, amp: 0.4"}))
        .await;
    println!("after-restart run: {}", content(&r));
    assert_eq!(content(&r)["status"], "completed");
}

#[tokio::test]
#[ignore = "uses the installed Sonic Pi's bundled Ruby (no audio)"]
async fn real_bundled_ruby_syntax_check() {
    let mut mcp = Mcp::spawn(&["serve"]).await;
    mcp.initialize().await;
    let ok = mcp
        .call(
            1,
            "sonic_pi_validate",
            json!({"code": "live_loop :a do\n  play 60\n  sleep 1\nend"}),
        )
        .await;
    println!("valid: {}", content(&ok));
    assert_eq!(content(&ok)["valid"], true);
    assert_eq!(content(&ok)["syntax"]["ok"], true);
    let bad = mcp
        .call(
            2,
            "sonic_pi_validate",
            json!({"code": "play 60\nplay 62 amp: 0.3 do"}),
        )
        .await;
    println!("invalid: {}", content(&bad));
    assert_eq!(content(&bad)["valid"], false);
    assert!(
        content(&bad)["syntax"]["message"]
            .as_str()
            .unwrap()
            .contains("line 2")
    );
}

#[tokio::test]
#[ignore = "reads the installed Sonic Pi (no audio)"]
async fn real_knowledge_matches_installation() {
    use sonic_pi_mcp::config::{Config, RawConfig};
    use sonic_pi_mcp::knowledge::{self, Knowledge, check};

    let cfg = Config::from_raw(RawConfig {
        ack_timeout_ms: 3000,
        max_code_bytes: 32_768,
        ..Default::default()
    })
    .unwrap();
    let k = Knowledge::new(cfg);
    let t = Instant::now();
    let cat = k.catalog().await.unwrap();
    println!(
        "extracted in {:?}: v{} {} synths, {} fx, {} samples, {} scales, {} chords, {} functions, warnings {:?}",
        t.elapsed(),
        cat.sonic_pi_version,
        cat.synths.len(),
        cat.fx.len(),
        cat.all_sample_names().count(),
        cat.scales.len(),
        cat.chords.len(),
        cat.functions.len(),
        cat.warnings
    );
    assert!(cat.synths.len() > 50 && cat.fx.len() > 30 && cat.functions.len() > 200);
    assert!(cat.warnings.is_empty());
    // Cached: second call is instant.
    let t = Instant::now();
    k.catalog().await.unwrap();
    assert!(t.elapsed() < Duration::from_millis(50));

    // No false positives on Sonic Pi's own bundled examples.
    let dir = knowledge::examples_dir(&k.resources_root().unwrap());
    let examples = knowledge::list_examples(&dir).unwrap();
    println!("checking {} bundled examples", examples.len());
    assert!(examples.len() > 30);
    for e in &examples {
        let code = knowledge::read_example(&dir, &e.id).unwrap();
        let findings = check::check(&code, &cat);
        assert!(
            findings.is_empty(),
            "false positive in {}: {findings:?}",
            e.id
        );
    }
}

/// Collect `/t <track>` OSC events (sent by track bodies at Sonic Pi's logical time) with arrival times.
type Events = std::sync::Arc<std::sync::Mutex<Vec<(String, f64)>>>;

fn event_listener() -> (u16, Events, Instant) {
    let sock = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let port = sock.local_addr().unwrap().port();
    let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let start = Instant::now();
    let ev = events.clone();
    std::thread::spawn(move || {
        let mut buf = [0u8; 2048];
        while let Ok(n) = sock.recv(&mut buf) {
            if let Ok((_, rosc::OscPacket::Message(m))) = rosc::decoder::decode_udp(&buf[..n]) {
                if let Some(rosc::OscType::String(name)) = m.args.first() {
                    // `name`, or `name:value` when an int value follows.
                    let label = match m.args.get(1) {
                        Some(rosc::OscType::Int(v)) => format!("{name}:{v}"),
                        _ => name.clone(),
                    };
                    ev.lock()
                        .unwrap()
                        .push((label, start.elapsed().as_secs_f64()));
                }
            }
        }
    });
    (port, events, start)
}

fn times(events: &[(String, f64)], track: &str, from: f64, to: f64) -> Vec<f64> {
    events
        .iter()
        .filter(|(n, t)| n == track && *t >= from && *t < to)
        .map(|(_, t)| *t)
        .collect()
}

/// Max deviation of each hat event from (nearest kick + offset).
fn phase_error(kicks: &[f64], hats: &[f64], offset: f64) -> f64 {
    hats.iter()
        .filter_map(|h| {
            kicks
                .iter()
                .rfind(|k| **k <= *h)
                .map(|k| (h - k - offset).abs())
        })
        .fold(0.0, f64::max)
}

#[tokio::test]
#[ignore = "plays audio on a real Sonic Pi"]
async fn real_composition_sync_quantization_and_recording() {
    use sonic_pi_mcp::audio::Recordings;
    use sonic_pi_mcp::composition::Studio;
    use sonic_pi_mcp::composition::model::Track;
    use sonic_pi_mcp::config::{Config, RawConfig};
    use sonic_pi_mcp::sonic_pi::SonicPi;

    let data = tempfile::tempdir().unwrap();
    let cfg = Config::from_raw(RawConfig {
        ack_timeout_ms: 3000,
        max_code_bytes: 32_768,
        data_dir: Some(data.path().to_path_buf()),
        ..Default::default()
    })
    .unwrap();
    let sp = std::sync::Arc::new(SonicPi::new(cfg).await.unwrap());
    let studio = Studio::new(sp.clone());
    let rec = Recordings::new(sp.clone());
    let (port, events, start) = event_listener();
    let t = |name: &str, body: String| Track {
        name: name.into(),
        body,
        synth: None,
        fx: vec![],
        amp: 1.0,
        muted: false,
        solo: false,
    };
    let now = || start.elapsed().as_secs_f64();

    studio
        .create("mcp_sync", 120.0, "e2", "minor", 4)
        .await
        .unwrap();
    studio.track_add(t("kick", format!("osc_send \"127.0.0.1\", {port}, \"/t\", \"kick\"\nsample :bd_haus, amp: 0.6\nsleep 1"))).await.unwrap();
    studio.track_add(t("hat", format!("sleep 0.5\nosc_send \"127.0.0.1\", {port}, \"/t\", \"hat\"\nsample :drum_cymbal_closed, amp: 0.4\nsleep 0.5"))).await.unwrap();
    let r = studio.play().await.unwrap();
    println!(
        "play: pushed {:?} run {:?}",
        r.pushed,
        r.run.as_ref().map(|x| x.status)
    );
    tokio::time::sleep(Duration::from_secs(5)).await;

    // 1. Steady beat at 120 BPM (0.5 s) and hats exactly half a beat after kicks.
    let ev = events.lock().unwrap().clone();
    let kicks = times(&ev, "kick", 0.0, now());
    let hats = times(&ev, "hat", 0.0, now());
    let intervals: Vec<f64> = kicks.windows(2).map(|w| w[1] - w[0]).collect();
    println!("120bpm kick intervals {intervals:.3?}");
    assert!(kicks.len() >= 6);
    assert!(
        intervals.iter().all(|i| (i - 0.5).abs() < 0.03),
        "{intervals:?}"
    );
    let pe = phase_error(&kicks, &hats, 0.25);
    println!("hat phase error {pe:.4}s");
    assert!(pe < 0.03);

    // 2. Hot-swap the hat: kick keeps going with no gap, hat stays on the off-beat.
    let swap_at = now();
    let r = studio
        .track_update("hat", Some(format!("sleep 0.5\nosc_send \"127.0.0.1\", {port}, \"/t\", \"hat\"\nsample :drum_cymbal_pedal, amp: 0.4\nsleep 0.5")), None, None, None, None)
        .await
        .unwrap();
    assert_eq!(r.pushed, ["mcp_sync__hat"]);
    tokio::time::sleep(Duration::from_secs(3)).await;
    let ev = events.lock().unwrap().clone();
    let kicks = times(&ev, "kick", swap_at - 1.0, now());
    let gaps: Vec<f64> = kicks.windows(2).map(|w| w[1] - w[0]).collect();
    println!("kick intervals across hat swap {gaps:.3?}");
    assert!(
        gaps.iter().all(|g| (g - 0.5).abs() < 0.03),
        "kick disturbed by swap: {gaps:?}"
    );
    let pe = phase_error(&kicks, &times(&ev, "hat", swap_at, now()), 0.25);
    println!("hat phase error after swap {pe:.4}s");
    assert!(pe < 0.03);

    // 3. Tempo change to 90 BPM: both follow and stay aligned (equal-length loops).
    let tempo_at = now();
    studio.tempo_set(90.0, None, None).await.unwrap();
    tokio::time::sleep(Duration::from_secs(5)).await;
    let ev = events.lock().unwrap().clone();
    let kicks = times(&ev, "kick", tempo_at + 2.0, now());
    let intervals: Vec<f64> = kicks.windows(2).map(|w| w[1] - w[0]).collect();
    println!("90bpm kick intervals {intervals:.3?}");
    assert!(
        intervals.iter().all(|i| (i - 2.0 / 3.0).abs() < 0.03),
        "{intervals:?}"
    );
    let pe = phase_error(&kicks, &times(&ev, "hat", tempo_at + 2.0, now()), 1.0 / 3.0);
    println!("hat phase error at 90bpm {pe:.4}s");
    assert!(pe < 0.03);

    // 4. Section transition, verified by recording the real output.
    studio
        .section_transition(Some("drop".into()), Some(vec!["kick".into()]))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    rec.start(4.0, None).await.unwrap();
    tokio::time::sleep(Duration::from_millis(5500)).await;
    let only_kick = rec.analyse(None).await.unwrap();
    studio.section_transition(None, None).await.unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    rec.start(4.0, None).await.unwrap();
    tokio::time::sleep(Duration::from_millis(5500)).await;
    let full = rec.analyse(None).await.unwrap();
    println!(
        "kick only: peak {} dBFS rms {} onsets/s {} tempo {:?} | full: peak {} rms {} onsets/s {} tempo {:?} high_mid share {:?}->{:?}",
        only_kick.peak_dbfs,
        only_kick.rms_dbfs,
        only_kick.onsets_per_second,
        only_kick.tempo_bpm,
        full.peak_dbfs,
        full.rms_dbfs,
        full.onsets_per_second,
        full.tempo_bpm,
        only_kick
            .spectrum_bands
            .iter()
            .find(|b| b.name == "brilliance")
            .map(|b| b.energy_share),
        full.spectrum_bands
            .iter()
            .find(|b| b.name == "brilliance")
            .map(|b| b.energy_share),
    );
    assert!(
        only_kick.peak_dbfs > -40.0,
        "recording should not be silent"
    );
    // Hats live in the 6-20 kHz band: the section switch must show up there.
    let brill = |a: &sonic_pi_mcp::audio::analysis::Analysis| {
        a.spectrum_bands
            .iter()
            .find(|b| b.name == "brilliance")
            .map_or(0.0, |b| b.energy_share)
    };
    assert!(
        brill(&full) > 2.0 * brill(&only_kick),
        "hats should add high-frequency energy"
    );
    assert!(
        full.onsets_per_second > only_kick.onsets_per_second,
        "hats should add onsets"
    );
    assert!(
        only_kick
            .tempo_bpm
            .is_some_and(|b| (b - 90.0).abs() < 3.0 || (b - 180.0).abs() < 6.0)
    );

    // 5. Stop only this composition: events cease.
    studio.stop().await.unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    let stop_at = now();
    tokio::time::sleep(Duration::from_secs(2)).await;
    let after = events
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, t)| *t > stop_at)
        .count();
    assert_eq!(after, 0, "loops still running after composition_stop");
}

fn real_config(data: &std::path::Path) -> sonic_pi_mcp::config::Config {
    sonic_pi_mcp::config::Config::from_raw(sonic_pi_mcp::config::RawConfig {
        ack_timeout_ms: 3000,
        max_code_bytes: 32_768,
        data_dir: Some(data.to_path_buf()),
        ..Default::default()
    })
    .unwrap()
}

#[tokio::test]
#[ignore = "plays audio on a real Sonic Pi"]
async fn real_long_recording_lifecycle() {
    use sonic_pi_mcp::audio::{Recordings, State};
    use sonic_pi_mcp::sonic_pi::{DEFAULT_WAIT, SonicPi};
    let data = tempfile::tempdir().unwrap();
    let sp = std::sync::Arc::new(SonicPi::new(real_config(data.path())).await.unwrap());
    let rec = Recordings::new(sp.clone());
    let music = "live_loop :mcp_rec do\n  play 64, amp: 0.4, release: 0.2\n  sleep 0.5\nend";

    sp.run(music, DEFAULT_WAIT).await.unwrap();
    let r = rec.start(6.0, Some("lifecycle".into())).await.unwrap();
    println!("started: {}", r.path);
    tokio::time::sleep(Duration::from_secs(2)).await;
    let s = rec.status().await.unwrap();
    println!("after 2 s: {:.1} s, {} bytes", s.seconds, s.bytes);
    assert_eq!(s.state, State::Recording);
    assert!((1.4..2.6).contains(&s.seconds), "progress {}", s.seconds);

    // Stopping playback does not stop the recording.
    sp.stop().await.unwrap();
    let before = rec.status().await.unwrap().seconds;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let after = rec.status().await.unwrap();
    println!("after stop-all: {before:.1} -> {:.1} s", after.seconds);
    assert_eq!(after.state, State::Recording);
    assert!(after.seconds > before + 0.5);

    sp.run(music, DEFAULT_WAIT).await.unwrap();
    tokio::time::sleep(Duration::from_secs(4)).await; // watchdog stops it at 6 s
    let done = rec.status().await.unwrap();
    println!(
        "done: {:?} {:?} {:.2} s, repaired {}, checks {:?}, runs {}, version {:?}",
        done.state,
        done.stop_reason,
        done.seconds,
        done.header_repaired,
        done.checks
            .as_ref()
            .map(|c| (c.peak_dbfs, c.rms_dbfs, c.clipped_samples)),
        done.provenance.runs.len(),
        done.provenance.sonic_pi_version
    );
    assert_eq!(done.state, State::Completed);
    assert_eq!(done.stop_reason.as_deref(), Some("max_seconds reached"));
    assert!(
        !done.header_repaired,
        "the engine writes the final header itself"
    );
    assert!((5.5..7.0).contains(&done.seconds), "{}", done.seconds);
    assert!(done.checks.unwrap().peak_dbfs > -40.0);
    assert!(!done.provenance.runs.is_empty());
    let r = hound::WavReader::open(&done.path).unwrap();
    assert_eq!(
        (r.spec().sample_rate, r.spec().bits_per_sample),
        (48_000, 24)
    );

    // Orphan: the server "dies" while recording; a new server process closes it out.
    rec.start(600.0, Some("orphan".into())).await.unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    drop(rec);
    let rec2 = Recordings::new(std::sync::Arc::new(
        SonicPi::new(real_config(data.path())).await.unwrap(),
    ));
    let o = rec2.status().await.unwrap();
    println!(
        "orphan: {:?} {:.2} s notes {:?}",
        o.state, o.seconds, o.notes
    );
    assert_eq!(o.state, State::Interrupted);
    assert!(o.notes.iter().any(|n| n.contains("has been stopped")));
    assert!(hound::WavReader::open(&o.path).unwrap().duration() > 48_000);
    // The engine is free again.
    rec2.start(1.0, None).await.unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(rec2.status().await.unwrap().state, State::Completed);
    sp.stop().await.unwrap();
}

#[tokio::test]
#[ignore = "quits and relaunches the real Sonic Pi app (macOS)"]
async fn real_recording_survives_sonic_pi_crash() {
    use sonic_pi_mcp::audio::{Recordings, State};
    use sonic_pi_mcp::sonic_pi::{DEFAULT_WAIT, SonicPi};
    if std::env::var("SONIC_PI_MCP_TEST_RESTART").as_deref() != Ok("1") {
        eprintln!("set SONIC_PI_MCP_TEST_RESTART=1 to run");
        return;
    }
    let data = tempfile::tempdir().unwrap();
    let sp = std::sync::Arc::new(SonicPi::new(real_config(data.path())).await.unwrap());
    let rec = Recordings::new(sp.clone());
    sp.run(
        "live_loop :mcp_crash do\n  play 67, amp: 0.4, release: 0.2\n  sleep 0.5\nend",
        DEFAULT_WAIT,
    )
    .await
    .unwrap();
    rec.start(600.0, Some("crash".into())).await.unwrap();
    tokio::time::sleep(Duration::from_secs(3)).await;

    // SONIC_PI_MCP_TEST_HARD_KILL=1: SIGKILL the audio engine (a real crash: no chance to write
    // the final WAV header). Otherwise quit Sonic Pi gracefully (the engine finalises the file).
    let hard = std::env::var("SONIC_PI_MCP_TEST_HARD_KILL").as_deref() == Ok("1");
    let how = if hard {
        std::process::Command::new("pkill")
            .args(["-9", "-f", "Sonic Pi - SuperSonic"])
            .status()
    } else {
        std::process::Command::new("osascript")
            .args(["-e", "quit app \"Sonic Pi\""])
            .status()
    };
    println!("hard kill: {hard}, command: {how:?}");
    let start = Instant::now();
    let mut s = rec.status().await.unwrap();
    while s.state == State::Recording && start.elapsed() < Duration::from_secs(60) {
        tokio::time::sleep(Duration::from_millis(500)).await;
        s = rec.status().await.unwrap();
    }
    println!(
        "after quit: {:?} {:?} {:.2} s repaired {} notes {:?}",
        s.state, s.stop_reason, s.seconds, s.header_repaired, s.notes
    );
    assert_eq!(s.state, State::Interrupted);
    assert!(s.seconds > 2.0);
    let r = hound::WavReader::open(&s.path).unwrap();
    assert!(
        r.duration() > 2 * 48_000,
        "repaired file is readable: {}",
        r.duration()
    );
    if hard {
        assert!(
            s.header_repaired,
            "a crashed engine leaves placeholder sizes"
        );
        // The GUI is left without an engine: close it before relaunching.
        let _ = std::process::Command::new("osascript")
            .args(["-e", "quit app \"Sonic Pi\""])
            .status();
        tokio::time::sleep(Duration::from_secs(3)).await;
        let _ = std::process::Command::new("pkill")
            .args(["-f", "Sonic Pi.app/Contents"])
            .status();
    }

    // Relaunch for the user / later tests.
    while std::process::Command::new("pgrep")
        .args(["-f", "Sonic Pi.app/Contents/MacOS/Sonic Pi"])
        .status()
        .unwrap()
        .success()
    {
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert!(
        std::process::Command::new("open")
            .args(["-a", "Sonic Pi"])
            .status()
            .unwrap()
            .success()
    );
    let start = Instant::now();
    while sp.reconnect().await.is_err() {
        assert!(
            start.elapsed() < Duration::from_secs(120),
            "Sonic Pi did not come back"
        );
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

#[tokio::test]
#[ignore = "plays audio on a real Sonic Pi"]
async fn real_large_program_and_reproducibility() {
    use sonic_pi_mcp::sonic_pi::{RunStatus, SonicPi};
    let data = tempfile::tempdir().unwrap();
    let mut cfg = real_config(data.path());
    cfg.max_code_bytes = 1024 * 1024;
    let sp = SonicPi::new(cfg).await.unwrap();

    // R4: a ~210 KB program (6000 defines) runs, confirmed, via run_file.
    let mut big = String::new();
    for i in 0..6000 {
        big += &format!("define :mcp_f{i} do |n|\n  n + {i}\nend\n");
    }
    big += "play (mcp_f5999(0) % 30) + 50, amp: 0.3\n";
    println!("large program: {} bytes", big.len());
    let t = Instant::now();
    let r = sp.run(&big, Duration::from_secs(10)).await.unwrap();
    println!(
        "large run: {:?} confirmed {} in {:?}",
        r.status,
        r.confirmed,
        t.elapsed()
    );
    assert_eq!(r.status, RunStatus::Completed);
    let lines = big.lines().count() as u32;
    let r = sp
        .run(&format!("{big}play :not_a_note\n"), Duration::from_secs(10))
        .await
        .unwrap();
    println!("large error: {:?}", r.error);
    assert_eq!(r.status, RunStatus::Error);
    assert_eq!(r.error.unwrap().line, Some(lines + 1));

    // R7: the same program and seed give identical note sequences and timing.
    let (port, events, start) = event_listener();
    let program = |tag: &str| {
        format!(
            "use_random_seed 42\n\
             16.times do\n  osc_send \"127.0.0.1\", {port}, \"/t\", \"{tag}-top\", rrand_i(40, 90)\n  sleep 0.125\nend\n\
             live_loop :mcp_repro_{tag} do\n  osc_send \"127.0.0.1\", {port}, \"/t\", \"{tag}-loop\", choose([50, 55, 57, 60, 62, 64])\n  sleep 0.125\n  stop if tick >= 15\nend\n"
        )
    };
    for tag in ["a", "b"] {
        let r = sp.run(&program(tag), Duration::from_secs(5)).await.unwrap();
        assert!(r.confirmed, "{r:?}");
        tokio::time::sleep(Duration::from_secs(4)).await;
    }
    let _ = start;
    let ev = events.lock().unwrap().clone();
    // (values, gaps between events) for one labelled series.
    let series = |prefix: &str| -> (Vec<i32>, Vec<f64>) {
        let pts: Vec<(f64, i32)> = ev
            .iter()
            .filter_map(|(n, t)| {
                let (name, v) = n.split_once(':')?;
                (name == prefix).then(|| (*t, v.parse().unwrap_or(-1)))
            })
            .collect();
        let values = pts.iter().map(|p| p.1).collect();
        let gaps = pts.windows(2).map(|w| w[1].0 - w[0].0).collect();
        (values, gaps)
    };
    for part in ["top", "loop"] {
        let (va, ga) = series(&format!("a-{part}"));
        let (vb, gb) = series(&format!("b-{part}"));
        println!("{part}: run A {va:?}\n{part}: run B {vb:?}");
        assert_eq!(va.len(), 16, "{part}: run A event count");
        assert_eq!(
            va, vb,
            "{part}: same program + seed must give the same notes"
        );
        let worst = ga
            .iter()
            .zip(&gb)
            .map(|(x, y)| (x - y).abs())
            .fold(0.0, f64::max);
        println!("{part}: worst interval difference {:.1} ms", worst * 1000.0);
        // We observe OSC *arrival* times, which jitter ~±11 ms per event (measured earlier);
        // an interval difference combines four of them. This checks timing only to that
        // precision; the note sequences must match exactly.
        assert!(worst < 0.05);
    }
}

/// Spider heap size from the newest `Spider - HEAP: live=N` line in spider.log.
fn spider_heap_live() -> Option<u64> {
    let home = std::env::home_dir()?;
    let text = std::fs::read_to_string(home.join(".sonic-pi/log/spider.log")).ok()?;
    text.lines().rev().find_map(|l| {
        l.split_once("HEAP: live=")
            .and_then(|(_, r)| r.split_whitespace().next()?.parse().ok())
    })
}

fn engine_drift_lines() -> usize {
    std::env::home_dir()
        .and_then(|h| std::fs::read_to_string(h.join(".sonic-pi/log/supersonic.log")).ok())
        .map_or(0, |t| t.lines().filter(|l| l.contains("DRIFT")).count())
}

/// R6: long soak with a full recording. SONIC_PI_MCP_SOAK_SECONDS (default 3600).
#[tokio::test]
#[ignore = "plays audio for an hour and writes ~1 GB"]
async fn real_soak_long_recording() {
    use sonic_pi_mcp::audio::{Recordings, State};
    use sonic_pi_mcp::sonic_pi::{DEFAULT_WAIT, SonicPi};
    let secs: f64 = std::env::var("SONIC_PI_MCP_SOAK_SECONDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3600.0);
    // Optional: soak with a real piece and keep its recording.
    //   SONIC_PI_MCP_SOAK_FILE   Sonic Pi program to play (default: a built-in test groove)
    //   SONIC_PI_MCP_SOAK_SYNC   its main beat loop to sync probes to (default `kick`)
    //   SONIC_PI_MCP_SOAK_BPM    its tempo (default 118)
    //   SONIC_PI_MCP_SOAK_DATA_DIR  keep the recording here (default: a temp dir, deleted)
    let env = |k: &str| std::env::var(k).ok();
    let bpm: f64 = env("SONIC_PI_MCP_SOAK_BPM")
        .and_then(|v| v.parse().ok())
        .unwrap_or(118.0);
    let tmp = tempfile::tempdir().unwrap();
    let data = env("SONIC_PI_MCP_SOAK_DATA_DIR")
        .map_or_else(|| tmp.path().to_path_buf(), std::path::PathBuf::from);
    let sp = std::sync::Arc::new(SonicPi::new(real_config(&data)).await.unwrap());
    let rec = Recordings::new(sp.clone());
    let (port, events, start) = event_listener();
    let (piece, sync) = match env("SONIC_PI_MCP_SOAK_FILE") {
        Some(f) => (
            std::fs::read_to_string(&f).unwrap(),
            env("SONIC_PI_MCP_SOAK_SYNC").unwrap_or_else(|| "kick".into()),
        ),
        None => (
            "use_bpm 118\nuse_random_seed 7\n\
             live_loop :kick do\n  sample :bd_haus, amp: 0.6\n  sleep 1\nend\n\
             live_loop :soak_hat, sync: :kick do\n  sleep 0.5\n  sample :drum_cymbal_closed, amp: 0.25\n  sleep 0.5\nend\n\
             live_loop :soak_bass, sync: :kick do\n  use_synth :tb303\n  play (ring :a1, :a1, :c2, :e2).tick, release: 0.2, cutoff: rrand(60, 100), amp: 0.35\n  sleep 0.5\nend\n\
             live_loop :soak_pad, sync: :kick do\n  use_synth :hollow\n  with_fx :reverb, room: 0.8 do\n    play chord((ring :a3, :f3, :c3, :g3).tick, :minor7), attack: 1, release: 6, amp: 0.4\n  end\n  sleep 8\nend\n"
                .to_string(),
            "kick".to_string(),
        ),
    };
    let r = sp.run(&piece, DEFAULT_WAIT).await.unwrap();
    assert!(r.confirmed, "{r:?}");
    // Silent timing probes, synced to the piece's beat loop, measure inter-loop drift.
    let probes = format!(
        "use_bpm {bpm}\n\
         live_loop :mcp_probe_kick, sync: :{sync} do\n  osc_send \"127.0.0.1\", {port}, \"/t\", \"kick\"\n  sleep 1\nend\n\
         live_loop :mcp_probe_hat, sync: :{sync} do\n  sleep 0.5\n  osc_send \"127.0.0.1\", {port}, \"/t\", \"hat\"\n  sleep 0.5\nend\n"
    );
    let r = sp.run(&probes, DEFAULT_WAIT).await.unwrap();
    assert!(r.confirmed, "{r:?}");
    tokio::time::sleep(Duration::from_secs(3)).await;
    let drift0 = engine_drift_lines();
    let heap0 = spider_heap_live();
    let name = format!("soak-{}", sonic_pi_mcp::sonic_pi::unix_ms());
    rec.start(secs + 120.0, Some(name)).await.unwrap();
    let t0 = Instant::now();
    let beat = 60.0 / bpm;
    println!("soak: {secs} s; heap at start {heap0:?}");
    println!(
        "minute | rec s | status ms | kick interval min..max ms | hat phase err ms | heap live"
    );
    let mut worst_phase: f64 = 0.0;
    let mut worst_status_ms: u128 = 0;
    let mut minute = 0;
    while t0.elapsed().as_secs_f64() < secs {
        let step = (secs - t0.elapsed().as_secs_f64()).clamp(0.0, 60.0);
        tokio::time::sleep(Duration::from_secs_f64(step)).await;
        minute += 1;
        let q = Instant::now();
        let st = rec.status().await.unwrap();
        let _ = sp.status().await;
        let status_ms = q.elapsed().as_millis();
        worst_status_ms = worst_status_ms.max(status_ms);
        assert_eq!(st.state, State::Recording, "minute {minute}: {st:?}");
        let now = start.elapsed().as_secs_f64();
        let ev = events.lock().unwrap().clone();
        let kicks = times(&ev, "kick", now - 30.0, now);
        let hats = times(&ev, "hat", now - 30.0, now);
        let gaps: Vec<f64> = kicks.windows(2).map(|w| w[1] - w[0]).collect();
        let (gmin, gmax) = gaps
            .iter()
            .fold((f64::MAX, 0.0f64), |(a, b), g| (a.min(*g), b.max(*g)));
        let pe = phase_error(&kicks, &hats, beat / 2.0);
        worst_phase = worst_phase.max(pe);
        println!(
            "{minute:>6} | {:>5.0} | {status_ms:>9} | {:>6.1}..{:<6.1} | {:>6.1} | {:?}",
            st.seconds,
            gmin * 1000.0,
            gmax * 1000.0,
            pe * 1000.0,
            spider_heap_live()
        );
        assert!(
            kicks.len() > 50,
            "minute {minute}: the beat stopped ({} kicks in 30 s)",
            kicks.len()
        );
        // Keep the listener's memory bounded on long runs.
        events.lock().unwrap().retain(|(_, t)| *t > now - 40.0);
    }
    let done = rec.stop().await.unwrap();
    sp.stop().await.unwrap();
    let heap1 = spider_heap_live();
    let drift = engine_drift_lines().saturating_sub(drift0);
    println!(
        "SOAK RESULT: {} state {:?}, {:.1} s recorded, {} bytes, repaired {}, checks {:?}; worst hat phase error {:.1} ms; \
         worst status latency {worst_status_ms} ms; heap {heap0:?} -> {heap1:?}; engine DRIFT log lines during soak: {drift}",
        done.path,
        done.state,
        done.seconds,
        done.bytes,
        done.header_repaired,
        done.checks
            .as_ref()
            .map(|c| (c.peak_dbfs, c.rms_dbfs, c.clipped_samples)),
        worst_phase * 1000.0
    );
    assert_eq!(done.state, State::Completed);
    assert!(done.seconds >= secs - 1.0);
    let r = hound::WavReader::open(&done.path).unwrap();
    assert!(f64::from(r.duration()) / 48_000.0 >= secs - 1.0);
    assert!(worst_status_ms < 1000, "server stayed responsive");
    assert!(
        worst_phase < 0.05,
        "layers stayed in phase (within OSC arrival jitter)"
    );
    if let (Some(a), Some(b)) = (heap0, heap1) {
        assert!((b as f64) < (a as f64) * 1.5, "spider heap grew {a} -> {b}");
    }
}
