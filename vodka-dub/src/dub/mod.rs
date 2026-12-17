//! Portuguese (PT-BR) dubbing: the game's English speech replaced, as it
//! is decoded, by Portuguese audio made elsewhere.
//!
//! The mod hands every decoded Opus packet of the game to [`voice_packet`]
//! (`xapu.rs`), and the speech hook names each line the game plays
//! ([`speech_line`], `speech.rs`). The mode ([`config`]) picks what is done
//! with them:
//!
//! * `trace` (phase 0): a log of lines and voices, to check how they pair ([`trace`], [`correlate`]);
//! * `dump` (phase 1): each untranslated line's English audio and `manifest.tsv`, for translation
//!   ([`dump`], [`manifest`]), while lines that already have Portuguese audio are dubbed as in `on`;
//! * `on` (phases 2-3): the Portuguese line in place of the English one
//!   ([`pack`], [`loader`], [`substitute`]), fitted to its timing ([`resample`], [`stretch`]).
//!
//! Lines are recognized by their audio ([`fingerprint`]), so a voice the
//! hook did not name is still dubbed; the names only order candidates and
//! start loading early.

mod config;
mod correlate;
mod dump;
mod fingerprint;
mod loader;
mod manifest;
mod pack;
mod resample;
mod stretch;
mod substitute;
pub(crate) mod trace;
mod wav;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

pub use config::{Config, Mode};
use pack::Pack;
use trace::Event;

/// Which decoder a voice belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Codec {
    Opus,
    Xma,
}

impl Codec {
    pub fn name(self) -> &'static str {
        match self {
            Self::Opus => "opus",
            Self::Xma => "xma",
        }
    }
}

/// A decoder voice: an Opus connection's stream, or an XMA context.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct VoiceId {
    pub codec: Codec,
    /// The Opus connection, or the XMA context's address.
    pub owner: usize,
    pub index: u32,
}

impl VoiceId {
    pub fn opus(connection: usize, stream: u32) -> Self {
        Self { codec: Codec::Opus, owner: connection, index: stream }
    }

    pub fn xma(context: usize) -> Self {
        Self { codec: Codec::Xma, owner: context, index: 0 }
    }
}

