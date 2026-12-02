//! Signal measurements of a WAV file. These are numbers about the signal (levels, clipping,
//! silence, spectrum, onsets, an estimated tempo and pitch), NOT judgements of musical quality.

use std::path::Path;

use serde::Serialize;

use crate::error::{Error, ErrorCode, Result};

/// Longest audio analysed (mono f32: 180 s at 48 kHz is ~35 MB).
pub const MAX_SECONDS: f64 = 180.0;
const SILENCE_DBFS: f64 = -60.0;
const CLIP: f32 = 0.999;

#[derive(Debug, Clone, Serialize)]
pub struct Band {
    pub name: &'static str,
    pub hz: (f64, f64),
    /// Share of total spectral energy, 0-1.
    pub energy_share: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Analysis {
    pub duration_s: f64,
    pub sample_rate: u32,
    pub channels: u16,
    pub analysed_s: f64,
    pub peak_dbfs: f64,
    pub rms_dbfs: f64,
    /// Peak minus RMS: low values (< ~6 dB) suggest heavy compression or a constant drone.
    pub crest_factor_db: f64,
    pub clipped_samples: u64,
    pub clipping_ratio: f64,
    /// Share of 50 ms windows quieter than -60 dBFS.
    pub silence_ratio: f64,
    pub leading_silence_s: f64,
    pub trailing_silence_s: f64,
    /// RMS per second, dBFS (first 120 s).
    pub loudness_per_second_dbfs: Vec<f64>,
    pub spectrum_bands: Vec<Band>,
    /// Brightness: energy-weighted mean frequency.
    pub spectral_centroid_hz: f64,
    pub onset_count: usize,
    pub onsets_per_second: f64,
    /// First onsets (seconds), at most 64.
    pub onset_times_s: Vec<f64>,
    /// Tempo estimated from onset periodicity, 60-180 BPM. `None` if no clear periodicity.
    pub tempo_bpm: Option<f64>,
    /// 0-1, how dominant the tempo peak is.
    pub tempo_confidence: f64,
    /// Dominant pitch of the loudest moment, if it is clearly pitched.
    pub pitch_hz: Option<f64>,
    pub pitch_note: Option<String>,
    pub pitch_confidence: f64,
    pub notes: Vec<String>,
    pub limitations: &'static [&'static str],
}

const LIMITATIONS: &[&str] = &[
    "These are signal measurements, not a judgement of musical quality or taste; ask the listener.",
    "Tempo is estimated from onset periodicity and can report half/double the true tempo.",
    "Pitch is the single dominant pitch of the loudest 85 ms; chords and mixes have no single pitch.",
    "The recording is the whole Sonic Pi mix; individual tracks are not separated.",
];

fn db(x: f64) -> f64 {
    if x <= 1e-10 { -200.0 } else { 20.0 * x.log10() }
}

fn round(x: f64, places: i32) -> f64 {
    let m = 10f64.powi(places);
    (x * m).round() / m
}

/// Read a WAV file and mix it down to mono f32 (bounded to MAX_SECONDS).
pub fn read_mono(path: &Path) -> Result<(Vec<f32>, u32, u16, f64)> {
    let bad = |e: String| {
        Error::new(
            ErrorCode::InvalidInput,
            format!("cannot read WAV {}: {e}", path.display()),
        )
    };
    let reader = hound::WavReader::open(path).map_err(|e| bad(e.to_string()))?;
    let spec = reader.spec();
    if spec.channels == 0 || spec.sample_rate == 0 {
        return Err(bad("invalid header".into()));
    }
    let ch = usize::from(spec.channels);
    let total_frames = reader.duration() as f64;
    let duration = total_frames / f64::from(spec.sample_rate);
    let max_samples = (MAX_SECONDS * f64::from(spec.sample_rate)) as usize * ch;
    let samples: Vec<f32> = match spec.sample_format {
        hound::SampleFormat::Float => reader
            .into_samples::<f32>()
            .take(max_samples)
            .collect::<std::result::Result<_, _>>(),
        hound::SampleFormat::Int => {
            let scale = 1.0 / (1i64 << (spec.bits_per_sample.clamp(1, 32) - 1)) as f32;
            reader
                .into_samples::<i32>()
                .take(max_samples)
                .map(|s| s.map(|v| v as f32 * scale))
                .collect::<std::result::Result<_, _>>()
        }
    }
    .map_err(|e| bad(e.to_string()))?;
    let mono: Vec<f32> = samples
        .chunks(ch)
        .map(|f| f.iter().sum::<f32>() / ch as f32)
        .collect();
    // Clipping is judged per channel sample, so keep the raw peak separately.
    Ok((mono, spec.sample_rate, spec.channels, duration))
}

