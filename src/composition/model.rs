//! The composition model (source of truth) and the Sonic Pi code derived from it.
//!
//! Each track becomes one `live_loop :<composition>__<track>`; a clock loop
//! `:<composition>__clock` gives tracks a common bar to start on. Tempo, root note and mode live
//! in Sonic Pi's time-state (`set`/`get`) so changing them never redefines a loop.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::error::{Error, ErrorCode, Result};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[schemars(inline)]
pub struct Fx {
    /// Effect name, e.g. `reverb` (see list_catalog).
    pub name: String,
    /// Numeric options, e.g. `{"room": 0.8, "mix": 0.4}` (see get_parameters).
    #[serde(default)]
    pub opts: BTreeMap<String, f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Track {
    pub name: String,
    /// Sonic Pi code for ONE iteration of the loop. Must `sleep` (or `sync`). May use `root`
    /// and `mode` (the composition's key), e.g. `play scale(root, mode).choose`.
    pub body: String,
    pub synth: Option<String>,
    #[serde(default)]
    pub fx: Vec<Fx>,
    pub amp: f64,
    #[serde(default)]
    pub muted: bool,
    #[serde(default)]
    pub solo: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Section {
    pub name: String,
    /// Tracks audible in this section; all others are silenced.
    pub tracks: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Composition {
    pub name: String,
    pub bpm: f64,
    /// Root note, e.g. `a3`.
    pub root: String,
    /// Scale name, e.g. `minor` (see list_catalog).
    pub mode: String,
    pub beats_per_bar: u32,
    pub tracks: Vec<Track>,
    #[serde(default)]
    pub sections: Vec<Section>,
    /// Active section, if any. `None` = every (unmuted) track plays.
    pub section: Option<String>,
    pub revision: u64,
}

pub const MAX_TRACKS: usize = 32;
pub const MAX_FX_PER_TRACK: usize = 8;

/// Composition, track and section names: `[a-z][a-z0-9_]{0,31}`. They become Ruby symbols and
/// file names, so nothing else is allowed.
pub fn check_name(kind: &str, name: &str) -> Result<()> {
    let ok = name.len() <= 32
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        && !name.contains("__");
    if ok {
        Ok(())
    } else {
        Err(Error::new(
            ErrorCode::InvalidInput,
            format!(
                "invalid {kind} name `{name}`: use lowercase letters, digits and single underscores, starting with a letter (max 32)"
            ),
        ))
    }
}

pub fn check_bpm(bpm: f64) -> Result<()> {
    if bpm.is_finite() && (20.0..=400.0).contains(&bpm) {
        Ok(())
    } else {
        Err(Error::new(
            ErrorCode::InvalidInput,
            format!("bpm {bpm} must be between 20 and 400"),
        ))
    }
}

pub fn check_amp(amp: f64) -> Result<()> {
    if amp.is_finite() && (0.0..=2.0).contains(&amp) {
        Ok(())
    } else {
        Err(Error::new(
            ErrorCode::InvalidInput,
            format!("amp {amp} must be between 0 and 2 (1 = normal)"),
        ))
    }
}

/// Ruby symbol literal for a validated identifier-like name (synth, fx, note, scale).
fn sym(s: &str) -> Result<String> {
    let s = s.trim().trim_start_matches(':');
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        Ok(format!(":{s}"))
    } else {
        Err(Error::new(
            ErrorCode::InvalidInput,
            format!("`{s}` is not a valid Sonic Pi name"),
        ))
    }
}

/// Ruby float literal (always finite: inputs are validated).
fn num(v: f64) -> String {
    if v.fract() == 0.0 && v.abs() < 1e15 {
        format!("{v:.1}")
    } else {
        format!("{v}")
    }
}

impl Composition {
    pub fn new(name: &str, bpm: f64, root: &str, mode: &str, beats_per_bar: u32) -> Result<Self> {
        check_name("composition", name)?;
        check_bpm(bpm)?;
        sym(root)?;
        sym(mode)?;
        if !(1..=16).contains(&beats_per_bar) {
            return Err(Error::new(
                ErrorCode::InvalidInput,
                "beats_per_bar must be 1-16",
            ));
        }
        Ok(Self {
            name: name.to_string(),
            bpm,
            root: root.trim_start_matches(':').to_string(),
            mode: mode.trim_start_matches(':').to_string(),
            beats_per_bar,
            tracks: Vec::new(),
            sections: Vec::new(),
            section: None,
            revision: 0,
        })
    }

    pub fn track(&self, name: &str) -> Result<&Track> {
        self.tracks
            .iter()
            .find(|t| t.name == name)
            .ok_or_else(|| self.no_track(name))
    }

    pub fn track_mut(&mut self, name: &str) -> Result<&mut Track> {
        let err = self.no_track(name);
        self.tracks.iter_mut().find(|t| t.name == name).ok_or(err)
    }

    fn no_track(&self, name: &str) -> Error {
        let names: Vec<&str> = self.tracks.iter().map(|t| t.name.as_str()).collect();
        Error::new(
            ErrorCode::NotFound,
            format!("no track `{name}` in composition `{}`", self.name),
        )
        .with_hint(format!(
            "tracks: {}",
            if names.is_empty() {
                "(none)".into()
            } else {
                names.join(", ")
            }
        ))
    }

    fn loop_name(&self, track: &str) -> String {
        format!("{}__{track}", self.name)
    }

    /// The amp a track actually plays at, after mute, solo and the active section.
    pub fn effective_amp(&self, t: &Track) -> f64 {
        let any_solo = self.tracks.iter().any(|x| x.solo);
        let in_section = match &self.section {
            None => true,
            Some(s) => self
                .sections
                .iter()
                .find(|x| &x.name == s)
                .is_none_or(|x| x.tracks.contains(&t.name)),
        };
        if t.muted || (any_solo && !t.solo) || !in_section {
            0.0
        } else {
            t.amp
        }
    }

    /// `set` lines for tempo and key (time-state read by every loop).
    pub fn state_code(&self) -> Result<String> {
        let n = &self.name;
        Ok(format!(
            "set :{n}__bpm, {}\nset :{n}__root, {}\nset :{n}__mode, {}\n",
            num(self.bpm),
            sym(&self.root)?,
            sym(&self.mode)?
        ))
    }

    fn clock_code(&self) -> String {
        let n = &self.name;
        format!(
            "live_loop :{n}__clock do\n  use_bpm get(:{n}__bpm)\n  sleep {}\nend\n",
            self.beats_per_bar
        )
    }

    fn track_code(&self, t: &Track) -> Result<String> {
        let n = &self.name;
        let mut inner = t.body.trim_end().to_string();
        for fx in t.fx.iter().rev() {
            let mut opts = String::new();
            for (k, v) in &fx.opts {
                let key = sym(k)?;
                opts += &format!(", {}: {}", &key[1..], num(*v));
            }
            inner = format!("with_fx {}{opts} do\n{inner}\nend", sym(&fx.name)?);
        }
        let synth = match &t.synth {
            Some(s) => format!("  use_synth {}\n", sym(s)?),
            None => String::new(),
        };
        Ok(format!(
            "live_loop :{loop_name}, sync: :{n}__clock do\n  use_bpm get(:{n}__bpm)\n  root = get(:{n}__root)\n  mode = get(:{n}__mode)\n{synth}  with_fx :level, amp: {amp} do\n{inner}\n  end\nend\n",
            loop_name = self.loop_name(&t.name),
            amp = num(self.effective_amp(t)),
        ))
    }

    /// Every loop this composition defines, by loop name.
    pub fn loops(&self) -> Result<BTreeMap<String, String>> {
        let mut m = BTreeMap::new();
        m.insert(format!("{}__clock", self.name), self.clock_code());
        for t in &self.tracks {
            m.insert(self.loop_name(&t.name), self.track_code(t)?);
        }
        Ok(m)
    }

    /// Code that stops one of this composition's loops at its next iteration.
    pub fn stop_loop_code(loop_name: &str) -> String {
        format!("live_loop :{loop_name} do\n  stop\nend\n")
    }

    /// The whole piece as one Sonic Pi program (also handy for the user to paste into Sonic Pi).
    pub fn full_code(&self) -> Result<String> {
        let mut s = format!(
            "# {} (revision {}), generated by sonic-pi-mcp\n",
            self.name, self.revision
        );
        s += &self.state_code()?;
        for code in self.loops()?.values() {
            s += code;
        }
        Ok(s)
    }
}

/// What is currently playing in Sonic Pi for this composition.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Applied {
    pub state: String,
    pub loops: BTreeMap<String, String>,
}

impl Applied {
    pub fn of(c: &Composition) -> Result<Self> {
        Ok(Self {
            state: c.state_code()?,
            loops: c.loops()?,
        })
    }

