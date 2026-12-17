//! Dubbing settings: `vodka-dub\dub.ini`, each overridden by its
//! environment variable.
//!
//! | `dub.ini` | variable | values | default |
//! |-----------|----------|--------|---------|
//! | `mode` | `LARP_DUB` | `off`, `trace` (phase 0), `dump` (phase 1), `on` (phases 2-3) | `on` |
//! | `dir` | `LARP_DUB_DIR` | the dubbing folder (`manifest.tsv`, `en/`, `ptbr/`, `trace/`) | `vodka-dub` beside the DLL |
//! | `log` | `LARP_DUB_LOG` | `debug`: every line and loaded file in `vodka-dub.log` | `info` |
//! | `trace` | `LARP_DUB_TRACE` | `1`: also write the trace log outside `trace` mode | `0` |
//! | `codecs` | `LARP_DUB_CODECS` | decoders handled: `opus` (the game's dialogue), `xma` (effects and ambience), or both | `opus` |
//! | `mute` | `LARP_DUB_MUTE` | `opus`, `xma` or both: silence every voice of that decoder, to hear which one plays the dialogue | none |
//! | `speech_channels` | `LARP_DUB_SPEECH_CHANNELS` | `mono` or `any`: voices matched to speech lines | `mono` |
//! | `window_ms` | `LARP_DUB_WINDOW_MS` | how far apart a speech line and its voice may start | `400` |
//! | `dump_all` | `LARP_DUB_DUMP_ALL` | `1`: dump voices with no speech line too | `0` |
//! | `dump_min_ms` | `LARP_DUB_DUMP_MIN_MS` | shorter voices are not dumped | `0` |
//! | `prints` | `LARP_DUB_PRINTS` | sounding packets fingerprinted per line | `8` |
//! | `max_stretch` | `LARP_DUB_MAX_STRETCH` | the most a longer Portuguese line is sped up | `1.25` |
//! | `wait_ms` | `LARP_DUB_WAIT_MS` | how long a line stays muted waiting for its audio | `150` |
//! | `cache_mb` | `LARP_DUB_CACHE_MB` | prepared Portuguese audio kept in memory | `384` |
//! | `gain` | `LARP_DUB_GAIN` | volume of the Portuguese audio | `1.0` |
//! | `max_capture_s` | `LARP_DUB_MAX_CAPTURE_S` | longest voice the dump keeps | `120` |

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Off,
    /// Phase 0: log speech lines and voices to `trace/*.jsonl`.
    Trace,
    /// Phase 1: save each untranslated line's English audio and its manifest
    /// row; lines that already have Portuguese audio are dubbed.
    Dump,
    /// Phases 2-3: play the Portuguese audio in place of the English.
    Dub,
}

