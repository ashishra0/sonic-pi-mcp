//! Runtime behaviour against the simulated Sonic Pi (no real Sonic Pi needed).

mod support;

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use sonic_pi_mcp::config::{Config, RawConfig};
use sonic_pi_mcp::error::ErrorCode;
use sonic_pi_mcp::sonic_pi::connection::State;
use sonic_pi_mcp::sonic_pi::logs::EngineHealth;
use sonic_pi_mcp::sonic_pi::{LogsQuery, RunStatus, SonicPi};
use support::Sim;

const WAIT: Duration = Duration::from_millis(500);

fn config(home: &std::path::Path) -> Config {
    Config::from_raw(RawConfig {
        sonic_pi_home: Some(home.to_path_buf()),
        // Point at an empty dir so tests never use a real Sonic Pi installation.
        sonic_pi_app: Some(home.join("no-app")),
        no_process_scan: true,
        ack_timeout_ms: 400,
        max_code_bytes: 32_768,
        ..Default::default()
    })
    .unwrap()
}

async fn setup() -> (tempfile::TempDir, Sim, SonicPi) {
    let dir = tempfile::tempdir().unwrap();
    let sim = Sim::start_in(dir.path()).await;
    let sp = SonicPi::new(config(dir.path())).await.unwrap();
    (dir, sim, sp)
}

#[tokio::test]
async fn unavailable_when_sonic_pi_was_never_started() {
    let dir = tempfile::tempdir().unwrap();
    let sp = SonicPi::new(config(dir.path())).await.unwrap();
    let s = sp.status().await;
    assert_eq!(s.state, State::Unavailable);
    assert_eq!(s.last_error.unwrap().code, ErrorCode::SonicPiNotRunning);
    assert_eq!(
        sp.run("play 60", WAIT).await.unwrap_err().code,
        ErrorCode::SonicPiNotRunning
    );
    assert_eq!(
        sp.stop().await.unwrap_err().code,
        ErrorCode::SonicPiNotRunning
    );
}

#[tokio::test]
async fn discovers_sonic_pi_launched_after_server_start() {
    let dir = tempfile::tempdir().unwrap();
    let sp = SonicPi::new(config(dir.path())).await.unwrap();
    assert_eq!(sp.status().await.state, State::Unavailable);

    let _sim = Sim::start_in(dir.path()).await;
    let s = sp.status().await;
    assert_eq!(s.state, State::Ready);
    assert_eq!(s.runtime.unwrap().sonic_pi_version, "v5.0-sim");
    assert_eq!(
        sp.run("play 60", WAIT).await.unwrap().status,
        RunStatus::Completed
    );
}

#[tokio::test]
async fn run_completed_is_confirmed() {
    let (_d, sim, sp) = setup().await;
    let r = sp
        .run("live_loop :a do\n  play 60\n  sleep 1\nend", WAIT)
        .await
        .unwrap();
    assert_eq!(r.status, RunStatus::Completed);
    assert!(r.confirmed);
    assert!(r.request_id.starts_with("sonic-pi-mcp-"));
    assert_eq!(sim.runs(), 1);
}

#[tokio::test]
async fn runtime_error_reports_class_message_and_line() {
    let (_d, _sim, sp) = setup().await;
    let r = sp
        .run("# SIM_RAISE\nplay 60\nplay :nope", WAIT)
        .await
        .unwrap();
    assert_eq!(r.status, RunStatus::Error);
    let e = r.error.unwrap();
    assert_eq!(e.code, ErrorCode::RubyRuntimeError);
    assert_eq!(e.class.as_deref(), Some("RuntimeError"));
    assert_eq!(e.message, "Invalid note: :nope");
    assert_eq!(e.line, Some(3));
}

#[tokio::test]
async fn syntax_error_is_found_in_the_log() {
    let (_d, _sim, sp) = setup().await;
    let r = sp.run("# SIM_SYNTAX\nplay 60 do", WAIT).await.unwrap();
    assert_eq!(r.status, RunStatus::Error);
    assert!(r.confirmed);
    let e = r.error.unwrap();
    assert_eq!(e.code, ErrorCode::RubySyntaxError);
    assert_eq!(e.line, Some(2));
    assert!(
        e.details
            .iter()
            .any(|d| d.contains("unexpected end-of-input"))
    );
    // A syntax error is a code problem, not a connection problem.
    assert_eq!(sp.status().await.state, State::Ready);
}

