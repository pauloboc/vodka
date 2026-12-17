//! Phase 3: bringing a Portuguese file to its English line's format, the
//! channel count and the rate the game's voice decodes at.

use super::wav::Audio;

/// Interleaved samples at `rate` with `channels`.
pub fn convert(audio: &Audio, rate: u32, channels: usize) -> Vec<f32> {
    let mixed = remix(&audio.samples, audio.channels, channels);
    if audio.rate == rate {
        mixed
    } else {
        resample(&mixed, channels, audio.rate, rate)
    }
}

/// Mono is copied to every channel; to mono, channels are averaged;
/// otherwise the first channels are kept.
pub fn remix(samples: &[f32], from: usize, to: usize) -> Vec<f32> {
    if from == to || from == 0 || to == 0 {
        return samples.to_vec();
    }
    let frames = samples.len() / from;
    let mut out = Vec::with_capacity(frames * to);
    for frame in samples.chunks_exact(from) {
        if to == 1 {
            out.push(frame.iter().sum::<f32>() / from as f32);
        } else {
            for c in 0..to {
                out.push(frame[c.min(from - 1)]);
            }
        }
    }
    out
}

/// Catmull-Rom interpolation. Going down by more than half, each output
/// sample first averages the input it spans, against aliasing.
pub fn resample(samples: &[f32], channels: usize, from: u32, to: u32) -> Vec<f32> {
    let channels = channels.max(1);
    let frames = samples.len() / channels;
    if frames == 0 || from == 0 || to == 0 {
        return Vec::new();
    }
    let step = f64::from(from) / f64::from(to);
    let smoothed;
    let source = if step > 1.5 {
        smoothed = box_filter(samples, channels, step.round() as usize);
        &smoothed[..]
    } else {
        samples
    };
    let out_frames = ((frames as u64 * u64::from(to) + u64::from(from) / 2) / u64::from(from)) as usize;
    let at = |i: isize, c: usize| source[(i.clamp(0, frames as isize - 1) as usize) * channels + c];
    let mut out = Vec::with_capacity(out_frames * channels);
    for o in 0..out_frames {
        let x = o as f64 * step;
        let i = x.floor() as isize;
        let t = (x - i as f64) as f32;
        for c in 0..channels {
            let (p0, p1, p2, p3) = (at(i - 1, c), at(i, c), at(i + 1, c), at(i + 2, c));
            let y = p1
                + 0.5 * t * (p2 - p0 + t * (2.0 * p0 - 5.0 * p1 + 4.0 * p2 - p3 + t * (3.0 * (p1 - p2) + p3 - p0)));
            out.push(y.clamp(-1.0, 1.0));
        }
    }
    out
}

fn box_filter(samples: &[f32], channels: usize, width: usize) -> Vec<f32> {
    let frames = samples.len() / channels;
    let width = width.max(1);
    let mut out = vec![0.0; frames * channels];
    for c in 0..channels {
        let mut sum = 0.0f32;
        for f in 0..frames {
            sum += samples[f * channels + c];
            if f >= width {
                sum -= samples[(f - width) * channels + c];
            }
            out[f * channels + c] = sum / width.min(f + 1) as f32;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remixes() {
        assert_eq!(remix(&[0.2, 0.4], 1, 2), vec![0.2, 0.2, 0.4, 0.4]);
        let mono = remix(&[0.2, 0.4, 1.0, 0.0], 2, 1);
        assert_eq!(mono.len(), 2);
        assert!((mono[0] - 0.3).abs() < 1e-6 && (mono[1] - 0.5).abs() < 1e-6);
    }

    #[test]
    fn rates() {
        let one_second: Vec<f32> = (0..44_100).map(|i| ((i as f32) * 0.01).sin() * 0.5).collect();
        let out = resample(&one_second, 1, 44_100, 48_000);
        assert_eq!(out.len(), 48_000);
        let down = resample(&one_second, 1, 48_000, 24_000);
        assert_eq!(down.len(), 22_050);
        // A constant stays constant.
        let flat = resample(&[0.25; 100], 1, 32_000, 48_000);
        assert!(flat.iter().all(|&s| (s - 0.25).abs() < 1e-6));
    }

    #[test]
    fn converts_format() {
        let audio = Audio { rate: 24_000, channels: 2, samples: vec![0.5; 2 * 240] };
        let out = convert(&audio, 48_000, 1);
        assert_eq!(out.len(), 480);
    }
}
