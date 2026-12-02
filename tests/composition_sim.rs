//! Phase 2 (compositions) against the simulated Sonic Pi.

mod support;

use std::sync::Arc;

use sonic_pi_mcp::composition::model::{Fx, Track};
use sonic_pi_mcp::composition::{Studio, SyncState};
use sonic_pi_mcp::config::{Config, RawConfig};
use sonic_pi_mcp::error::ErrorCode;
use sonic_pi_mcp::sonic_pi::SonicPi;
use support::Sim;

fn track(name: &str, body: &str) -> Track {
    Track {
        name: name.into(),
        body: body.into(),
        synth: None,
        fx: vec![],
        amp: 1.0,
        muted: false,
        solo: false,
    }
}

async fn setup() -> (tempfile::TempDir, Sim, Arc<SonicPi>, Studio) {
    let dir = tempfile::tempdir().unwrap();
    let sim = Sim::start_in(dir.path()).await;
    let cfg = Config::from_raw(RawConfig {
        sonic_pi_home: Some(dir.path().to_path_buf()),
        sonic_pi_app: Some(dir.path().join("no-app")),
        no_process_scan: true,
        ack_timeout_ms: 400,
        max_code_bytes: 32_768,
        data_dir: Some(dir.path().join("data")),
        ..Default::default()
    })
    .unwrap();
    let sp = Arc::new(SonicPi::new(cfg).await.unwrap());
    let studio = Studio::new(sp.clone());
    (dir, sim, sp, studio)
}

async fn with_two_tracks(studio: &Studio) {
    studio
        .create("song", 120.0, "a3", "minor", 4)
        .await
        .unwrap();
    studio
        .track_add(track("kick", "sample :bd_haus\nsleep 1"))
        .await
        .unwrap();
    studio
        .track_add(track("lead", "play scale(root, mode).choose\nsleep 0.5"))
        .await
        .unwrap();
}

#[tokio::test]
async fn edits_while_stopped_only_change_the_model() {
    let (_d, sim, _sp, studio) = setup().await;
    with_two_tracks(&studio).await;
    let v = studio.get(true).await.unwrap();
    assert_eq!(v.tracks.len(), 2);
    assert_eq!(v.sync, SyncState::Stopped);
    assert_eq!(v.revision, 2);
    assert!(
        v.code
            .unwrap()
            .contains("live_loop :song__lead, sync: :song__clock")
    );
    assert_eq!(sim.runs(), 0);
}

