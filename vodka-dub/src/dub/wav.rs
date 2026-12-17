//! WAVE files: the dump writes 16-bit PCM, the pack reads 8/16/24/32-bit
//! integer or 32-bit float PCM, any rate, any channel count.

use std::path::Path;

/// Interleaved samples in -1..1.
#[derive(Clone, Debug, PartialEq)]
pub struct Audio {
    pub rate: u32,
    pub channels: usize,
    pub samples: Vec<f32>,
}

impl Audio {
    pub fn frames(&self) -> usize {
        self.samples.len() / self.channels.max(1)
    }
}

const PCM: u16 = 1;
const FLOAT: u16 = 3;
const EXTENSIBLE: u16 = 0xFFFE;

fn u16le(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

fn u32le(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

pub fn parse(bytes: &[u8]) -> Result<Audio, String> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err("not a RIFF/WAVE file".into());
    }
    let mut format = None;
    let mut data = None;
    let mut at = 12usize;
    while at + 8 <= bytes.len() {
        let id = &bytes[at..at + 4];
        let size = u32le(bytes, at + 4) as usize;
        let start = at + 8;
        let end = start.saturating_add(size).min(bytes.len());
        let body = &bytes[start..end];
        if id == b"fmt " {
            if body.len() < 16 {
                return Err("short fmt chunk".into());
            }
            let mut tag = u16le(body, 0);
            if tag == EXTENSIBLE && body.len() >= 26 {
                tag = u16le(body, 24);
            }
            format = Some((tag, u16le(body, 2) as usize, u32le(body, 4), u16le(body, 14)));
        } else if id == b"data" {
            data = Some(body);
        }
        at = start.saturating_add(size).saturating_add(size & 1);
    }
    let (tag, channels, rate, bits) = format.ok_or("no fmt chunk")?;
    let data = data.ok_or("no data chunk")?;
    if channels == 0 || rate == 0 {
        return Err("no channels or no rate".into());
    }
    let samples: Vec<f32> = match (tag, bits) {
        (PCM, 8) => data.iter().map(|&b| (f32::from(b) - 128.0) / 128.0).collect(),
        (PCM, 16) => data.as_chunks::<2>().0.iter().map(|s| f32::from(i16::from_le_bytes(*s)) / 32768.0).collect(),
        (PCM, 24) => data
            .as_chunks::<3>()
            .0
            .iter()
            .map(|s| (i32::from_le_bytes([0, s[0], s[1], s[2]]) >> 8) as f32 / 8_388_608.0)
            .collect(),
        (PCM, 32) => data
            .as_chunks::<4>()
            .0
            .iter()
            .map(|s| i32::from_le_bytes(*s) as f32 / 2_147_483_648.0)
            .collect(),
        (FLOAT, 32) => data
            .as_chunks::<4>()
            .0
            .iter()
            .map(|s| f32::from_le_bytes(*s))
            .map(|s| if s.is_finite() { s.clamp(-1.0, 1.0) } else { 0.0 })
            .collect(),
        _ => return Err(format!("unsupported WAVE format {tag} with {bits} bits")),
    };
    let whole = samples.len() / channels * channels;
    let mut samples = samples;
    samples.truncate(whole);
    Ok(Audio { rate, channels, samples })
}

/// A 16-bit PCM WAVE file.
pub fn encode_pcm16(audio: &Audio) -> Vec<u8> {
    let channels = audio.channels.max(1) as u16;
    let data_len = (audio.samples.len() * 2) as u32;
    let mut out = Vec::with_capacity(44 + data_len as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&PCM.to_le_bytes());
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&audio.rate.to_le_bytes());
    out.extend_from_slice(&(audio.rate * u32::from(channels) * 2).to_le_bytes());
    out.extend_from_slice(&(channels * 2).to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for &s in &audio.samples {
        out.extend_from_slice(&to_i16(s).to_le_bytes());
    }
    out
}

pub fn to_i16(sample: f32) -> i16 {
    (sample.clamp(-1.0, 1.0) * 32767.0).round() as i16
}

pub fn read(path: &Path) -> Result<Audio, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    parse(&bytes).map_err(|e| format!("{}: {e}", path.display()))
}

/// Writes through a temporary file, so a reader never sees half a file.
pub fn write(path: &Path, audio: &Audio) -> std::io::Result<()> {
    let partial = path.with_extension("wav.partial");
    std::fs::write(&partial, encode_pcm16(audio))?;
    std::fs::rename(&partial, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pcm16_round_trip() {
        let audio = Audio { rate: 48_000, channels: 2, samples: vec![0.0, 0.5, -0.5, 0.25] };
        let back = parse(&encode_pcm16(&audio)).unwrap();
        assert_eq!(back.rate, 48_000);
        assert_eq!(back.channels, 2);
        assert_eq!(back.frames(), 2);
        for (a, b) in audio.samples.iter().zip(&back.samples) {
            assert!((a - b).abs() < 1e-3);
        }
    }

    #[test]
    fn float_and_odd_chunks() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"RIFF\0\0\0\0WAVE");
        // An odd-sized chunk before fmt, with its pad byte.
        bytes.extend_from_slice(b"LIST\x03\0\0\0abc\0");
        bytes.extend_from_slice(b"fmt \x10\0\0\0");
        bytes.extend_from_slice(&FLOAT.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&24_000u32.to_le_bytes());
        bytes.extend_from_slice(&96_000u32.to_le_bytes());
        bytes.extend_from_slice(&4u16.to_le_bytes());
        bytes.extend_from_slice(&32u16.to_le_bytes());
        bytes.extend_from_slice(b"data\x08\0\0\0");
        bytes.extend_from_slice(&0.75f32.to_le_bytes());
        bytes.extend_from_slice(&(-2.0f32).to_le_bytes());
        let audio = parse(&bytes).unwrap();
        assert_eq!((audio.rate, audio.channels), (24_000, 1));
        assert_eq!(audio.samples, vec![0.75, -1.0]);
    }

    #[test]
    fn rejects_other_files() {
        assert!(parse(b"OggS").is_err());
    }
}