/// One packet's decoded samples, interleaved, in the decoder's own buffer.
pub enum Pcm<'a> {
    F32(&'a mut [f32]),
    I16(&'a mut [i16]),
}

impl Pcm<'_> {
    pub fn len(&self) -> usize {
        match self {
            Self::F32(s) => s.len(),
            Self::I16(s) => s.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn get(&self, i: usize) -> f32 {
        match self {
            Self::F32(s) => s[i],
            Self::I16(s) => f32::from(s[i]) / 32768.0,
        }
    }

    fn set(&mut self, i: usize, value: f32) {
        match self {
            Self::F32(s) => s[i] = value,
            Self::I16(s) => s[i] = wav::to_i16(value),
        }
    }

    fn silence(&mut self) {
        match self {
            Self::F32(s) => s.fill(0.0),
            Self::I16(s) => s.fill(0),
        }
    }

    fn peak(&self) -> f32 {
        match self {
            Self::F32(s) => s.iter().fold(0.0f32, |p, v| p.max(v.abs())),
            Self::I16(s) => s.iter().fold(0u16, |p, v| p.max(v.unsigned_abs())) as f32 / 32768.0,
        }
    }
}

/// A voice since it last started.
pub(crate) struct Voice {
    started: Instant,
    rate: u32,
    channels: usize,
    /// Frames decoded before the current packet.
    position: u64,
    packets: u64,
    peak: f32,
    /// Hashes of the first sounding packets.
    prints: Vec<u64>,
    capture: Option<dump::Capture>,
    sub: substitute::State,
}

impl Voice {
    fn new(rate: u32, channels: usize) -> Self {
        Self {
            started: Instant::now(),
            rate,
            channels,
            position: 0,
            packets: 0,
            peak: 0.0,
            prints: Vec::new(),
            capture: None,
            sub: substitute::State::default(),
        }
    }
}

struct Runtime {
    config: Config,
    pack: Option<Pack>,
    voices: Mutex<HashMap<VoiceId, Voice>>,
}

static RUNTIME: OnceLock<Option<Runtime>> = OnceLock::new();
static DIR: OnceLock<PathBuf> = OnceLock::new();

/// Sets the mod's data folder and reads the settings there; call before
/// anything else.
pub fn configure(dir: &Path) -> Config {
    let _ = DIR.set(dir.to_path_buf());
    Config::load(dir)
}

fn runtime() -> Option<&'static Runtime> {
    RUNTIME.get_or_init(build).as_ref()
}

fn build() -> Option<Runtime> {
    let config = Config::load(DIR.get().map_or(Path::new("vodka-dub"), PathBuf::as_path));
    if config.mode == Mode::Off {
        return None;
    }
    if config.trace {
        trace::start(&config.dir);
    }
    // Dump dubs what is already translated too, so a session never has to
    // switch modes: translated lines play in Portuguese, the rest are saved.
    let pack = match config.mode {
        Mode::Dub | Mode::Dump => match Pack::load(&config.dir) {
            Ok(pack) => Some(pack),
            Err(e) if config.mode == Mode::Dub => {
                tracing::warn!("dubbing: no Portuguese lines, the game stays in English: {e}");
                None
            }
            Err(e) => {
                tracing::info!("dubbing: no Portuguese lines yet, every line plays in English: {e}");
                None
            }
        },
        _ => None,
    };
    if config.mode == Mode::Dump {
        dump::start(&config.dir);
    }
    Some(Runtime { config, pack, voices: Mutex::new(HashMap::new()) })
}

/// Whether dubbing is on in any mode. The decoders check this first.
pub fn active() -> bool {
    runtime().is_some()
}

/// The mode, for the hook and the log.
pub fn mode() -> Mode {
    runtime().map_or(Mode::Off, |rt| rt.config.mode)
}

/// Reads the settings, loads the pack and starts the helper threads; call
/// before the title runs. Later calls do nothing.
pub fn init() {
    let Some(rt) = runtime() else {
        tracing::info!("dubbing: off (mode in dub.ini, or LARP_DUB)");
        return;
    };
    if let Some(pack) = &rt.pack {
        loader::start(pack, &rt.config);
    }
    tracing::info!(
        mode = rt.config.mode.name(),
        dir = %rt.config.dir.display(),
        lines = rt.pack.as_ref().map_or(0, Pack::lines),
        "dubbing: on"
    );
}

fn voices(rt: &Runtime) -> std::sync::MutexGuard<'_, HashMap<VoiceId, Voice>> {
    rt.voices.lock().unwrap_or_else(|e| e.into_inner())
}

/// The game played a speech line (the hook, on a game thread).
pub fn speech_line(context: &str, other: &str) {
    let Some(rt) = runtime() else { return };
    let names: correlate::Names = Arc::new((manifest::clean(context), manifest::clean(other)));
    if trace::enabled() {
        Event::new("line").str("context", &names.0).str("other", &names.1).send();
    }
    if let Some(pack) = &rt.pack {
        // Every variation of the line: one of them is about to start.
        for &i in pack.named(&names).iter().take(16) {
            loader::request(i);
        }
    }
    if let Some((id, delay)) = correlate::line(Arc::clone(&names), rt.config.window)
        && trace::enabled()
    {
        matched(id, &names, delay, correlate::Order::VoiceFirst);
    }
}

fn matched(id: VoiceId, names: &correlate::Names, delay: std::time::Duration, order: correlate::Order) {
    Event::new("match")
        .str("codec", id.codec.name())
        .num("owner", id.owner)
        .num("index", id.index)
        .str("context", &names.0)
        .str("other", &names.1)
        .float("delay_ms", delay.as_secs_f64() * 1000.0)
        .str("order", order.name())
        .send();
}

/// A voice starts a new sound: Opus activate or reset, XMA enable.
pub fn voice_start(id: VoiceId) {
    let Some(rt) = runtime() else { return };
    if !rt.config.codec(id.codec) {
        return;
    }
    let old = voices(rt).insert(id, Voice::new(0, 0));
    if let Some(old) = old {
        finish(rt, id, old);
    }
    if trace::enabled() {
        Event::new("start").str("codec", id.codec.name()).num("owner", id.owner).num("index", id.index).send();
    }
}