#[tokio::test]
async fn live_edits_push_only_what_changed() {
    let (_d, sim, _sp, studio) = setup().await;
    with_two_tracks(&studio).await;

    let r = studio.play().await.unwrap();
    assert_eq!(r.composition.sync, SyncState::InSync);
    let code = sim.last_code();
    assert!(
        code.contains("set :song__bpm, 120.0")
            && code.contains(":song__clock")
            && code.contains(":song__kick")
            && code.contains(":song__lead")
    );

    let r = studio
        .track_update(
            "lead",
            Some("play 60\nsleep 1".into()),
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(r.pushed, ["song__lead"]);
    let code = sim.last_code();
    assert!(
        code.contains("live_loop :song__lead")
            && !code.contains("song__kick")
            && !code.contains("set :song__bpm")
    );

    let r = studio.tempo_set(96.0, None, None).await.unwrap();
    assert_eq!(r.pushed, ["tempo/key"]);
    assert!(
        sim.last_code().contains("set :song__bpm, 96.0") && !sim.last_code().contains("live_loop")
    );

    let r = studio
        .track_update("kick", None, None, None, Some(true), None)
        .await
        .unwrap();
    assert_eq!(r.pushed, ["song__kick"]);
    assert!(sim.last_code().contains("with_fx :level, amp: 0.0 do"));

    let r = studio
        .effect_apply(
            "lead",
            Fx {
                name: "reverb".into(),
                opts: [("room".to_string(), 0.7)].into(),
            },
            false,
        )
        .await
        .unwrap();
    assert_eq!(r.pushed, ["song__lead"]);
    assert!(sim.last_code().contains("with_fx :reverb, room: 0.7 do"));

    let r = studio
        .section_transition(Some("intro".into()), Some(vec!["lead".into()]))
        .await
        .unwrap();
    assert_eq!(r.composition.section.as_deref(), Some("intro"));

    let r = studio.track_remove("kick").await.unwrap();
    assert_eq!(r.pushed, ["song__kick (stopped)"]);
    assert!(
        sim.last_code()
            .contains("live_loop :song__kick do\n  stop\nend")
    );
}

#[tokio::test]
async fn undo_redo_restore_model_and_music() {
    let (_d, sim, _sp, studio) = setup().await;
    with_two_tracks(&studio).await;
    studio.play().await.unwrap();
    studio
        .track_update(
            "lead",
            Some("play 72\nsleep 1".into()),
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();

    let r = studio.undo().await.unwrap();
    assert!(r.change.starts_with("undo"));
    assert_eq!(
        r.composition.tracks[1].body,
        "play scale(root, mode).choose\nsleep 0.5"
    );
    assert!(sim.last_code().contains("play scale(root, mode).choose"));
    assert!(r.composition.can_redo);

    let r = studio.redo().await.unwrap();
    assert_eq!(r.composition.tracks[1].body, "play 72\nsleep 1");
    assert!(sim.last_code().contains("play 72"));
    assert_eq!(
        studio.redo().await.unwrap_err().code,
        ErrorCode::InvalidInput
    );
}

#[tokio::test]
async fn rejected_code_rolls_back_the_model() {
    let (_d, _sim, _sp, studio) = setup().await;
    with_two_tracks(&studio).await;
    studio.play().await.unwrap();
    let before = studio.get(false).await.unwrap().revision;
    let e = studio
        .track_update(
            "lead",
            Some("# SIM_RAISE\nplay :nope\nsleep 1".into()),
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::RubyRuntimeError);
    assert!(e.message.contains("not applied"));
    let v = studio.get(false).await.unwrap();
    assert_eq!(v.revision, before);
    assert_eq!(v.tracks[1].body, "play scale(root, mode).choose\nsleep 0.5");
    assert_eq!(v.sync, SyncState::InSync);
}

#[tokio::test]
async fn unconfirmed_push_marks_sync_unknown_and_play_resyncs() {
    let (_d, _sim, _sp, studio) = setup().await;
    with_two_tracks(&studio).await;
    studio.play().await.unwrap();
    let r = studio
        .track_update(
            "lead",
            Some("# SIM_DROP\nplay 60\nsleep 1".into()),
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(r.composition.sync, SyncState::Unknown);
    assert!(r.warnings[0].contains("composition_play"));
    studio
        .track_update(
            "lead",
            Some("play 61\nsleep 1".into()),
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        studio.play().await.unwrap().composition.sync,
        SyncState::InSync
    );
}

#[tokio::test]
async fn bad_input_never_reaches_sonic_pi() {
    let (_d, sim, _sp, studio) = setup().await;
    studio
        .create("song", 120.0, "c3", "major", 4)
        .await
        .unwrap();
    for (name, body) in [
        ("Bad", "sleep 1"),
        ("a__b", "sleep 1"),
        ("ok", "play 60"),               // never sleeps
        ("ok", "system('id')\nsleep 1"), // policy
        ("ok", ""),
    ] {
        assert!(
            studio.track_add(track(name, body)).await.is_err(),
            "{name}: {body}"
        );
    }
    let mut t = track("ok", "sleep 1");
    t.synth = Some("x\nsystem 'id'".into());
    assert!(studio.track_add(t).await.is_err());
    assert!(
        studio
            .create("song", 9999.0, "c3", "major", 4)
            .await
            .is_err()
    );
    assert_eq!(
        studio.track_remove("nope").await.unwrap_err().code,
        ErrorCode::NotFound
    );
    assert_eq!(sim.runs(), 0);
}

#[tokio::test]
async fn save_and_load_round_trip() {
    let (d, _sim, _sp, studio) = setup().await;
    with_two_tracks(&studio).await;
    let saved = studio.save().await.unwrap();
    assert!(saved["saved"].as_str().unwrap().ends_with("song.json"));
    assert!(!studio.get(false).await.unwrap().unsaved_changes);
    studio
        .create("other", 90.0, "c3", "major", 4)
        .await
        .unwrap();
    assert_eq!(studio.list_saved(), ["song"]);
    let r = studio.load("song").await.unwrap();
    assert_eq!(r.composition.tracks.len(), 2);
    assert_eq!(r.composition.bpm, 120.0);

    // A tampered file is rejected, not executed.
    let path = d.path().join("data/compositions/song.json");
    let text = std::fs::read_to_string(&path)
        .unwrap()
        .replace("\"kick\"", "\"kick; system('id')\"");
    std::fs::write(&path, text).unwrap();
    assert!(studio.load("song").await.is_err());
    // A tampered body is checked like track_add: the policy guard rail applies to loaded files too.
    studio.save().await.unwrap(); // rewrite a valid song.json from the open composition
    let mut v: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    v["composition"]["name"] = "song".into();
    v["composition"]["tracks"][0]["name"] = "kick".into();
    v["composition"]["tracks"][0]["body"] = "system('id')\nsleep 1".into();
    std::fs::write(&path, v.to_string()).unwrap();
    assert_eq!(
        studio.load("song").await.unwrap_err().code,
        ErrorCode::PolicyViolation
    );
    assert_eq!(
        studio.load("../etc").await.unwrap_err().code,
        ErrorCode::InvalidInput
    );
}

#[tokio::test]
async fn global_stop_marks_composition_stopped() {
    let (_d, _sim, sp, studio) = setup().await;
    with_two_tracks(&studio).await;
    studio.play().await.unwrap();
    sp.stop().await.unwrap();
    studio.on_global_stop().await;
    assert_eq!(studio.get(false).await.unwrap().sync, SyncState::Stopped);
    let r = studio.stop().await.unwrap();
    assert!(r.pushed.contains(&"song__lead".to_string()));
}