    /// Minimal code that turns `self` (playing) into `next`. Empty when nothing changed.
    pub fn diff(&self, next: &Applied) -> (String, Vec<String>) {
        let mut code = String::new();
        let mut changed = Vec::new();
        if self.state != next.state {
            code += &next.state;
            changed.push("tempo/key".to_string());
        }
        for (name, c) in &next.loops {
            if self.loops.get(name) != Some(c) {
                code += c;
                changed.push(name.clone());
            }
        }
        for name in self.loops.keys().filter(|n| !next.loops.contains_key(*n)) {
            code += &Composition::stop_loop_code(name);
            changed.push(format!("{name} (stopped)"));
        }
        (code, changed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn comp() -> Composition {
        let mut c = Composition::new("song", 120.0, "a3", "minor", 4).unwrap();
        c.tracks.push(Track {
            name: "kick".into(),
            body: "sample :bd_haus\nsleep 1".into(),
            synth: None,
            fx: vec![],
            amp: 1.0,
            muted: false,
            solo: false,
        });
        c.tracks.push(Track {
            name: "lead".into(),
            body: "play scale(root, mode).choose\nsleep 0.5".into(),
            synth: Some("prophet".into()),
            fx: vec![Fx {
                name: "reverb".into(),
                opts: [("room".to_string(), 0.8)].into(),
            }],
            amp: 0.5,
            muted: false,
            solo: false,
        });
        c
    }

    #[test]
    fn names_are_strict() {
        for ok in ["kick", "lead_2", "a"] {
            assert!(check_name("t", ok).is_ok());
        }
        for bad in [
            "",
            "Kick",
            "2x",
            "a-b",
            "a__b",
            "a b",
            "a;system('x')",
            &"a".repeat(33),
        ] {
            assert!(check_name("t", bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn generates_namespaced_synced_loops() {
        let c = comp();
        let loops = c.loops().unwrap();
        assert_eq!(
            loops.keys().collect::<Vec<_>>(),
            ["song__clock", "song__kick", "song__lead"]
        );
        let lead = &loops["song__lead"];
        assert!(lead.starts_with(
            "live_loop :song__lead, sync: :song__clock do\n  use_bpm get(:song__bpm)"
        ));
        assert!(
            lead.contains("use_synth :prophet") && lead.contains("with_fx :reverb, room: 0.8 do")
        );
        assert!(lead.contains("with_fx :level, amp: 0.5 do"));
        assert!(
            c.state_code()
                .unwrap()
                .contains("set :song__bpm, 120.0\nset :song__root, :a3\nset :song__mode, :minor")
        );
    }

    #[test]
    fn mute_solo_and_sections_set_effective_amp() {
        let mut c = comp();
        c.tracks[1].solo = true;
        assert_eq!(c.effective_amp(&c.tracks[0]), 0.0);
        c.tracks[1].solo = false;
        c.tracks[0].muted = true;
        assert_eq!(c.effective_amp(&c.tracks[0]), 0.0);
        c.tracks[0].muted = false;
        c.sections.push(Section {
            name: "intro".into(),
            tracks: vec!["kick".into()],
        });
        c.section = Some("intro".into());
        assert_eq!(c.effective_amp(&c.tracks[0]), 1.0);
        assert_eq!(c.effective_amp(&c.tracks[1]), 0.0);
    }

    #[test]
    fn diff_sends_only_what_changed() {
        let c = comp();
        let playing = Applied::of(&c).unwrap();
        assert_eq!(playing.diff(&playing), (String::new(), vec![]));

        let mut c2 = c.clone();
        c2.tracks[1].body = "play 60\nsleep 1".into();
        let (code, changed) = playing.diff(&Applied::of(&c2).unwrap());
        assert_eq!(changed, ["song__lead"]);
        assert!(!code.contains("song__kick"));

        let mut c3 = c.clone();
        c3.bpm = 90.0;
        c3.tracks.remove(0);
        let (code, changed) = playing.diff(&Applied::of(&c3).unwrap());
        assert_eq!(changed, ["tempo/key", "song__kick (stopped)"]);
        assert!(
            code.contains("set :song__bpm, 90.0")
                && code.contains("live_loop :song__kick do\n  stop\nend")
        );
    }

    #[test]
    fn rejects_injection_through_names_and_opts() {
        let mut c = comp();
        c.tracks[1].synth = Some("x\nsystem 'id'".into());
        assert!(c.loops().is_err());
        let mut c = comp();
        c.tracks[1].fx[0]
            .opts
            .insert("room); system('id'".into(), 1.0);
        assert!(c.loops().is_err());
        assert!(Composition::new("song", 120.0, "a3; `id`", "minor", 4).is_err());
    }
}