impl Mode {
    pub fn parse(value: Option<&str>) -> Self {
        let Some(value) = value else {
            return Self::Off;
        };
        match value.trim().to_ascii_lowercase().as_str() {
            "trace" => Self::Trace,
            "dump" => Self::Dump,
            "1" | "on" | "dub" | "ptbr" | "pt-br" => Self::Dub,
            _ => Self::Off,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Trace => "trace",
            Self::Dump => "dump",
            Self::Dub => "dub",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Config {
    pub mode: Mode,
    pub dir: PathBuf,
    pub trace: bool,
    pub opus: bool,
    pub xma: bool,
    /// Decoders whose voices are all silenced (a test of where dialogue plays).
    pub mute_opus: bool,
    pub mute_xma: bool,
    /// Only mono voices are matched to speech lines (dialogue is mono).
    pub mono_speech: bool,
    pub window: Duration,
    pub dump_all: bool,
    /// Voices shorter than this are not dumped.
    pub dump_min: Duration,
    pub prints: usize,
    pub max_stretch: f64,
    pub wait: Duration,
    pub cache_bytes: usize,
    pub gain: f32,
    pub max_capture: Duration,
    pub debug_log: bool,
}

impl Config {
    /// `dir\dub.ini` and the environment; the mode is `on` when neither sets it.
    pub fn load(dir: &Path) -> Self {
        let ini = read_ini(&dir.join("dub.ini"));
        Self::from_lookup(
            |name| {
                let value = std::env::var(name).ok().or_else(|| ini.get(&ini_key(name)).cloned());
                if name == "LARP_DUB" { value.or_else(|| Some("on".into())) } else { value }
            },
            dir.to_path_buf(),
        )
    }

    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>, default_dir: PathBuf) -> Self {
        let var = |name: &str| lookup(name).filter(|v| !v.trim().is_empty());
        let mode = Mode::parse(var("LARP_DUB").as_deref());
        let codecs = var("LARP_DUB_CODECS").unwrap_or_else(|| "opus".into()).to_ascii_lowercase();
        let all = codecs.trim() == "all";
        let mute = var("LARP_DUB_MUTE").unwrap_or_default().to_ascii_lowercase();
        Self {
            mode,
            dir: var("LARP_DUB_DIR").map(PathBuf::from).unwrap_or(default_dir),
            trace: mode == Mode::Trace || var("LARP_DUB_TRACE").is_some_and(|v| v.trim() == "1"),
            opus: all || codecs.contains("opus"),
            xma: all || codecs.contains("xma"),
            mute_opus: mute.contains("opus"),
            mute_xma: mute.contains("xma"),
            mono_speech: !var("LARP_DUB_SPEECH_CHANNELS").is_some_and(|v| v.trim().eq_ignore_ascii_case("any")),
            window: Duration::from_millis(number(&var, "LARP_DUB_WINDOW_MS", 400, 10, 10_000)),
            dump_all: var("LARP_DUB_DUMP_ALL").is_some_and(|v| v.trim() == "1"),
            dump_min: Duration::from_millis(number(&var, "LARP_DUB_DUMP_MIN_MS", 0, 0, 60_000)),
            prints: number(&var, "LARP_DUB_PRINTS", 8, 1, 64),
            max_stretch: number(&var, "LARP_DUB_MAX_STRETCH", 1.25, 1.0, 2.0),
            wait: Duration::from_millis(number(&var, "LARP_DUB_WAIT_MS", 150, 0, 2_000)),
            cache_bytes: number::<usize>(&var, "LARP_DUB_CACHE_MB", 384, 16, 8_192) << 20,
            gain: number(&var, "LARP_DUB_GAIN", 1.0, 0.0, 4.0),
            max_capture: Duration::from_secs(number(&var, "LARP_DUB_MAX_CAPTURE_S", 120, 5, 1_800)),
            debug_log: var("LARP_DUB_LOG").is_some_and(|v| v.trim().eq_ignore_ascii_case("debug")),
        }
    }

    pub fn codec(&self, codec: super::Codec) -> bool {
        match codec {
            super::Codec::Opus => self.opus,
            super::Codec::Xma => self.xma,
        }
    }

    /// Whether every voice of this decoder is silenced.
    pub fn muted(&self, codec: super::Codec) -> bool {
        match codec {
            super::Codec::Opus => self.mute_opus,
            super::Codec::Xma => self.mute_xma,
        }
    }

    /// Whether a voice with this many channels may be a speech line.
    pub fn speech_channels(&self, channels: usize) -> bool {
        !self.mono_speech || channels == 1
    }
}

/// `LARP_DUB` is `mode`, `LARP_DUB_WAIT_MS` is `wait_ms`.
fn ini_key(variable: &str) -> String {
    match variable.strip_prefix("LARP_DUB_") {
        Some(rest) => rest.to_ascii_lowercase(),
        None => "mode".into(),
    }
}

/// `key = value` lines; `#` and `;` start comments, `[sections]` are ignored.
pub fn parse_ini(text: &str) -> HashMap<String, String> {
    text.lines()
        .map(|l| l.split(['#', ';']).next().unwrap_or("").trim())
        .filter(|l| !l.is_empty() && !l.starts_with('['))
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect()
}

fn read_ini(path: &Path) -> HashMap<String, String> {
    std::fs::read_to_string(path).map(|t| parse_ini(&t)).unwrap_or_default()
}

fn number<T: FromStr + PartialOrd + Copy>(
    var: &impl Fn(&str) -> Option<String>,
    name: &str,
    default: T,
    min: T,
    max: T,
) -> T {
    match var(name).map(|v| v.trim().parse::<T>()) {
        None => default,
        Some(Ok(v)) if v >= min && v <= max => v,
        Some(_) => {
            tracing::warn!("dubbing: {name} is not a number in range, using the default");
            default
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(pairs: &[(&str, &str)]) -> Config {
        let pairs: Vec<(String, String)> = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        Config::from_lookup(move |name| pairs.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone()), PathBuf::from("dub"))
    }

    #[test]
    fn modes() {
        assert_eq!(Mode::parse(None), Mode::Off);
        assert_eq!(Mode::parse(Some("0")), Mode::Off);
        assert_eq!(Mode::parse(Some(" Trace ")), Mode::Trace);
        assert_eq!(Mode::parse(Some("dump")), Mode::Dump);
        assert_eq!(Mode::parse(Some("on")), Mode::Dub);
        assert_eq!(Mode::parse(Some("pt-BR")), Mode::Dub);
    }

    #[test]
    fn defaults_and_ranges() {
        let c = config(&[("LARP_DUB", "on"), ("LARP_DUB_MAX_STRETCH", "9"), ("LARP_DUB_WINDOW_MS", "250")]);
        assert_eq!(c.mode, Mode::Dub);
        assert!(!c.trace);
        assert!(c.opus && !c.xma && c.mono_speech);
        assert_eq!(c.max_stretch, 1.25);
        assert_eq!(c.window, Duration::from_millis(250));
        assert_eq!(c.cache_bytes, 384 << 20);
        assert_eq!(c.dump_min, Duration::ZERO);
        let c = config(&[("LARP_DUB_DUMP_MIN_MS", "1000")]);
        assert_eq!(c.dump_min, Duration::from_secs(1));
    }

    #[test]
    fn ini_files() {
        let ini = parse_ini("[dub]\nMode = dump ; comment\n# x = 1\nwait_ms=200\nbroken line\n");
        assert_eq!(ini.get("mode").map(String::as_str), Some("dump"));
        assert_eq!(ini.get("wait_ms").map(String::as_str), Some("200"));
        assert_eq!(ini.len(), 2);
        assert_eq!(ini_key("LARP_DUB"), "mode");
        assert_eq!(ini_key("LARP_DUB_MAX_STRETCH"), "max_stretch");
    }

    #[test]
    fn mode_defaults_to_on() {
        let dir = std::env::temp_dir().join("vodka-dub-config-test-none");
        let c = Config::load(&dir);
        assert_eq!(c.dir, dir);
        if std::env::var_os("LARP_DUB").is_none() {
            assert_eq!(c.mode, Mode::Dub);
        }
    }

    #[test]
    fn codecs_and_channels() {
        let c = config(&[("LARP_DUB", "trace"), ("LARP_DUB_CODECS", "xma"), ("LARP_DUB_SPEECH_CHANNELS", "any")]);
        assert!(c.trace && !c.opus && c.xma);
        assert!(c.speech_channels(2));
        assert!(!c.muted(crate::dub::Codec::Opus));
        let c = config(&[("LARP_DUB_MUTE", "XMA")]);
        assert!(c.muted(crate::dub::Codec::Xma) && !c.muted(crate::dub::Codec::Opus));
    }
}
