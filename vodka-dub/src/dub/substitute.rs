//! Phase 2: writing the Portuguese line over the English one, packet by
//! packet, in the decoder's own output.
//!
//! A voice is *listening* until its first sounding packet. That packet's
//! hash picks the pack's lines that start with it (a line the speech hook
//! named first), and the voice is *dubbing*: each packet's output is
//! replaced by the Portuguese samples at the same position of the line's
//! timeline. The next prints confirm the choice or move to another
//! candidate at the same position; when none is left, or the line has no
//! Portuguese file, or it does not load in time, the voice stays *English*.
//! Once the English line's length has played, the voice is *done* and
//! passes the game's audio through until it restarts.
//!
//! The game's own processing (position, reverb, the phone and radio
//! filters, volume) comes after the decoder, so it applies to the
//! Portuguese line as it did to the English one.

use std::sync::Arc;

use super::config::Config;
use super::loader::{self, Load};
use super::pack::Pack;
use super::{Pcm, Voice, VoiceId, correlate};

#[derive(Default)]
pub enum State {
    #[default]
    Listening,
    Dubbing {
        entry: u32,
        /// Lines with the same prints so far, in preference order.
        others: Vec<u32>,
        audio: Option<Arc<Vec<f32>>>,
        /// Frames muted waiting for `audio`.
        waited: u64,
    },
    English,
    Done,
}

impl State {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Listening => "listening",
            Self::Dubbing { audio: Some(_), .. } => "dubbing",
            Self::Dubbing { audio: None, .. } => "waiting",
            Self::English => "english",
            Self::Done => "dubbed",
        }
    }

    /// Whether the voice played (or is playing) a Portuguese line.
    pub fn replaced(&self) -> bool {
        matches!(self, Self::Dubbing { audio: Some(_), .. } | Self::Done)
    }
}

/// One packet of a voice. `hash` is the packet's print when it was taken
/// (a sounding packet among the first few), `voice.position` the frames
/// before it.
pub(super) fn apply(
    voice: &mut Voice,
    id: VoiceId,
    hash: Option<u64>,
    pcm: &mut Pcm<'_>,
    pack: &Pack,
    config: &Config,
) {
    let frames = (pcm.len() / voice.channels.max(1)) as u64;
    voice.sub = match std::mem::take(&mut voice.sub) {
        State::Listening => match hash {
            Some(h) => choose(voice, id, h, pack),
            None => State::Listening,
        },
        State::Dubbing { entry, others, audio, waited } => confirm(voice, hash, pack, entry, others, audio, waited),
        other => other,
    };
    let mut next = None;
    if let State::Dubbing { entry, audio, waited, .. } = &mut voice.sub {
        if audio.is_none() {
            match loader::get(*entry) {
                Load::Ready(a) => *audio = Some(a),
                Load::Loading => {}
                Load::Failed => next = Some(State::English),
            }
        }
        if next.is_none() {
            match audio {
                Some(a) => write(pcm, a.as_slice(), voice.position, voice.channels),
                None => {
                    *waited += frames;
                    if config.wait.as_secs_f64() * f64::from(voice.rate) < *waited as f64 {
                        tracing::debug!(id = %pack.entry(*entry).id, "dubbing: line not ready in time, kept in English");
                        next = Some(State::English);
                    } else {
                        pcm.silence();
                    }
                }
            }
            if next.is_none() && voice.position + frames >= pack.entry(*entry).frames {
                next = Some(State::Done);
            }
        }
    }
    if let Some(state) = next {
        voice.sub = state;
    }
}

/// The voice's first sounding packet: the lines that start with it.
fn choose(voice: &Voice, id: VoiceId, hash: u64, pack: &Pack) -> State {
    let mut lines: Vec<u32> = pack
        .first(hash)
        .iter()
        .copied()
        .filter(|&i| {
            let e = pack.entry(i);
            e.channels == voice.channels && e.rate == voice.rate
        })
        .collect();
    if lines.is_empty() {
        return State::English;
    }
    if let Some(names) = correlate::names(id) {
        // Stable: a line with the hook's names first, the rest in pack order.
        lines.sort_by_key(|&i| !pack.entry(i).named(&names));
    }
    let entry = lines.remove(0);
    loader::request(entry);
    State::Dubbing { entry, others: lines, audio: None, waited: 0 }
}