/// In-place iterative radix-2 FFT; `re.len()` must be a power of two.
fn fft(re: &mut [f64], im: &mut [f64]) {
    let n = re.len();
    let mut j = 0;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j |= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut len = 2;
    while len <= n {
        let ang = -2.0 * std::f64::consts::PI / len as f64;
        for start in (0..n).step_by(len) {
            for k in 0..len / 2 {
                let (s, c) = (ang * k as f64).sin_cos();
                let (a, b) = (start + k, start + k + len / 2);
                let (tr, ti) = (re[b] * c - im[b] * s, re[b] * s + im[b] * c);
                re[b] = re[a] - tr;
                im[b] = im[a] - ti;
                re[a] += tr;
                im[a] += ti;
            }
        }
        len <<= 1;
    }
}

/// Magnitude spectrum of a Hann-windowed frame (first n/2 bins).
fn spectrum(frame: &[f32]) -> Vec<f64> {
    let n = frame.len();
    let mut re: Vec<f64> = frame
        .iter()
        .enumerate()
        .map(|(i, &x)| {
            f64::from(x) * (0.5 - 0.5 * (2.0 * std::f64::consts::PI * i as f64 / n as f64).cos())
        })
        .collect();
    let mut im = vec![0.0; n];
    fft(&mut re, &mut im);
    re.iter()
        .zip(&im)
        .take(n / 2)
        .map(|(r, i)| (r * r + i * i).sqrt())
        .collect()
}

const NOTE_NAMES: [&str; 12] = [
    "C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B",
];

pub fn note_name(hz: f64) -> String {
    let midi = (69.0 + 12.0 * (hz / 440.0).log2()).round() as i64;
    format!(
        "{}{} (MIDI {midi})",
        NOTE_NAMES[midi.rem_euclid(12) as usize],
        midi.div_euclid(12) - 1
    )
}

/// Normalised autocorrelation pitch estimate on one frame. Returns (hz, clarity 0-1).
fn pitch(frame: &[f32], sr: f64) -> Option<(f64, f64)> {
    let min_lag = (sr / 1500.0) as usize;
    let max_lag = ((sr / 40.0) as usize).min(frame.len() / 2);
    let energy: f64 = frame.iter().map(|&x| f64::from(x).powi(2)).sum();
    if energy < 1e-6 || min_lag >= max_lag {
        return None;
    }
    let ac = |lag: usize| -> f64 {
        let n = frame.len() - lag;
        let num: f64 = (0..n)
            .map(|i| f64::from(frame[i]) * f64::from(frame[i + lag]))
            .sum();
        let e1: f64 = frame[..n].iter().map(|&x| f64::from(x).powi(2)).sum();
        let e2: f64 = frame[lag..].iter().map(|&x| f64::from(x).powi(2)).sum();
        num / (e1 * e2).sqrt().max(1e-12)
    };
    let vals: Vec<f64> = (min_lag..=max_lag).map(ac).collect();
    let best = vals.iter().cloned().fold(f64::MIN, f64::max);
    // First lag reaching 90% of the best peak avoids octave errors (picking 2x period).
    let idx = vals.iter().enumerate().skip(1).find(|(i, v)| {
        **v >= 0.9 * best && **v >= vals[*i - 1] && vals.get(*i + 1).is_none_or(|n| **v >= *n)
    })?;
    let lag = (min_lag + idx.0) as f64;
    Some((sr / lag, best.clamp(0.0, 1.0)))
}