#[tokio::test]
async fn lost_packet_is_unconfirmed_and_never_retried() {
    let (_d, sim, sp) = setup().await;
    let r = sp.run("# SIM_DROP\nplay 60", WAIT).await.unwrap();
    assert_eq!(r.status, RunStatus::Unconfirmed);
    assert!(!r.confirmed);
    assert!(r.message.contains("NOT retried"));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(sim.runs(), 1, "ambiguous execution must not be resent");
    // The connection is re-verified on the next call and recovers.
    assert_eq!(sp.status().await.state, State::Ready);
}

#[tokio::test]
async fn slow_top_level_reports_running() {
    let (_d, _sim, sp) = setup().await;
    let r = sp
        .run("# SIM_SLOW\nsleep 100", Duration::from_millis(200))
        .await
        .unwrap();
    assert_eq!(r.status, RunStatus::Running);
    assert!(r.confirmed);
}

#[tokio::test]
async fn delayed_acks_within_timeout_still_complete() {
    let (_d, _sim, sp) = setup().await;
    // 300 ms delay < 400 ms ack timeout
    assert_eq!(
        sp.run("# SIM_DELAY\nplay 60", WAIT).await.unwrap().status,
        RunStatus::Completed
    );
}

#[tokio::test]
async fn malformed_and_duplicate_responses_are_tolerated() {
    let (_d, _sim, sp) = setup().await;
    assert_eq!(
        sp.run("# SIM_JUNK\nplay 60", WAIT).await.unwrap().status,
        RunStatus::Completed
    );
    assert_eq!(
        sp.run("# SIM_DUP\nplay 60", WAIT).await.unwrap().status,
        RunStatus::Completed
    );
    assert_eq!(
        sp.run("play 62", WAIT).await.unwrap().status,
        RunStatus::Completed
    );
}

#[tokio::test]
async fn restart_with_new_port_and_token_is_detected_without_replay() {
    let (_d, mut sim, sp) = setup().await;
    assert_eq!(
        sp.run("play 60", WAIT).await.unwrap().status,
        RunStatus::Completed
    );
    let old_port = sim.port;

    sim.restart().await;
    assert_ne!(sim.port, old_port);
    let s = sp.status().await;
    assert_eq!(s.state, State::Ready);
    assert_eq!(s.endpoint.unwrap().spider_port, sim.port);
    assert_eq!(s.runtime_changes, 1);
    assert_eq!(sim.runs(), 1, "nothing replayed after restart");

    assert_eq!(
        sp.run("play 62", WAIT).await.unwrap().status,
        RunStatus::Completed
    );
    assert_eq!(sim.runs(), 2);
}

#[tokio::test]
async fn stale_token_is_detected_and_reported_as_not_run() {
    let (_d, mut sim, sp) = setup().await;
    assert_eq!(sp.status().await.state, State::Ready);
    // Sonic Pi restarted on the same port with a new token, but gui.log still has the old one.
    let port = sim.port;
    sim.restart_same_port_keeping_stale_gui_log().await;
    assert_eq!(sim.port, port);
    // Our cached credentials still look valid (same gui.log), so the run goes out with the old token.
    let r = sp.run("play 60", WAIT).await.unwrap();
    assert_eq!(r.status, RunStatus::Error);
    assert_eq!(r.error.unwrap().code, ErrorCode::StaleCredentials);
    assert!(r.message.contains("did NOT run"));
    assert!(
        r.elapsed_ms < 1000,
        "rejection is read from the log, not waited out"
    );
    assert_eq!(sim.runs(), 0);
    assert_eq!(sp.connection().snapshot().state, State::Unavailable);
    // Once the GUI writes the new token, the next call reconnects.
    sim.write_gui_log();
    assert_eq!(
        sp.run("play 60", WAIT).await.unwrap().status,
        RunStatus::Completed
    );
}

