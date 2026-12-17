//! Phase 3: fitting a Portuguese line into its English line's length.
//!
//! The game decides how long a voice plays: it stops feeding packets when
//! the English line ends, and lip movement and subtitles follow that
//! timeline. A Portuguese line that runs longer is sped up without
//! changing its pitch (WSOLA: overlap-add of 20 ms windows, each placed
//! where it best continues the previous one), at most by the configured
//! ratio; whatever still runs over is cut with a short fade. A shorter line
//! is padded with silence.

use std::f32::consts::PI;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Fit {
    Exact,
    Padded,
    /// Sped up by this ratio.
    Stretched(f64),
    /// Sped up by the most allowed, then cut.
    StretchedAndCut(f64),
    /// Cut without stretching (barely longer, or stretching off).
    Cut,
}

/// Makes `samples` exactly `target` frames long.
pub fn fit(samples: Vec<f32>, channels: usize, rate: u32, target: usize, max_ratio: f64) -> (Vec<f32>, Fit) {
    let ch = channels.max(1);
    let frames = samples.len() / ch;
    let (mut out, how) = if frames <= target {
        let how = if frames == target { Fit::Exact } else { Fit::Padded };
        (samples, how)
    } else {
        let ratio = frames as f64 / target.max(1) as f64;
        if ratio <= 1.01 || max_ratio <= 1.0 {
            (samples, Fit::Cut)
        } else if ratio <= max_ratio {
            (wsola(&samples, ch, rate, ratio), Fit::Stretched(ratio))
        } else {
            (wsola(&samples, ch, rate, max_ratio), Fit::StretchedAndCut(max_ratio))
        }
    };
    if out.len() / ch > target {
        cut_with_fade(&mut out, ch, rate, target);
    }
    out.resize(target * ch, 0.0);
    (out, how)
}

fn cut_with_fade(samples: &mut Vec<f32>, channels: usize, rate: u32, target: usize) {
    samples.truncate(target * channels);
    let fade = (rate as usize * 30 / 1000).min(target).max(1);
    for f in target - fade..target {
        let gain = (target - f) as f32 / fade as f32;
        for c in 0..channels {
            samples[f * channels + c] *= gain;
        }
    }
}

/// Plays `samples` `ratio` times faster at the same pitch.
pub fn wsola(samples: &[f32], channels: usize, rate: u32, ratio: f64) -> Vec<f32> {
    let ch = channels.max(1);
    let frames = samples.len() / ch;
    let n = ((rate as usize * 20 / 1000) & !1).max(64);
    let hs = n / 2;
    let ha = hs as f64 * ratio;
    let delta = n / 4;
    if frames < 2 * n || ratio.is_nan() || ratio <= 0.0 || (ratio - 1.0).abs() < 1e-6 {
        return samples.to_vec();
    }
    let mono: Vec<f32> = samples.chunks_exact(ch).map(|f| f.iter().sum::<f32>() / ch as f32).collect();
    let window: Vec<f32> = (0..n).map(|i| 0.5 - 0.5 * (2.0 * PI * i as f32 / n as f32).cos()).collect();
    let mut out = vec![0.0f32; ((frames as f64 / ratio) as usize + 2 * n) * ch];
    let (mut k, mut prev, mut last_out) = (0usize, 0usize, 0usize);
    loop {
        let nominal = (k as f64 * ha).round() as usize;
        if nominal + n > frames {
            break;
        }
        let pos = if k == 0 { 0 } else { best_offset(&mono, prev + hs, nominal, delta, hs, frames - n) };
        let o = k * hs;
        if (o + n) * ch > out.len() {
            out.resize((o + n) * ch, 0.0);
        }
        for i in 0..n {
            // The first window opens at full gain: nothing overlaps its first half.
            let w = if k == 0 && i < hs { 1.0 } else { window[i] };
            for c in 0..ch {
                out[(o + i) * ch + c] += w * samples[(pos + i) * ch + c];
            }
        }
        prev = pos;
        last_out = o;
        k += 1;
    }
    // Nothing overlaps the last window's second half: take it unwindowed,
    // then the input that no window reached.
    for i in hs..n {
        for c in 0..ch {
            out[(last_out + i) * ch + c] = samples[(prev + i) * ch + c];
        }
    }
    out.truncate((last_out + n) * ch);
    out.extend_from_slice(&samples[(prev + n) * ch..]);
    out
}

/// The start near `nominal` whose first `len` samples best match those at
/// `natural` (where the previous window's signal would continue).
fn best_offset(mono: &[f32], natural: usize, nominal: usize, delta: usize, len: usize, max_pos: usize) -> usize {
    let lo = nominal.saturating_sub(delta).min(max_pos);
    let hi = (nominal + delta).min(max_pos);
    let reference = &mono[natural..natural + len];
    let score = |p: usize, stride: usize| -> f32 {
        let (mut dot, mut energy) = (0.0f32, 1e-9f32);
        let mut i = 0;
        while i < len {
            let s = mono[p + i];
            dot += reference[i] * s;
            energy += s * s;
            i += stride;
        }
        dot / energy.sqrt()
    };
    let mut best = (lo, f32::MIN);
    let mut p = lo;
    while p <= hi {
        let s = score(p, 4);
        if s > best.1 {
            best = (p, s);
        }
        p += 4;
    }
    let (from, to) = (best.0.saturating_sub(3).max(lo), (best.0 + 3).min(hi));
    best.1 = f32::MIN;
    for p in from..=to {
        let s = score(p, 1);
        if s > best.1 {
            best = (p, s);
        }
    }
    best.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(freq: f32, rate: u32, seconds: f32) -> Vec<f32> {
        (0..(rate as f32 * seconds) as usize).map(|i| (2.0 * PI * freq * i as f32 / rate as f32).sin() * 0.5).collect()
    }

    fn crossings(s: &[f32]) -> usize {
        s.windows(2).filter(|w| w[0] < 0.0 && w[1] >= 0.0).count()
    }

    #[test]
    fn keeps_pitch_while_shortening() {
        let rate = 48_000;
        let input = sine(220.0, rate, 2.0);
        let out = wsola(&input, 1, rate, 1.25);
        let seconds = out.len() as f32 / rate as f32;
        assert!((seconds - 1.6).abs() < 0.05, "{seconds} s");
        let hz = crossings(&out) as f32 / seconds;
        assert!((hz - 220.0).abs() < 220.0 * 0.03, "{hz} Hz");
        assert!(out.iter().all(|s| s.abs() <= 0.51));
    }

    #[test]
    fn fits_exactly() {
        let rate = 48_000;
        let target = 48_000;
        let (padded, how) = fit(vec![0.1; 1000], 1, rate, target, 1.25);
        assert_eq!((padded.len(), how), (target, Fit::Padded));
        let (stretched, how) = fit(sine(200.0, rate, 1.2), 1, rate, target, 1.25);
        assert_eq!(stretched.len(), target);
        assert!(matches!(how, Fit::Stretched(r) if (r - 1.2).abs() < 1e-3));
        let (cut, how) = fit(sine(200.0, rate, 2.0), 1, rate, target, 1.25);
        assert_eq!(cut.len(), target);
        assert_eq!(how, Fit::StretchedAndCut(1.25));
        assert!(cut[target - 1].abs() < 0.05);
        let (stereo, _) = fit(vec![0.2; 2 * 70_000], 2, rate, target, 1.25);
        assert_eq!(stereo.len(), 2 * target);
    }
}