pub fn analyse_samples(x: &[f32], sr: u32, channels: u16, duration_s: f64) -> Analysis {
    let srf = f64::from(sr);
    let analysed = x.len() as f64 / srf;
    let peak = x.iter().fold(0f32, |m, &v| m.max(v.abs()));
    let rms = (x.iter().map(|&v| f64::from(v).powi(2)).sum::<f64>() / x.len().max(1) as f64).sqrt();
    let clipped = x.iter().filter(|v| v.abs() >= CLIP).count() as u64;

    // 50 ms windows for silence.
    let w = ((srf * 0.05) as usize).max(1);
    let wins: Vec<f64> = x
        .chunks(w)
        .map(|c| db((c.iter().map(|&v| f64::from(v).powi(2)).sum::<f64>() / c.len() as f64).sqrt()))
        .collect();
    let silent = |d: &f64| *d < SILENCE_DBFS;
    let silence_ratio = wins.iter().filter(|d| silent(d)).count() as f64 / wins.len().max(1) as f64;
    let lead = wins.iter().take_while(|d| silent(d)).count() as f64 * 0.05;
    let trail = wins.iter().rev().take_while(|d| silent(d)).count() as f64 * 0.05;

    let per_second: Vec<f64> = x
        .chunks(sr as usize)
        .take(120)
        .map(|c| {
            round(
                db((c.iter().map(|&v| f64::from(v).powi(2)).sum::<f64>() / c.len() as f64).sqrt()),
                1,
            )
        })
        .collect();

    // Spectrum: average magnitude^2 over up to 200 frames of 4096.
    const N: usize = 4096;
    let bands_def: [(&str, f64, f64); 7] = [
        ("sub", 20.0, 60.0),
        ("bass", 60.0, 250.0),
        ("low_mid", 250.0, 500.0),
        ("mid", 500.0, 2000.0),
        ("high_mid", 2000.0, 4000.0),
        ("presence", 4000.0, 6000.0),
        ("brilliance", 6000.0, 20000.0),
    ];
    let mut power = vec![0.0f64; N / 2];
    let frames: Vec<&[f32]> = x.as_chunks::<N>().0.iter().map(|c| c.as_slice()).collect();
    let step = (frames.len() / 200).max(1);
    for f in frames.iter().step_by(step) {
        for (p, m) in power.iter_mut().zip(spectrum(f)) {
            *p += m * m;
        }
    }
    let bin_hz = srf / N as f64;
    let total: f64 = power.iter().skip(1).sum::<f64>().max(1e-12);
    let spectrum_bands = bands_def
        .iter()
        .map(|&(name, lo, hi)| {
            let e: f64 = power
                .iter()
                .enumerate()
                .filter(|(i, _)| (*i as f64 * bin_hz) >= lo && (*i as f64 * bin_hz) < hi)
                .map(|(_, p)| p)
                .sum();
            Band {
                name,
                hz: (lo, hi),
                energy_share: round(e / total, 3),
            }
        })
        .collect();
    let centroid = power
        .iter()
        .enumerate()
        .map(|(i, p)| i as f64 * bin_hz * p)
        .sum::<f64>()
        / total;

    // Onsets: positive spectral flux on 1024-sample hops, adaptive threshold.
    const H: usize = 1024;
    let mut flux = Vec::new();
    let mut prev: Option<Vec<f64>> = None;
    for f in x.as_chunks::<H>().0 {
        let s = spectrum(f);
        let v = prev.as_ref().map_or(0.0, |p| {
            s.iter().zip(p).map(|(a, b)| (a - b).max(0.0)).sum()
        });
        flux.push(v);
        prev = Some(s);
    }
    let hop_s = H as f64 / srf;
    let mut onsets = Vec::new();
    let mut last = f64::MIN;
    for i in 1..flux.len().saturating_sub(1) {
        let lo = i.saturating_sub(16);
        let hi = (i + 16).min(flux.len());
        let local = &flux[lo..hi];
        let mean = local.iter().sum::<f64>() / local.len() as f64;
        let t = i as f64 * hop_s;
        if flux[i] > flux[i - 1]
            && flux[i] >= flux[i + 1]
            && flux[i] > 1.5 * mean + 1e-3
            && t - last > 0.05
        {
            onsets.push(t);
            last = t;
        }
    }

    // Tempo: autocorrelation of the onset-strength envelope over 60-180 BPM lags.
    let (tempo_bpm, tempo_confidence) = {
        let env: Vec<f64> = {
            let m = flux.iter().sum::<f64>() / flux.len().max(1) as f64;
            flux.iter().map(|v| v - m).collect()
        };
        let lag_for = |bpm: f64| (60.0 / bpm / hop_s).round() as usize;
        let (lo, hi) = (lag_for(180.0).max(1), lag_for(60.0));
        let ac0: f64 = env.iter().map(|v| v * v).sum::<f64>().max(1e-12);
        let mut best = (0usize, 0.0f64);
        let mut sum = 0.0;
        let mut count = 0.0;
        for lag in lo..=hi.min(env.len().saturating_sub(1)) {
            let r: f64 = env.iter().zip(&env[lag..]).map(|(a, b)| a * b).sum::<f64>() / ac0;
            sum += r.max(0.0);
            count += 1.0;
            if r > best.1 {
                best = (lag, r);
            }
        }
        let mean = if count > 0.0 { sum / count } else { 0.0 };
        if best.0 == 0 || best.1 < 0.1 || onsets.len() < 4 {
            (None, 0.0)
        } else {
            let conf = ((best.1 - mean) / best.1.max(1e-9)).clamp(0.0, 1.0);
            (
                Some(round(60.0 / (best.0 as f64 * hop_s), 1)),
                round(conf, 2),
            )
        }
    };

    // Pitch of the loudest 4096-sample frame.
    let loudest = x.as_chunks::<N>().0.iter().max_by(|a, b| {
        let e = |f: &[f32]| f.iter().map(|&v| f64::from(v).powi(2)).sum::<f64>();
        e(a.as_slice()).total_cmp(&e(b.as_slice()))
    });
    let (pitch_hz, pitch_note, pitch_confidence) = match loudest.and_then(|f| pitch(f, srf)) {
        Some((hz, c)) if c > 0.8 => (Some(round(hz, 1)), Some(note_name(hz)), round(c, 2)),
        Some((_, c)) => (None, None, round(c, 2)),
        None => (None, None, 0.0),
    };

    let mut notes = Vec::new();
    if peak < 1e-4 {
        notes.push("the recording is silent: is anything playing, and is the audio engine ready (sonic_pi_status)?".into());
    }
    if clipped > 0 {
        notes.push(format!("{clipped} clipped samples: lower amp values"));
    } else if db(f64::from(peak)) > -1.0 {
        notes.push("peaks within 1 dB of full scale: little headroom".into());
    }
    if peak > 1e-4 && db(rms) < -35.0 {
        notes.push("very quiet overall (RMS below -35 dBFS)".into());
    }

    Analysis {
        duration_s: round(duration_s, 3),
        sample_rate: sr,
        channels,
        analysed_s: round(analysed, 3),
        peak_dbfs: round(db(f64::from(peak)), 2),
        rms_dbfs: round(db(rms), 2),
        crest_factor_db: round(db(f64::from(peak)) - db(rms), 2),
        clipped_samples: clipped,
        clipping_ratio: clipped as f64 / x.len().max(1) as f64,
        silence_ratio: round(silence_ratio, 3),
        leading_silence_s: round(lead, 2),
        trailing_silence_s: round(trail, 2),
        loudness_per_second_dbfs: per_second,
        spectrum_bands,
        spectral_centroid_hz: round(centroid, 1),
        onset_count: onsets.len(),
        onsets_per_second: round(onsets.len() as f64 / analysed.max(1e-9), 2),
        onset_times_s: onsets.iter().take(64).map(|t| round(*t, 3)).collect(),
        tempo_bpm,
        tempo_confidence,
        pitch_hz,
        pitch_note,
        pitch_confidence,
        notes,
        limitations: LIMITATIONS,
    }
}