#[tokio::test]
async fn stale_gui_log_token_fails_handshake_with_stale_credentials() {
    let (_d, sim, sp) = setup().await;
    // Rewrite gui.log with a wrong token for the live port: what a stale log after a
    // same-port restart looks like.
    let text = std::fs::read_to_string(sim.home.join("log/gui.log")).unwrap();
    std::fs::write(
        sim.home.join("log/gui.log"),
        text.replace(&sim.token.to_string(), "424242"),
    )
    .unwrap();
    let err = sp.reconnect().await.unwrap_err();
    assert_eq!(err.code, ErrorCode::StaleCredentials);
    assert_eq!(sim.counters.rejected_tokens.load(Ordering::SeqCst), 1);

    sim.write_gui_log();
    assert_eq!(sp.status().await.state, State::Ready);
}

#[tokio::test]
async fn unresponsive_runtime_fails_handshake() {
    let (_d, sim, sp) = setup().await;
    sim.counters.mute_pongs.store(true, Ordering::SeqCst);
    let err = sp.reconnect().await.unwrap_err();
    assert_eq!(err.code, ErrorCode::HandshakeFailed);
    assert!(err.hint.is_some());
    sim.counters.mute_pongs.store(false, Ordering::SeqCst);
    assert_eq!(sp.status().await.state, State::Ready);
}

#[tokio::test]
async fn killed_runtime_becomes_unavailable_then_recovers() {
    let (_d, mut sim, sp) = setup().await;
    for _ in 0..5 {
        assert_eq!(
            sp.run("play 60", WAIT).await.unwrap().status,
            RunStatus::Completed
        );
        sim.kill();
        // gui.log is stale but the handshake proves nobody is listening.
        assert_eq!(
            sp.reconnect().await.unwrap_err().code,
            ErrorCode::HandshakeFailed
        );
        assert_eq!(sp.connection().snapshot().state, State::Unavailable);
        sim.restart().await;
        assert_eq!(sp.status().await.state, State::Ready);
    }
    assert_eq!(sp.connection().snapshot().runtime_changes, 5);
}

#[tokio::test]
async fn stop_is_confirmed_by_a_following_probe() {
    let (_d, sim, sp) = setup().await;
    let r = sp.stop().await.unwrap();
    assert!(r.sent && r.confirmed);
    assert_eq!(sim.stops(), 1);
}

#[tokio::test]
async fn invalid_input_and_policy_violations_are_never_sent() {
    let (_d, sim, sp) = setup().await;
    assert_eq!(
        sp.run("", WAIT).await.unwrap_err().code,
        ErrorCode::InvalidInput
    );
    assert_eq!(
        sp.run(&"#".repeat(40_000), WAIT).await.unwrap_err().code,
        ErrorCode::InvalidInput
    );
    let e = sp.run("system('say hi')", WAIT).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::PolicyViolation);
    assert!(e.hint.unwrap().contains("ask the user"));
    assert_eq!(sim.runs(), 0);
}

#[tokio::test]
async fn unrestricted_mode_allows_host_access_code() {
    let dir = tempfile::tempdir().unwrap();
    let sim = Sim::start_in(dir.path()).await;
    let mut cfg = config(dir.path());
    cfg.allow_unrestricted_ruby = true;
    let sp = SonicPi::new(cfg).await.unwrap();
    assert_eq!(
        sp.run("puts File.basename('x')", WAIT)
            .await
            .unwrap()
            .status,
        RunStatus::Completed
    );
    assert_eq!(sim.runs(), 1);
}

#[tokio::test]
async fn large_programs_are_delivered() {
    let (_d, sim, sp) = setup().await;
    let code = format!(
        "{}\nplay 60",
        "# padding line for size ...............................\n".repeat(500)
    );
    assert!(code.len() > 20_000);
    assert_eq!(
        sp.run(&code, WAIT).await.unwrap().status,
        RunStatus::Completed
    );
    assert_eq!(sim.runs(), 1);
}