/// A voice stops: Opus deactivate, XMA disable.
pub fn voice_end(id: VoiceId) {
    let Some(rt) = runtime() else { return };
    let old = voices(rt).remove(&id);
    if let Some(old) = old {
        finish(rt, id, old);
    }
}

/// Every voice of an Opus connection that is going away.
pub fn owner_gone(codec: Codec, owner: usize) {
    let Some(rt) = runtime() else { return };
    let gone: Vec<(VoiceId, Voice)> = {
        let mut v = voices(rt);
        let ids: Vec<VoiceId> = v.keys().filter(|k| k.codec == codec && k.owner == owner).copied().collect();
        ids.into_iter().filter_map(|id| v.remove(&id).map(|voice| (id, voice))).collect()
    };
    for (id, voice) in gone {
        finish(rt, id, voice);
    }
}

fn finish(rt: &Runtime, id: VoiceId, mut voice: Voice) {
    let names = correlate::names(id);
    let outcome = match voice.capture.take() {
        // Already translated: nothing to save.
        Some(_) if voice.sub.replaced() => voice.sub.name(),
        Some(capture) => {
            dump::finish(id, capture, &voice.prints, names.as_ref(), rt.config.dump_all, rt.config.dump_min)
        }
        None => voice.sub.name(),
    };
    correlate::forget(id);
    if trace::enabled() && voice.packets > 0 {
        let mut e = Event::new("end")
            .str("codec", id.codec.name())
            .num("owner", id.owner)
            .num("index", id.index)
            .num("packets", voice.packets)
            .num("frames", voice.position)
            .float("ms", voice.started.elapsed().as_secs_f64() * 1000.0)
            .float("peak", f64::from(voice.peak))
            .num("prints", voice.prints.len())
            .str("outcome", outcome)
            .str("id", &dump::line_id(names.as_ref(), &voice.prints));
        if let Some(n) = &names {
            e = e.str("context", &n.0).str("other", &n.1);
        }
        e.send();
    }
}

/// One decoded packet of a voice, before the game gets it. `packet` is the
/// encoded bytes it came from, `pcm` the samples the decoder is about to
/// hand over (interleaved, `channels` per frame, at `rate`), which dubbing
/// may overwrite.
pub fn voice_packet(id: VoiceId, packet: &[u8], rate: u32, channels: usize, mut pcm: Pcm<'_>) {
    let Some(rt) = runtime() else { return };
    if rt.config.muted(id.codec) {
        pcm.silence();
        return;
    }
    if channels == 0 || pcm.len() < channels || !rt.config.codec(id.codec) {
        return;
    }
    let frames = (pcm.len() / channels) as u64;
    let peak = pcm.peak();
    let sounding = peak >= fingerprint::SILENCE;
    let config = &rt.config;
    let mut voices = voices(rt);
    let voice = voices.entry(id).or_insert_with(|| Voice::new(rate, channels));
    if voice.packets == 0 {
        voice.rate = rate;
        voice.channels = channels;
        if config.speech_channels(channels)
            && let Some((names, delay)) = correlate::voice(id, config.window)
            && trace::enabled()
        {
            matched(id, &names, delay, correlate::Order::LineFirst);
        }
        if trace::enabled() {
            Event::new("first")
                .str("codec", id.codec.name())
                .num("owner", id.owner)
                .num("index", id.index)
                .num("rate", rate)
                .num("channels", channels)
                .num("bytes", packet.len())
                .num("frames", frames)
                .send();
        }
    } else if voice.rate != rate || voice.channels != channels {
        // Not the same sound any more: a restart nobody announced.
        voice.sub = substitute::State::English;
    }
    let hash = if sounding && voice.prints.len() < config.prints {
        let h = fingerprint::hash(packet);
        voice.prints.push(h);
        Some(h)
    } else {
        None
    };
    if sounding && voice.prints.len() == 1 && hash.is_some() && trace::enabled() {
        Event::new("onset")
            .str("codec", id.codec.name())
            .num("owner", id.owner)
            .num("index", id.index)
            .float("ms", voice.started.elapsed().as_secs_f64() * 1000.0)
            .num("frames", voice.position)
            .send();
    }
    // The English samples are captured before dubbing writes over them.
    if config.mode == Mode::Dump && config.speech_channels(channels) {
        let max = config.max_capture.as_secs();
        voice.capture.get_or_insert_with(|| dump::Capture::new(rate, channels, max)).push(&pcm);
    }
    if let Some(pack) = &rt.pack {
        substitute::apply(voice, id, hash, &mut pcm, pack, config);
    }
    voice.position += frames;
    voice.packets += 1;
    voice.peak = voice.peak.max(peak);
}