/// A later print: keeps the line if it still fits, else moves to the next
/// one that does.
fn confirm(
    voice: &Voice,
    hash: Option<u64>,
    pack: &Pack,
    mut entry: u32,
    mut others: Vec<u32>,
    mut audio: Option<Arc<Vec<f32>>>,
    mut waited: u64,
) -> State {
    if let Some(h) = hash {
        let at = voice.prints.len().saturating_sub(1);
        others.retain(|&i| pack.entry(i).print_fits(at, h));
        if !pack.entry(entry).print_fits(at, h) {
            if others.is_empty() {
                tracing::debug!(id = %pack.entry(entry).id, at, "dubbing: voice left its line's prints, kept in English");
                return State::English;
            }
            entry = others.remove(0);
            audio = None;
            waited = 0;
            loader::request(entry);
        }
    }
    State::Dubbing { entry, others, audio, waited }
}

/// The line's samples at `position`; silence past its end.
fn write(pcm: &mut Pcm<'_>, audio: &[f32], position: u64, channels: usize) {
    let start = position as usize * channels;
    for i in 0..pcm.len() {
        pcm.set(i, audio.get(start + i).copied().unwrap_or(0.0));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dub::Codec;
    use crate::dub::pack::test_entry;

    #[test]
    fn unknown_lines_stay_english() {
        let pack = Pack::new(vec![test_entry("a", &[1, 2], 960)]);
        let config = Config::from_lookup(|_| None, std::path::PathBuf::from("dub"));
        let mut voice = Voice::new(48_000, 1);
        voice.prints.push(77);
        let mut samples = [0.5f32; 480];
        let id = VoiceId { codec: Codec::Opus, owner: 0xB0, index: 0 };
        apply(&mut voice, id, Some(77), &mut Pcm::F32(&mut samples), &pack, &config);
        assert!(matches!(voice.sub, State::English));
        assert!(!voice.sub.replaced());
        assert!(samples.iter().all(|&s| s == 0.5));
    }

    #[test]
    fn a_known_line_mutes_while_loading() {
        // The loader is not started in tests, so the line stays loading.
        let pack = Pack::new(vec![test_entry("a", &[1, 2], 96_000), test_entry("b", &[1, 3], 96_000)]);
        let config = Config::from_lookup(|_| None, std::path::PathBuf::from("dub"));
        let mut voice = Voice::new(48_000, 1);
        voice.prints.push(1);
        let mut samples = [0.5f32; 480];
        let id = VoiceId { codec: Codec::Opus, owner: 0xB1, index: 0 };
        apply(&mut voice, id, Some(1), &mut Pcm::F32(&mut samples), &pack, &config);
        assert_eq!(voice.sub.name(), "waiting");
        // Muted while loading, but nothing Portuguese played: still dumped.
        assert!(!voice.sub.replaced());
        assert!(samples.iter().all(|&s| s == 0.0));
        // The second print moves the voice to line b.
        voice.position += 480;
        voice.prints.push(3);
        apply(&mut voice, id, Some(3), &mut Pcm::F32(&mut samples), &pack, &config);
        assert!(matches!(voice.sub, State::Dubbing { entry: 1, .. }));
    }

    #[test]
    fn writes_at_the_voice_position() {
        let audio = [0.1, 0.2, 0.3, 0.4];
        let mut out = [9i16; 3];
        write(&mut Pcm::I16(&mut out), &audio, 2, 1);
        assert_eq!(out, [crate::dub::wav::to_i16(0.3), crate::dub::wav::to_i16(0.4), 0]);
    }
}