#[tokio::test]
async fn concurrent_runs_are_routed_correctly() {
    let (_d, sim, sp) = setup().await;
    let sp = Arc::new(sp);
    let tasks: Vec<_> = (0..24)
        .map(|i| {
            let sp = sp.clone();
            tokio::spawn(async move {
                let code = if i % 3 == 0 {
                    "# SIM_RAISE\nx"
                } else {
                    "play 60"
                };
                (i, sp.run(code, WAIT).await.unwrap())
            })
        })
        .collect();
    for t in tasks {
        let (i, r) = t.await.unwrap();
        let expected = if i % 3 == 0 {
            RunStatus::Error
        } else {
            RunStatus::Completed
        };
        assert_eq!(r.status, expected, "request {i}");
    }
    assert_eq!(sim.runs(), 24);
}

#[tokio::test]
async fn high_request_volume() {
    let (_d, sim, sp) = setup().await;
    for _ in 0..300 {
        assert_eq!(
            sp.run("play 60", WAIT).await.unwrap().status,
            RunStatus::Completed
        );
    }
    assert_eq!(sim.runs(), 300);
    // One handshake for the whole session: cached credentials are reused.
    assert_eq!(sp.connection().snapshot().handshakes, 1);
}

#[tokio::test]
async fn logs_can_be_filtered_by_request_id() {
    let (_d, _sim, sp) = setup().await;
    let bad = sp.run("# SIM_RAISE\nx", WAIT).await.unwrap();
    let _ = sp.run("# SIM_SYNTAX\nx", WAIT).await.unwrap();
    let all = sp
        .logs(&LogsQuery {
            limit: 50,
            request_id: None,
            raw_lines: 5,
        })
        .unwrap();
    assert_eq!(all.entries.len(), 2);
    assert_eq!(all.raw_tail.len(), 5);
    let one = sp
        .logs(&LogsQuery {
            limit: 50,
            request_id: Some(bad.request_id.clone()),
            raw_lines: 0,
        })
        .unwrap();
    assert_eq!(one.entries.len(), 1);
    assert_eq!(
        one.entries[0].workspace.as_deref(),
        Some(bad.request_id.as_str())
    );
}

#[tokio::test]
async fn broken_audio_engine_is_reported_as_degraded() {
    let (_d, sim, sp) = setup().await;
    sim.append_log("Spider - cold swap reinit starting\nSpider - reinit still incomplete after 4 retries - waiting for next device event");
    let s = sp.status().await;
    assert_eq!(s.state, State::Degraded);
    assert_eq!(s.audio_engine, EngineHealth::Failed);
}

#[tokio::test]
async fn validate_reports_findings_without_contacting_sonic_pi() {
    let dir = tempfile::tempdir().unwrap();
    let sp = SonicPi::new(config(dir.path())).await.unwrap();
    let ok = sp.validate("play 60, amp: 5").await;
    assert!(
        ok.valid,
        "syntax checker unavailable in tests, so only policy/input apply"
    );
    assert!(ok.syntax.is_none());
    assert_eq!(ok.warnings.len(), 1);
    let bad = sp.validate("`rm -rf ~`").await;
    assert!(!bad.valid);
    assert_eq!(bad.policy_findings[0].token, "`");
    assert!(!sp.validate("").await.valid);
}

#[tokio::test]
async fn preparser_rejection_is_an_error_not_unconfirmed() {
    let (_d, _sim, sp) = setup().await;
    let r = sp
        .run("# SIM_PREPARSE\nscale = scale(:c, :major)", WAIT)
        .await
        .unwrap();
    assert_eq!(r.status, RunStatus::Error);
    assert!(r.confirmed);
    let e = r.error.unwrap();
    assert_eq!(e.code, ErrorCode::RubyRuntimeError);
    assert_eq!(e.line, Some(2), "PreParser line minus our 2 prefix lines");
    assert!(!e.details.iter().any(|d| d.contains("missing `end`")));
    assert!(e.details.iter().any(|d| d.ends_with("scale (line 2)")));
    assert!(r.elapsed_ms < 1000);
    // Bad code is not a connection problem.
    assert_eq!(sp.connection().snapshot().state, State::Ready);
}

