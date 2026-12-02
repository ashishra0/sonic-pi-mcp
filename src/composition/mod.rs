//! Composition management: the model is the source of truth, Sonic Pi code is derived.
//!
//! Every edit is a new revision (undo/redo). While the composition is playing, each edit
//! regenerates the code, diffs it against what is playing and sends only the changed loops,
//! which Sonic Pi hot-swaps at their next iteration (RESEARCH.md §5). If Sonic Pi rejects the
//! generated code, the edit is rolled back so model and music never disagree.

pub mod model;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::error::{Error, ErrorCode, Result};
use crate::sonic_pi::{self, RunReport, RunStatus, SonicPi, validate};
use model::{Applied, Composition, Fx, Section, Track};

const MAX_UNDO: usize = 100;
const MAX_FILE_BYTES: u64 = 1024 * 1024;
const FILE_FORMAT: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncState {
    /// Not playing: edits only change the model.
    Stopped,
    /// Playing and Sonic Pi confirmed the latest edit.
    InSync,
    /// Playing state unknown (a push was unconfirmed or failed to send): call composition_play.
    Unknown,
}

struct Session {
    comp: Composition,
    undo: Vec<(Composition, String)>,
    redo: Vec<(Composition, String)>,
    history: VecDeque<(u64, String)>,
    /// What Sonic Pi is playing, if we know.
    applied: Option<Applied>,
    playing: bool,
    dirty: bool,
}

