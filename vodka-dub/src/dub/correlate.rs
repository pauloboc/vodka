//! Pairing the game's speech lines with decoder voices.
//!
//! The speech hook names a line when the game plays it, and a decoder voice
//! starts around the same moment, but nothing in either says which is
//! which. Lines and voices are paired in arrival order, either way round,
//! when they start within the window of each other: a line waits for the
//! next voice, or a voice that started first waits for the next line.
//! Phase 0's trace shows whether this holds for the title.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use super::VoiceId;

/// A speech line's two names (`context`, `other`).
pub type Names = Arc<(String, String)>;

/// Unpaired lines or voices kept at most.
const KEEP: usize = 64;

#[derive(Default)]
struct State {
    lines: VecDeque<(Names, Instant)>,
    voices: VecDeque<(VoiceId, Instant)>,
    paired: HashMap<VoiceId, Names>,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(Mutex::default);

fn state() -> std::sync::MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

impl State {
    fn prune(&mut self, now: Instant, window: Duration) {
        self.lines.retain(|(_, at)| now.duration_since(*at) <= window);
        self.voices.retain(|(_, at)| now.duration_since(*at) <= window);
    }
}

/// How a pair was made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Order {
    LineFirst,
    VoiceFirst,
}

impl Order {
    pub fn name(self) -> &'static str {
        match self {
            Self::LineFirst => "line_first",
            Self::VoiceFirst => "voice_first",
        }
    }
}

/// The game played a line: pairs it with the oldest waiting voice, if any.
pub fn line(names: Names, window: Duration) -> Option<(VoiceId, Duration)> {
    line_at(names, window, Instant::now())
}

fn line_at(names: Names, window: Duration, now: Instant) -> Option<(VoiceId, Duration)> {
    let mut s = state();
    s.prune(now, window);
    if let Some((id, at)) = s.voices.pop_front() {
        s.paired.insert(id, names);
        return Some((id, now.duration_since(at)));
    }
    if s.lines.len() >= KEEP {
        s.lines.pop_front();
    }
    s.lines.push_back((names, now));
    None
}

/// A speech-like voice started: pairs it with the oldest waiting line, if any.
pub fn voice(id: VoiceId, window: Duration) -> Option<(Names, Duration)> {
    voice_at(id, window, Instant::now())
}

fn voice_at(id: VoiceId, window: Duration, now: Instant) -> Option<(Names, Duration)> {
    let mut s = state();
    s.prune(now, window);
    s.voices.retain(|(v, _)| *v != id);
    if let Some((names, at)) = s.lines.pop_front() {
        s.paired.insert(id, Arc::clone(&names));
        return Some((names, now.duration_since(at)));
    }
    if s.voices.len() >= KEEP {
        s.voices.pop_front();
    }
    s.voices.push_back((id, now));
    None
}

/// The line paired with a voice.
pub fn names(id: VoiceId) -> Option<Names> {
    state().paired.get(&id).cloned()
}

/// The voice stopped or restarted.
pub fn forget(id: VoiceId) {
    let mut s = state();
    s.paired.remove(&id);
    s.voices.retain(|(v, _)| *v != id);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dub::Codec;

    fn names(a: &str) -> Names {
        Arc::new((a.to_string(), "-".to_string()))
    }

    #[test]
    fn pairs_either_way_and_expires() {
        let w = Duration::from_millis(100);
        let t0 = Instant::now();
        let a = VoiceId { codec: Codec::Opus, owner: 0xA1, index: 1 };
        let b = VoiceId { codec: Codec::Opus, owner: 0xA1, index: 2 };
        let c = VoiceId { codec: Codec::Opus, owner: 0xA1, index: 3 };
        // Line first.
        assert!(line_at(names("L1"), w, t0).is_none());
        let (n, _) = voice_at(a, w, t0 + Duration::from_millis(20)).unwrap();
        assert_eq!(n.0, "L1");
        assert_eq!(super::names(a).unwrap().0, "L1");
        // Voice first.
        assert!(voice_at(b, w, t0 + Duration::from_millis(30)).is_none());
        assert_eq!(line_at(names("L2"), w, t0 + Duration::from_millis(50)).unwrap().0, b);
        // Too far apart.
        assert!(voice_at(c, w, t0 + Duration::from_millis(60)).is_none());
        assert!(line_at(names("L3"), w, t0 + Duration::from_millis(400)).is_none());
        forget(a);
        forget(b);
        forget(c);
        assert!(super::names(a).is_none());
    }
}