pub fn analyse_file(path: &Path) -> Result<Analysis> {
    let (x, sr, ch, dur) = read_mono(path)?;
    if x.is_empty() {
        return Err(Error::new(
            ErrorCode::InvalidInput,
            format!("{} contains no audio", path.display()),
        ));
    }
    Ok(analyse_samples(&x, sr, ch, dur))
}

#[cfg(test)]
pub(crate) fn write_wav(path: &Path, sr: u32, samples: &[f32]) {
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: sr,
        bits_per_sample: 24,
        sample_format: hound::SampleFormat::Int,
    };
    let mut w = hound::WavWriter::create(path, spec).unwrap();
    for &s in samples {
        let v = (s.clamp(-1.0, 1.0) * 8_388_607.0) as i32;
        w.write_sample(v).unwrap();
        w.write_sample(v).unwrap();
    }
    w.finalize().unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    const SR: u32 = 48_000;

    fn sine(hz: f64, secs: f64, amp: f32) -> Vec<f32> {
        (0..(secs * f64::from(SR)) as usize)
            .map(|i| {
                amp * (2.0 * std::f64::consts::PI * hz * i as f64 / f64::from(SR)).sin() as f32
            })
            .collect()
    }

    #[test]
    fn sine_wave_levels_pitch_and_spectrum() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.wav");
        write_wav(&p, SR, &sine(220.0, 2.0, 0.5));
        let a = analyse_file(&p).unwrap();
        assert!((a.peak_dbfs - -6.02).abs() < 0.1, "{}", a.peak_dbfs);
        assert!((a.rms_dbfs - -9.03).abs() < 0.1, "{}", a.rms_dbfs);
        assert_eq!(a.clipped_samples, 0);
        assert!(
            (a.pitch_hz.unwrap() - 220.0).abs() < 3.0,
            "{:?}",
            a.pitch_hz
        );
        assert!(a.pitch_note.unwrap().starts_with("A3"));
        let bass = a.spectrum_bands.iter().find(|b| b.name == "bass").unwrap();
        assert!(bass.energy_share > 0.9);
        assert_eq!(a.channels, 2);
        assert!((a.duration_s - 2.0).abs() < 0.01);
    }

    #[test]
    fn click_track_tempo_and_onsets() {
        // Clicks every 0.5 s = 120 BPM, 8 seconds.
        let mut x = vec![0.0f32; (8.0 * f64::from(SR)) as usize];
        for k in 0..16 {
            let start = k * (SR as usize / 2);
            for (i, s) in x[start..start + 2400].iter_mut().enumerate() {
                *s = 0.8 * (-(i as f32) / 300.0).exp() * if i % 2 == 0 { 1.0 } else { -1.0 };
            }
        }
        let a = analyse_samples(&x, SR, 1, 8.0);
        assert!(
            (14..=17).contains(&a.onset_count),
            "onsets {}",
            a.onset_count
        );
        let bpm = a.tempo_bpm.expect("tempo");
        assert!(
            (bpm - 120.0).abs() < 4.0 || (bpm - 60.0).abs() < 2.0,
            "bpm {bpm}"
        );
        assert!(a.silence_ratio > 0.3);
    }

    #[test]
    fn silence_and_clipping_are_reported() {
        let mut x = vec![0.0f32; SR as usize];
        x.extend(sine(440.0, 1.0, 1.5)); // overdriven: clipped once quantised
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("c.wav");
        write_wav(&p, SR, &x);
        let a = analyse_file(&p).unwrap();
        assert!(a.clipped_samples > 1000);
        assert!(a.notes.iter().any(|n| n.contains("clipped")));
        assert!(
            (a.leading_silence_s - 1.0).abs() < 0.06,
            "{}",
            a.leading_silence_s
        );
        let silent = analyse_samples(&vec![0.0; SR as usize], SR, 1, 1.0);
        assert!(silent.notes[0].contains("silent"));
        assert_eq!(silent.pitch_hz, None);
    }

    #[test]
    fn rejects_non_wav() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x.wav");
        std::fs::write(&p, b"not a wav").unwrap();
        assert_eq!(analyse_file(&p).unwrap_err().code, ErrorCode::InvalidInput);
    }
}
