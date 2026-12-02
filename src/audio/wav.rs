//! WAV header inspection and repair.
//!
//! While SuperSonic records, the header holds placeholder sizes (`RIFF` length 8, `data`
//! length 0) and PCM is appended continuously; the real sizes are written on stop
//! (runtime-verified). If recording is interrupted (crash, power loss, Sonic Pi restart) the
//! audio is on disk but strict readers see zero samples. `repair` rewrites the sizes from the
//! file length.

use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

use serde::Serialize;

use crate::error::{Error, ErrorCode, Result};

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct WavFormat {
    pub sample_rate: u32,
    pub channels: u16,
    pub bits_per_sample: u16,
}

impl WavFormat {
    pub fn bytes_per_second(&self) -> u64 {
        u64::from(self.sample_rate) * u64::from(self.channels) * u64::from(self.bits_per_sample / 8)
    }

    fn block_align(&self) -> u64 {
        (u64::from(self.channels) * u64::from(self.bits_per_sample / 8)).max(1)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Header {
    pub format: WavFormat,
    /// Byte offset of the first sample.
    pub data_offset: u64,
    /// Size the header claims (0 while recording / after an interruption).
    pub declared_data_len: u32,
    pub file_len: u64,
}

impl Header {
    /// Audio bytes actually on disk (whole frames).
    pub fn data_on_disk(&self) -> u64 {
        let raw = self.file_len.saturating_sub(self.data_offset);
        raw - raw % self.format.block_align()
    }

    pub fn seconds_on_disk(&self) -> f64 {
        self.data_on_disk() as f64 / self.format.bytes_per_second().max(1) as f64
    }

    /// True when the header does not describe the data on disk.
    pub fn needs_repair(&self) -> bool {
        u64::from(self.declared_data_len) != self.data_on_disk()
    }
}

fn bad(path: &Path, why: impl std::fmt::Display) -> Error {
    Error::new(
        ErrorCode::InvalidInput,
        format!("{} is not a readable WAV file: {why}", path.display()),
    )
}

pub fn read_header(path: &Path) -> Result<Header> {
    let mut f = std::fs::File::open(path).map_err(|e| bad(path, e))?;
    let file_len = f.metadata().map_err(|e| bad(path, e))?.len();
    let mut buf = vec![0u8; 4096.min(file_len as usize)];
    f.read_exact(&mut buf).map_err(|e| bad(path, e))?;
    if buf.len() < 12 || &buf[0..4] != b"RIFF" || &buf[8..12] != b"WAVE" {
        return Err(bad(path, "missing RIFF/WAVE header"));
    }
    let u16_at = |i: usize| buf.get(i..i + 2).map(|b| u16::from_le_bytes([b[0], b[1]]));
    let u32_at = |i: usize| {
        buf.get(i..i + 4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    };
    let mut format = None;
    let mut i = 12;
    while i + 8 <= buf.len() {
        let id = &buf[i..i + 4];
        let len = u32_at(i + 4).unwrap_or(0) as usize;
        if id == b"fmt " {
            format = Some(WavFormat {
                channels: u16_at(i + 10).ok_or_else(|| bad(path, "short fmt"))?,
                sample_rate: u32_at(i + 12).ok_or_else(|| bad(path, "short fmt"))?,
                bits_per_sample: u16_at(i + 22).ok_or_else(|| bad(path, "short fmt"))?,
            });
        } else if id == b"data" {
            let format = format.ok_or_else(|| bad(path, "data chunk before fmt"))?;
            if format.channels == 0 || format.sample_rate == 0 || format.bits_per_sample < 8 {
                return Err(bad(path, "invalid format"));
            }
            return Ok(Header {
                format,
                data_offset: (i + 8) as u64,
                declared_data_len: len as u32,
                file_len,
            });
        }
        // Chunks are word-aligned.
        i = i.saturating_add(8).saturating_add(len + len % 2);
    }
    Err(bad(path, "no data chunk in the first 4 KB"))
}

/// Rewrite RIFF and data sizes to match the audio on disk (trimming a partial last frame).
/// Returns the repaired header. Refuses files past the 4 GiB RIFF limit.
pub fn repair(path: &Path) -> Result<Header> {
    let h = read_header(path)?;
    let data = h.data_on_disk();
    let riff = h.data_offset - 8 + data;
    let (Ok(data32), Ok(riff32)) = (u32::try_from(data), u32::try_from(riff)) else {
        return Err(bad(path, "larger than the 4 GiB WAV limit"));
    };
    let mut f = OpenOptions::new()
        .write(true)
        .open(path)
        .map_err(|e| bad(path, e))?;
    f.set_len(h.data_offset + data).map_err(|e| bad(path, e))?;
    f.seek(SeekFrom::Start(4)).map_err(|e| bad(path, e))?;
    f.write_all(&riff32.to_le_bytes())
        .map_err(|e| bad(path, e))?;
    f.seek(SeekFrom::Start(h.data_offset - 4))
        .map_err(|e| bad(path, e))?;
    f.write_all(&data32.to_le_bytes())
        .map_err(|e| bad(path, e))?;
    f.sync_all().map_err(|e| bad(path, e))?;
    read_header(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What SuperSonic leaves on disk mid-recording: placeholder sizes, then PCM.
    pub(crate) fn placeholder_wav(path: &Path, frames: usize, extra_bytes: usize) {
        let mut b = Vec::new();
        b.extend_from_slice(b"RIFF");
        b.extend_from_slice(&8u32.to_le_bytes());
        b.extend_from_slice(b"WAVEfmt ");
        b.extend_from_slice(&16u32.to_le_bytes());
        b.extend_from_slice(&1u16.to_le_bytes()); // PCM
        b.extend_from_slice(&2u16.to_le_bytes());
        b.extend_from_slice(&48_000u32.to_le_bytes());
        b.extend_from_slice(&(48_000u32 * 6).to_le_bytes());
        b.extend_from_slice(&6u16.to_le_bytes());
        b.extend_from_slice(&24u16.to_le_bytes());
        b.extend_from_slice(b"data");
        b.extend_from_slice(&0u32.to_le_bytes());
        for i in 0..frames * 2 {
            let v = (((i as f64) * 0.01).sin() * 4_000_000.0) as i32;
            b.extend_from_slice(&v.to_le_bytes()[..3]);
        }
        b.extend(std::iter::repeat_n(0u8, extra_bytes));
        std::fs::write(path, b).unwrap();
    }

    #[test]
    fn interrupted_recording_is_detected_and_repaired() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x.wav");
        placeholder_wav(&p, 48_000, 4); // 1 s + a partial frame
        let h = read_header(&p).unwrap();
        assert_eq!(
            h.format,
            WavFormat {
                sample_rate: 48_000,
                channels: 2,
                bits_per_sample: 24
            }
        );
        assert_eq!(h.data_offset, 44);
        assert!(h.needs_repair());
        assert!((h.seconds_on_disk() - 1.0).abs() < 1e-9);
        assert_eq!(
            hound::WavReader::open(&p)
                .map(|r| r.duration())
                .unwrap_or(0),
            0,
            "strict readers see nothing"
        );

        let fixed = repair(&p).unwrap();
        assert!(!fixed.needs_repair());
        let r = hound::WavReader::open(&p).unwrap();
        assert_eq!(r.duration(), 48_000);
        assert_eq!(r.spec().bits_per_sample, 24);
    }

    #[test]
    fn rejects_non_wav() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x.wav");
        std::fs::write(&p, b"hello").unwrap();
        assert!(read_header(&p).is_err());
        assert!(repair(&p).is_err());
    }
}