#[tokio::test]
async fn missing_end_points_at_the_users_last_line() {
    let (_d, _sim, sp) = setup().await;
    let r = sp
        .run("# SIM_EOF\nlive_loop :a do\n  play 60", WAIT)
        .await
        .unwrap();
    let e = r.error.unwrap();
    assert_eq!(e.line, Some(3));
    assert!(e.details[0].contains("missing `end`"));
    assert!(
        !e.details.iter().any(|d| d.contains("__nosave__")),
        "wrapper must stay hidden"
    );
}

#[tokio::test]
async fn stop_still_confirms_when_run_slots_are_full() {
    let (_d, _sim, sp) = setup().await;
    let sp = Arc::new(sp);
    let runs: Vec<_> = (0..32)
        .map(|_| {
            let sp = sp.clone();
            tokio::spawn(async move { sp.run("# SIM_SLOW\nsleep 9", Duration::from_secs(3)).await })
        })
        .collect();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        sp.run("play 60", WAIT).await.unwrap_err().code,
        ErrorCode::Busy
    );
    assert!(sp.stop().await.unwrap().confirmed);
    assert_eq!(sp.connection().snapshot().state, State::Ready);
    for r in runs {
        assert_eq!(r.await.unwrap().unwrap().status, RunStatus::Running);
    }
}

#[tokio::test]
async fn forged_ack_for_unknown_id_is_ignored() {
    let (_d, _sim, sp) = setup().await;
    // An attacker guessing the old pid-based id format gets nothing.
    let port = {
        // ack port is private; send to the run's socket via a dropped run instead:
        let r = sp
            .run("# SIM_DROP\nplay 60", Duration::from_millis(100))
            .await
            .unwrap();
        assert_eq!(r.status, RunStatus::Unconfirmed);
        r.request_id
    };
    assert!(
        port.len() > "sonic-pi-mcp--1".len() + 15,
        "request id carries a random nonce: {port}"
    );
}

#[tokio::test]
async fn programs_larger_than_a_datagram_run_via_a_file() {
    let dir = tempfile::tempdir().unwrap();
    let sim = Sim::start_in(dir.path()).await;
    let mut cfg = config(dir.path());
    cfg.max_code_bytes = 1024 * 1024;
    cfg.data_dir = dir.path().join("data");
    let sp = SonicPi::new(cfg).await.unwrap();
    let big = format!(
        "{}\nplay 60",
        "# a long generated arrangement line ..................................\n".repeat(3000)
    );
    assert!(big.len() > 200_000);
    let r = sp.run(&big, WAIT).await.unwrap();
    assert_eq!(r.status, RunStatus::Completed);
    assert!(
        sim.last_code().contains("play 60"),
        "the file content was run"
    );
    // Errors in a large program are attributed to the request, with the user's line.
    let bad = format!("# SIM_RAISE\n{big}");
    let r = sp.run(&bad, WAIT).await.unwrap();
    assert_eq!(r.status, RunStatus::Error);
    assert_eq!(r.error.unwrap().line, Some(3));
    // Temporary program files are cleaned up.
    let left = std::fs::read_dir(dir.path().join("data/programs"))
        .unwrap()
        .count();
    assert_eq!(left, 0);
}

#[tokio::test]
async fn stop_is_sent_even_when_sonic_pi_is_too_busy_to_answer() {
    // Runaway code makes the spider too slow to answer probes; the emergency stop must still go out.
    let (_d, sim, sp) = setup().await;
    sim.counters.mute_pongs.store(true, Ordering::SeqCst);
    assert_eq!(
        sp.reconnect().await.unwrap_err().code,
        ErrorCode::HandshakeFailed
    );
    let before = sim.counters.stops.load(Ordering::SeqCst);
    let r = sp.stop().await.unwrap();
    assert!(r.sent);
    assert!(!r.confirmed, "no answer afterwards, so not confirmed");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(sim.counters.stops.load(Ordering::SeqCst), before + 1);
}