impl Session {
    fn sync_state(&self) -> SyncState {
        match (self.playing, &self.applied) {
            (false, _) => SyncState::Stopped,
            (true, Some(_)) => SyncState::InSync,
            (true, None) => SyncState::Unknown,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct TrackView {
    pub name: String,
    pub synth: Option<String>,
    pub fx: Vec<Fx>,
    pub amp: f64,
    pub effective_amp: f64,
    pub muted: bool,
    pub solo: bool,
    pub body: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct View {
    pub name: String,
    pub revision: u64,
    pub bpm: f64,
    pub root: String,
    pub mode: String,
    pub beats_per_bar: u32,
    pub section: Option<String>,
    pub sections: Vec<Section>,
    pub tracks: Vec<TrackView>,
    pub sync: SyncState,
    pub unsaved_changes: bool,
    pub can_undo: bool,
    pub can_redo: bool,
    pub history: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct OpReport {
    pub change: String,
    pub composition: View,
    /// Loops sent to Sonic Pi for this change (empty when stopped or nothing audible changed).
    pub pushed: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run: Option<RunReport>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

#[derive(Serialize, Deserialize)]
struct SavedFile {
    format: u32,
    composition: Composition,
}

pub struct Studio {
    sp: Arc<SonicPi>,
    dir: PathBuf,
    session: tokio::sync::Mutex<Option<Session>>,
}

/// Result of pushing code to Sonic Pi.
enum Push {
    Nothing,
    Confirmed(Vec<RunReport>),
    /// Sonic Pi rejected the code (Ruby error): the change must be rolled back.
    Rejected(RunReport),
    /// Not sent, or unconfirmed: playing state unknown.
    Unknown(String, Option<RunReport>),
}

impl Studio {
    pub fn new(sp: Arc<SonicPi>) -> Self {
        let dir = sp.connection().config().data_dir.join("compositions");
        Self {
            sp,
            dir,
            session: tokio::sync::Mutex::new(None),
        }
    }

    fn view(s: &Session, with_code: bool) -> View {
        let c = &s.comp;
        View {
            name: c.name.clone(),
            revision: c.revision,
            bpm: c.bpm,
            root: c.root.clone(),
            mode: c.mode.clone(),
            beats_per_bar: c.beats_per_bar,
            section: c.section.clone(),
            sections: c.sections.clone(),
            tracks: c
                .tracks
                .iter()
                .map(|t| TrackView {
                    name: t.name.clone(),
                    synth: t.synth.clone(),
                    fx: t.fx.clone(),
                    amp: t.amp,
                    effective_amp: c.effective_amp(t),
                    muted: t.muted,
                    solo: t.solo,
                    body: t.body.clone(),
                })
                .collect(),
            sync: s.sync_state(),
            unsaved_changes: s.dirty,
            can_undo: !s.undo.is_empty(),
            can_redo: !s.redo.is_empty(),
            history: s
                .history
                .iter()
                .map(|(r, d)| format!("r{r}: {d}"))
                .collect(),
            code: with_code.then(|| {
                c.full_code()
                    .unwrap_or_else(|e| format!("# cannot generate: {e}"))
            }),
        }
    }

    fn no_composition() -> Error {
        Error::new(ErrorCode::NotFound, "no composition is open")
            .with_hint("call composition_create, or composition_load to open a saved one")
    }

    /// Check a track body before it enters the model.
    async fn check_body(&self, body: &str) -> Result<()> {
        let cfg = self.sp.connection().config();
        validate::check_input(body, cfg.max_code_bytes / 2)?;
        if !cfg.allow_unrestricted_ruby {
            let f = validate::policy_findings(body);
            if !f.is_empty() {
                return Err(validate::policy_error(&f));
            }
        }
        let masked = crate::knowledge::check::mask(body);
        let has = |w: &str| {
            masked
                .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .any(|t| t == w)
        };
        if !has("sleep") && !has("sync") {
            return Err(Error::new(
                ErrorCode::InvalidInput,
                "track body never sleeps: a live_loop must `sleep` (total = loop length in beats)",
            )
            .with_hint("end the body with e.g. `sleep 1`"));
        }
        if let Ok(cat) = self.sp.knowledge().catalog().await {
            let findings = crate::knowledge::check::check(body, &cat);
            if !findings.is_empty() {
                let list: Vec<String> = findings
                    .iter()
                    .map(|f| match f.suggestions.first() {
                        Some(s) => format!("{} (did you mean {s}?)", f.message),
                        None => f.message.clone(),
                    })
                    .collect();
                return Err(Error::new(ErrorCode::InvalidInput, list.join("; ")));
            }
        }
        Ok(())
    }

    /// Send code to Sonic Pi in chunks that fit the code-size limit (split at loop boundaries).
    async fn push(&self, parts: Vec<String>) -> Push {
        let parts: Vec<String> = parts.into_iter().filter(|p| !p.is_empty()).collect();
        if parts.is_empty() {
            return Push::Nothing;
        }
        // Room for the acknowledgement wrapper.
        let limit = self
            .sp
            .connection()
            .config()
            .max_code_bytes
            .saturating_sub(1024)
            .max(1024);
        let mut chunks: Vec<String> = Vec::new();
        for p in parts {
            match chunks.last_mut() {
                Some(c) if c.len() + p.len() <= limit => c.push_str(&p),
                _ => chunks.push(p),
            }
        }
        let mut reports = Vec::new();
        for chunk in chunks {
            match self.sp.run(&chunk, sonic_pi::DEFAULT_WAIT).await {
                // Earlier chunks already run: some loops changed, so the state is unknown, not rejected.
                Ok(r) if r.status == RunStatus::Error && !reports.is_empty() => {
                    return Push::Unknown(
                        "part of the update was applied before Sonic Pi rejected the rest".into(),
                        Some(r),
                    );
                }
                Ok(r) if r.status == RunStatus::Error => return Push::Rejected(r),
                Ok(r) if r.status == RunStatus::Unconfirmed => {
                    return Push::Unknown(
                        "Sonic Pi did not acknowledge the update".into(),
                        Some(r),
                    );
                }
                Ok(r) => reports.push(r),
                Err(e) => return Push::Unknown(e.to_string(), None),
            }
        }
        Push::Confirmed(reports)
    }

    /// Apply an edit as a new revision, pushing the difference if playing.
    async fn mutate(
        &self,
        change: String,
        f: impl FnOnce(&mut Composition) -> Result<()>,
    ) -> Result<OpReport> {
        let mut guard = self.session.lock().await;
        let s = guard.as_mut().ok_or_else(Self::no_composition)?;
        let mut next = s.comp.clone();
        f(&mut next)?;
        next.revision += 1;
        let next_applied = Applied::of(&next)?; // also validates every generated name
        self.commit(s, next, next_applied, change, true).await
    }

    async fn commit(
        &self,
        s: &mut Session,
        next: Composition,
        next_applied: Applied,
        change: String,
        record_undo: bool,
    ) -> Result<OpReport> {
        let mut warnings = Vec::new();
        let mut pushed = Vec::new();
        let mut run = None;
        if s.playing {
            let (code, changed) = match &s.applied {
                Some(a) => a.diff(&next_applied),
                // Unknown state: resend everything.
                None => Applied::default().diff(&next_applied),
            };
            match self.push(vec![code]).await {
                Push::Nothing => {}
                Push::Confirmed(mut r) => {
                    s.applied = Some(next_applied);
                    pushed = changed;
                    run = r.pop();
                }
                Push::Rejected(r) => {
                    let msg = r
                        .error
                        .as_ref()
                        .map(|e| e.message.clone())
                        .unwrap_or_default();
                    return Err(Error::new(
                        ErrorCode::RubyRuntimeError,
                        format!("Sonic Pi rejected the change, so it was not applied (the music is unchanged): {msg}"),
                    )
                    .with_hint(format!("error details: {}", serde_json::to_string(&r.error).unwrap_or_default())));
                }
                Push::Unknown(why, r) => {
                    s.applied = None;
                    run = r;
                    warnings.push(format!(
                        "the model was updated but the music may not match ({why}); call composition_play to resync"
                    ));
                }
            }
        }
        if record_undo {
            s.undo.push((s.comp.clone(), change.clone()));
            if s.undo.len() > MAX_UNDO {
                s.undo.remove(0);
            }
            s.redo.clear();
        }
        s.comp = next;
        s.dirty = true;
        s.history.push_back((s.comp.revision, change.clone()));
        if s.history.len() > MAX_UNDO {
            s.history.pop_front();
        }
        Ok(OpReport {
            change,
            composition: Self::view(s, false),
            pushed,
            run,
            warnings,
        })
    }

    pub async fn create(
        &self,
        name: &str,
        bpm: f64,
        root: &str,
        mode: &str,
        beats_per_bar: u32,
    ) -> Result<OpReport> {
        let comp = Composition::new(name, bpm, root, mode, beats_per_bar)?;
        if let Ok(cat) = self.sp.knowledge().catalog().await {
            if !cat.scales.contains_key(&comp.mode) {
                let s =
                    crate::knowledge::suggest(&comp.mode, cat.scales.keys().map(String::as_str));
                return Err(Error::new(
                    ErrorCode::InvalidInput,
                    format!("unknown scale `{}`", comp.mode),
                )
                .with_hint(format!(
                    "did you mean: {}? (list_catalog kind=scales)",
                    s.join(", ")
                )));
            }
        }
        let mut guard = self.session.lock().await;
        let mut warnings = Vec::new();
        if let Some(old) = guard.as_ref() {
            if old.dirty {
                warnings.push(format!(
                    "composition `{}` had unsaved changes and was closed",
                    old.comp.name
                ));
            }
            if old.playing {
                warnings.push(format!(
                    "`{}` may still be playing; use sonic_pi_stop or composition_stop first",
                    old.comp.name
                ));
            }
        }
        let s = Session {
            comp,
            undo: vec![],
            redo: vec![],
            history: VecDeque::from([(0, "created".to_string())]),
            applied: None,
            playing: false,
            dirty: true,
        };
        let report = OpReport {
            change: "created".into(),
            composition: Self::view(&s, false),
            pushed: vec![],
            run: None,
            warnings,
        };
        *guard = Some(s);
        Ok(report)
    }

    pub async fn get(&self, with_code: bool) -> Result<View> {
        let guard = self.session.lock().await;
        guard
            .as_ref()
            .map(|s| Self::view(s, with_code))
            .ok_or_else(Self::no_composition)
    }

    pub async fn play(&self) -> Result<OpReport> {
        let mut guard = self.session.lock().await;
        let s = guard.as_mut().ok_or_else(Self::no_composition)?;
        if s.comp.tracks.is_empty() {
            return Err(
                Error::new(ErrorCode::InvalidInput, "the composition has no tracks yet")
                    .with_hint("add one with track_add"),
            );
        }
        let applied = Applied::of(&s.comp)?;
        let mut parts = vec![applied.state.clone()];
        parts.extend(applied.loops.values().cloned());
        let (pushed, run, warnings) = match self.push(parts).await {
            Push::Confirmed(mut r) => {
                s.applied = Some(applied.clone());
                s.playing = true;
                (applied.loops.keys().cloned().collect(), r.pop(), vec![])
            }
            Push::Nothing => (vec![], None, vec![]),
            Push::Rejected(r) => {
                let msg = r
                    .error
                    .as_ref()
                    .map(|e| format!("{} (line {:?})", e.message, e.line))
                    .unwrap_or_default();
                return Err(Error::new(ErrorCode::RubyRuntimeError, format!("Sonic Pi rejected the composition: {msg}"))
                    .with_hint("fix the track named in the error with track_update, then composition_play again"));
            }
            Push::Unknown(why, r) => {
                s.playing = true;
                s.applied = None;
                (vec![], r, vec![format!("playback not confirmed: {why}")])
            }
        };
        Ok(OpReport {
            change: "play".into(),
            composition: Self::view(s, false),
            pushed,
            run,
            warnings,
        })
    }

    /// Stop only this composition's loops (other music keeps playing).
    pub async fn stop(&self) -> Result<OpReport> {
        let mut guard = self.session.lock().await;
        let s = guard.as_mut().ok_or_else(Self::no_composition)?;
        let names: Vec<String> = Applied::of(&s.comp)?.loops.into_keys().collect();
        let code: String = names
            .iter()
            .map(|n| Composition::stop_loop_code(n))
            .collect();
        let mut warnings = Vec::new();
        let run = match self.push(vec![code]).await {
            Push::Confirmed(mut r) => r.pop(),
            Push::Rejected(r) | Push::Unknown(_, Some(r)) => {
                warnings.push("stop was not confirmed; sonic_pi_stop stops everything".into());
                Some(r)
            }
            Push::Unknown(why, None) => {
                warnings.push(format!("stop not sent: {why}"));
                None
            }
            Push::Nothing => None,
        };
        s.playing = false;
        s.applied = None;
        Ok(OpReport {
            change: "stop".into(),
            composition: Self::view(s, false),
            pushed: names,
            run,
            warnings,
        })
    }

    /// Called when everything was stopped by other means (sonic_pi_stop).
    pub async fn on_global_stop(&self) {
        if let Some(s) = self.session.lock().await.as_mut() {
            s.playing = false;
            s.applied = None;
        }
    }

    pub async fn track_add(&self, t: Track) -> Result<OpReport> {
        model::check_name("track", &t.name)?;
        model::check_amp(t.amp)?;
        self.check_body(&t.body).await?;
        self.check_sounds(t.synth.as_deref(), &t.fx).await?;
        let name = t.name.clone();
        self.mutate(format!("add track {name}"), move |c| {
            if c.tracks.iter().any(|x| x.name == t.name) {
                return Err(Error::new(
                    ErrorCode::InvalidInput,
                    format!("track `{}` already exists", t.name),
                )
                .with_hint("use track_update to change it"));
            }
            if c.tracks.len() >= model::MAX_TRACKS {
                return Err(Error::new(
                    ErrorCode::InvalidInput,
                    format!("at most {} tracks", model::MAX_TRACKS),
                ));
            }
            if t.fx.len() > model::MAX_FX_PER_TRACK {
                return Err(Error::new(
                    ErrorCode::InvalidInput,
                    format!("at most {} effects per track", model::MAX_FX_PER_TRACK),
                ));
            }
            c.tracks.push(t);
            Ok(())
        })
        .await
    }

    pub async fn track_update(
        &self,
        name: &str,
        body: Option<String>,
        synth: Option<String>,
        amp: Option<f64>,
        muted: Option<bool>,
        solo: Option<bool>,
    ) -> Result<OpReport> {
        if let Some(b) = &body {
            self.check_body(b).await?;
        }
        if let Some(a) = amp {
            model::check_amp(a)?;
        }
        let synth = synth.map(|s| {
            if s == "none" || s.is_empty() {
                None
            } else {
                Some(s)
            }
        });
        if let Some(Some(s)) = &synth {
            self.check_sounds(Some(s), &[]).await?;
        }
        let mut what = Vec::new();
        if body.is_some() {
            what.push("body");
        }
        if synth.is_some() {
            what.push("synth");
        }
        if amp.is_some() {
            what.push("amp");
        }
        match muted {
            Some(true) => what.push("mute"),
            Some(false) => what.push("unmute"),
            None => {}
        }
        match solo {
            Some(true) => what.push("solo"),
            Some(false) => what.push("unsolo"),
            None => {}
        }
        if what.is_empty() {
            return Err(Error::new(
                ErrorCode::InvalidInput,
                "nothing to update: give body, synth, amp, muted and/or solo",
            ));
        }
        let n = name.to_string();
        self.mutate(
            format!("update track {name} ({})", what.join(", ")),
            move |c| {
                let t = c.track_mut(&n)?;
                if let Some(b) = body {
                    t.body = b;
                }
                if let Some(s) = synth {
                    t.synth = s;
                }
                if let Some(a) = amp {
                    t.amp = a;
                }
                if let Some(m) = muted {
                    t.muted = m;
                }
                if let Some(s) = solo {
                    t.solo = s;
                }
                Ok(())
            },
        )
        .await
    }

    pub async fn track_remove(&self, name: &str) -> Result<OpReport> {
        let n = name.to_string();
        self.mutate(format!("remove track {name}"), move |c| {
            c.track(&n)?;
            c.tracks.retain(|t| t.name != n);
            for s in &mut c.sections {
                s.tracks.retain(|t| *t != n);
            }
            Ok(())
        })
        .await
    }

    pub async fn tempo_set(
        &self,
        bpm: f64,
        root: Option<String>,
        mode: Option<String>,
    ) -> Result<OpReport> {
        model::check_bpm(bpm)?;
        if let (Some(m), Ok(cat)) = (&mode, self.sp.knowledge().catalog().await) {
            let m = crate::knowledge::normalize(m);
            if !cat.scales.contains_key(&m) {
                return Err(
                    Error::new(ErrorCode::InvalidInput, format!("unknown scale `{m}`"))
                        .with_hint("see list_catalog kind=scales"),
                );
            }
        }
        let mut change = format!("tempo {bpm} BPM");
        if let Some(r) = &root {
            change += &format!(", root {r}");
        }
        if let Some(m) = &mode {
            change += &format!(", mode {m}");
        }
        self.mutate(change, move |c| {
            c.bpm = bpm;
            if let Some(r) = root {
                c.root = r.trim_start_matches(':').to_string();
            }
            if let Some(m) = mode {
                c.mode = m.trim_start_matches(':').to_string();
            }
            Ok(())
        })
        .await
    }

    pub async fn effect_apply(&self, track: &str, fx: Fx, remove: bool) -> Result<OpReport> {
        if !remove {
            self.check_sounds(None, std::slice::from_ref(&fx)).await?;
        }
        let n = track.to_string();
        let change = if remove {
            format!("remove {} from {track}", fx.name)
        } else {
            format!("apply {} to {track}", fx.name)
        };
        self.mutate(change, move |c| {
            let t = c.track_mut(&n)?;
            let name = fx.name.trim_start_matches(':').to_string();
            let pos = t.fx.iter().position(|f| f.name == name);
            match (remove, pos) {
                (true, Some(i)) => {
                    t.fx.remove(i);
                }
                (true, None) => {
                    return Err(Error::new(
                        ErrorCode::NotFound,
                        format!("track `{n}` has no `{name}` effect"),
                    ));
                }
                (false, Some(i)) => {
                    t.fx[i] = Fx {
                        name,
                        opts: fx.opts,
                    }
                }
                (false, None) => {
                    if t.fx.len() >= model::MAX_FX_PER_TRACK {
                        return Err(Error::new(
                            ErrorCode::InvalidInput,
                            "too many effects on this track",
                        ));
                    }
                    t.fx.push(Fx {
                        name,
                        opts: fx.opts,
                    });
                }
            }
            Ok(())
        })
        .await
    }

    /// Switch to a section (defining or redefining it when `tracks` is given). `None`/`all` = every track.
    pub async fn section_transition(
        &self,
        name: Option<String>,
        tracks: Option<Vec<String>>,
    ) -> Result<OpReport> {
        let name = name.filter(|n| n != "all");
        if let Some(n) = &name {
            model::check_name("section", n)?;
        }
        let change = match &name {
            Some(n) => format!("transition to section {n}"),
            None => "transition to all tracks".into(),
        };
        self.mutate(change, move |c| {
            if let Some(n) = &name {
                if let Some(ts) = tracks {
                    for t in &ts {
                        c.track(t)?;
                    }
                    match c.sections.iter_mut().find(|s| &s.name == n) {
                        Some(s) => s.tracks = ts,
                        None => c.sections.push(Section {
                            name: n.clone(),
                            tracks: ts,
                        }),
                    }
                } else if !c.sections.iter().any(|s| &s.name == n) {
                    return Err(Error::new(ErrorCode::NotFound, format!("no section `{n}`"))
                        .with_hint(
                            "define it by passing `tracks` with the names audible in that section",
                        ));
                }
            }
            c.section = name;
            Ok(())
        })
        .await
    }

    pub async fn undo(&self) -> Result<OpReport> {
        self.step(true).await
    }

    pub async fn redo(&self) -> Result<OpReport> {
        self.step(false).await
    }

    async fn step(&self, undo: bool) -> Result<OpReport> {
        let mut guard = self.session.lock().await;
        let s = guard.as_mut().ok_or_else(Self::no_composition)?;
        let stack = if undo { &mut s.undo } else { &mut s.redo };
        let Some((target, desc)) = stack.last().cloned() else {
            return Err(Error::new(
                ErrorCode::InvalidInput,
                if undo {
                    "nothing to undo"
                } else {
                    "nothing to redo"
                },
            ));
        };
        let applied = Applied::of(&target)?;
        let current = s.comp.clone();
        let change = format!("{} {desc}", if undo { "undo" } else { "redo" });
        // On failure (Sonic Pi rejected it) the stacks are untouched.
        let report = self.commit(s, target, applied, change, false).await?;
        if undo {
            s.undo.pop();
            s.redo.push((current, desc));
        } else {
            s.redo.pop();
            s.undo.push((current, desc));
        }
        let mut report = report;
        report.composition = Self::view(s, false);
        Ok(report)
    }

    async fn check_sounds(&self, synth: Option<&str>, fx: &[Fx]) -> Result<()> {
        let Ok(cat) = self.sp.knowledge().catalog().await else {
            return Ok(());
        };
        if let Some(s) = synth {
            cat.synth(s)?;
        }
        for f in fx {
            let e = cat.effect(&f.name)?;
            for k in f.opts.keys() {
                if !e.params.iter().any(|p| &p.name == k) {
                    let names: Vec<&str> = e.params.iter().map(|p| p.name.as_str()).collect();
                    return Err(Error::new(
                        ErrorCode::InvalidInput,
                        format!("effect `{}` has no option `{k}`", e.name),
                    )
                    .with_hint(format!("options: {}", names.join(", "))));
                }
            }
        }
        Ok(())
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.join(format!("{name}.json"))
    }

    pub async fn save(&self) -> Result<serde_json::Value> {
        let mut guard = self.session.lock().await;
        let s = guard.as_mut().ok_or_else(Self::no_composition)?;
        let io =
            |e: std::io::Error| Error::new(ErrorCode::InvalidInput, format!("cannot save: {e}"));
        std::fs::create_dir_all(&self.dir).map_err(io)?;
        let path = self.path(&s.comp.name);
        let tmp = path.with_extension("json.tmp");
        let text = serde_json::to_string_pretty(&SavedFile {
            format: FILE_FORMAT,
            composition: s.comp.clone(),
        })
        .map_err(|e| Error::new(ErrorCode::InvalidInput, e.to_string()))?;
        std::fs::write(&tmp, text).map_err(io)?;
        std::fs::rename(&tmp, &path).map_err(io)?;
        s.dirty = false;
        Ok(serde_json::json!({ "saved": path.display().to_string(), "revision": s.comp.revision }))
    }

    pub fn list_saved(&self) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(&self.dir)
            .map(|d| {
                d.filter_map(|e| e.ok())
                    .filter_map(|e| {
                        e.file_name()
                            .to_str()
                            .and_then(|n| n.strip_suffix(".json"))
                            .map(String::from)
                    })
                    .collect()
            })
            .unwrap_or_default();
        v.sort();
        v
    }

    pub async fn load(&self, name: &str) -> Result<OpReport> {
        model::check_name("composition", name)?;
        let path = self.path(name);
        let len = std::fs::metadata(&path).map(|m| m.len()).map_err(|_| {
            Error::new(
                ErrorCode::NotFound,
                format!("no saved composition `{name}`"),
            )
            .with_hint(format!("saved: {}", self.list_saved().join(", ")))
        })?;
        if len > MAX_FILE_BYTES {
            return Err(Error::new(
                ErrorCode::InvalidInput,
                "composition file is too large",
            ));
        }
        let text = std::fs::read_to_string(&path)
            .map_err(|e| Error::new(ErrorCode::InvalidInput, e.to_string()))?;
        let file: SavedFile = serde_json::from_str(&text).map_err(|e| {
            Error::new(
                ErrorCode::InvalidInput,
                format!("{} is not a valid composition file: {e}", path.display()),
            )
        })?;
        let c = file.composition;
        // Files are editable outside the server: re-validate everything that reaches Ruby.
        model::check_name("composition", &c.name)?;
        model::check_bpm(c.bpm)?;
        for t in &c.tracks {
            model::check_name("track", &t.name)?;
            model::check_amp(t.amp)?;
            // Same size, policy and loop checks as track_add: an edited file must not bypass them.
            self.check_body(&t.body).await?;
        }
        Applied::of(&c)?;
        let mut report = self
            .create(&c.name, c.bpm, &c.root, &c.mode, c.beats_per_bar)
            .await?;
        let mut guard = self.session.lock().await;
        if let Some(s) = guard.as_mut() {
            s.comp = c;
            s.dirty = false;
            s.history =
                VecDeque::from([(s.comp.revision, format!("loaded from {}", path.display()))]);
            report.composition = Self::view(s, false);
        }
        report.change = "loaded".into();
        report
            .warnings
            .push("loaded but not playing: call composition_play".into());
        Ok(report)
    }
}