// Voices recognized when they start (XMA): their encoded input is in memory
// before the first sample is decoded, so the line is known up front and its
// Portuguese audio is written ahead of the game's reads (`crate::xma`).

/// A captured voice's samples, for the dump.
pub type Capture = dump::Capture;

/// The hash a voice's encoded input is known by.
pub fn print(bytes: &[u8]) -> u64 {
    fingerprint::hash(bytes)
}

/// The pack's line for a voice that starts with these prints, at this rate
/// and channel count.
pub fn line_for(prints: &[u64], rate: u32, channels: usize) -> Option<u32> {
    let pack = runtime()?.pack.as_ref()?;
    let &first = prints.first()?;
    pack.first(first).iter().copied().find(|&i| {
        let e = pack.entry(i);
        e.rate == rate && e.channels == channels && prints.iter().enumerate().all(|(at, &p)| e.print_fits(at, p))
    })
}

/// A recognized line's Portuguese audio.
pub enum Ready {
    Now(Arc<Vec<f32>>),
    Later,
    Never,
}

pub fn line_audio(entry: u32) -> Ready {
    match loader::get(entry) {
        loader::Load::Ready(audio) => Ready::Now(audio),
        loader::Load::Loading => Ready::Later,
        loader::Load::Failed => Ready::Never,
    }
}

/// The id a line is saved and traced under.
pub fn line_name(entry: u32) -> String {
    runtime().and_then(|rt| rt.pack.as_ref()).map_or_else(String::new, |p| p.entry(entry).id.clone())
}

/// How many frames a recognized line may stay muted waiting for its audio.
pub fn wait_frames(rate: u32) -> u64 {
    runtime().map_or(0, |rt| (rt.config.wait.as_secs_f64() * f64::from(rate)) as u64)
}

/// Whether the mod handles this decoder's voices at all (`codecs`, or `mute`).
pub fn handles(codec: Codec) -> bool {
    runtime().is_some_and(|rt| rt.config.codec(codec) || rt.config.muted(codec))
}

/// Whether every voice of this decoder is silenced (`mute`).
pub fn muted(codec: Codec) -> bool {
    runtime().is_some_and(|rt| rt.config.muted(codec))
}

/// Whether voices of this codec and channel count are saved for translation.
pub fn dumping(codec: Codec, channels: usize) -> bool {
    runtime().is_some_and(|rt| {
        rt.config.mode == Mode::Dump && rt.config.codec(codec) && rt.config.speech_channels(channels)
    })
}

pub fn new_capture(rate: u32, channels: usize) -> Capture {
    let max = runtime().map_or(120, |rt| rt.config.max_capture.as_secs());
    dump::Capture::new(rate, channels, max)
}

/// Saves a finished capture of a voice no speech line named; what became of
/// it, for the trace.
pub fn finish_capture(id: VoiceId, capture: Capture, prints: &[u64]) -> &'static str {
    let Some(rt) = runtime() else { return "off" };
    dump::finish(id, capture, prints, None, true, rt.config.dump_min)
}

pub fn to_i16(sample: f32) -> i16 {
    wav::to_i16(sample)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pcm_views() {
        let mut f = [0.25f32, -0.5];
        let p = Pcm::F32(&mut f);
        assert_eq!(p.len(), 2);
        assert_eq!(p.peak(), 0.5);
        let mut i = [0i16, -16384];
        let mut p = Pcm::I16(&mut i);
        assert_eq!(p.peak(), 0.5);
        p.set(0, 1.0);
        p.silence();
        assert_eq!(i, [0, 0]);
    }
}
