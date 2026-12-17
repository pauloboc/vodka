//! Phase 1: saving each spoken line's English audio for translation.
//!
//! A speech voice's decoded samples are kept until it stops or restarts.
//! Then, unless it was silent, too long or already saved at least as long,
//! a thread of its own writes `en/<id>.wav` (16-bit PCM at the voice's own
//! rate and channels) and appends its row to `manifest.tsv`.
//!
//! The Portuguese file the translation system makes must keep the same
//! timeline: `ptbr/<id>.wav` starts where `en/<id>.wav` starts, and should
//! last no longer (the pack speeds up or cuts what is longer, `stretch`).

use std::collections::HashMap;
use std::path::Path;
use std::sync::mpsc::{Sender, channel};
use std::sync::{Mutex, OnceLock};

use super::correlate::Names;
use super::manifest::{self, Entry};
use super::wav::{self, Audio};
use super::{Pcm, VoiceId, fingerprint};

/// The samples of one voice so far.
pub struct Capture {
    rate: u32,
    channels: usize,
    samples: Vec<f32>,
    limit: usize,
    too_long: bool,
}

impl Capture {
    pub fn new(rate: u32, channels: usize, max_seconds: u64) -> Self {
        Self {
            rate,
            channels,
            samples: Vec::new(),
            limit: rate as usize * channels * max_seconds as usize,
            too_long: false,
        }
    }

    pub fn push(&mut self, pcm: &Pcm<'_>) {
        if self.too_long {
            return;
        }
        if self.samples.len() + pcm.len() > self.limit {
            self.too_long = true;
            self.samples = Vec::new();
            return;
        }
        self.samples.reserve(pcm.len());
        for i in 0..pcm.len() {
            self.samples.push(pcm.get(i));
        }
    }
}

struct Writer {
    tx: Sender<(Entry, Audio)>,
    /// Frames saved per id, this run and before.
    saved: Mutex<HashMap<String, u64>>,
}

static WRITER: OnceLock<Writer> = OnceLock::new();

/// Makes the folders, reads what earlier runs saved and starts the writer.
pub fn start(dir: &Path) {
    let en = dir.join("en");
    if let Err(e) = std::fs::create_dir_all(&en) {
        tracing::warn!("dubbing: dump folder {}: {e}", en.display());
        return;
    }
    let saved: HashMap<String, u64> = manifest::read(dir).into_iter().map(|e| (e.id, e.frames)).collect();
    let known = saved.len();
    let (tx, rx) = channel::<(Entry, Audio)>();
    let folder = dir.to_path_buf();
    let spawned = std::thread::Builder::new().name("larp dub dump".into()).spawn(move || {
        while let Ok((entry, audio)) = rx.recv() {
            let en = folder.join("en");
            // The folder may have been removed while the game runs.
            if !en.is_dir()
                && let Err(e) = std::fs::create_dir_all(&en)
            {
                tracing::warn!("dubbing: dump folder {}: {e}", en.display());
                continue;
            }
            let path = en.join(format!("{}.wav", entry.id));
            if let Err(e) = wav::write(&path, &audio) {
                tracing::warn!("dubbing: {}: {e}", path.display());
                continue;
            }
            if let Err(e) = manifest::append(&folder, &entry) {
                tracing::warn!("dubbing: manifest: {e}");
            }
            tracing::debug!(id = %entry.id, frames = entry.frames, "dubbing: line saved");
        }
    });
    if let Err(e) = spawned {
        tracing::warn!("dubbing: dump writer not started: {e}");
        return;
    }
    let _ = WRITER.set(Writer { tx, saved: Mutex::new(saved) });
    tracing::info!("dubbing: dumping English lines to {} ({known} already saved)", en.display());
}

/// What became of a finished capture, for the trace.
pub fn finish(
    id: VoiceId,
    capture: Capture,
    prints: &[u64],
    names: Option<&Names>,
    dump_all: bool,
    min: std::time::Duration,
) -> &'static str {
    let Some(writer) = WRITER.get() else {
        return "no_writer";
    };
    if capture.too_long {
        return "too_long";
    }
    if prints.is_empty() || capture.samples.is_empty() {
        return "silent";
    }
    if names.is_none() && !dump_all {
        return "unnamed";
    }
    let frames = (capture.samples.len() / capture.channels) as u64;
    if (frames as f64) < min.as_secs_f64() * f64::from(capture.rate) {
        return "short";
    }
    let line_id = match (id.codec, names) {
        // XMA voices are never named; their prints are input packet hashes.
        (super::Codec::Xma, None) => format!("x-{:016x}", fingerprint::combine(prints)),
        _ => line_id(names, prints),
    };
    {
        let mut saved = writer.saved.lock().unwrap_or_else(|e| e.into_inner());
        if saved.get(&line_id).is_some_and(|&f| f >= frames) {
            return "known";
        }
        saved.insert(line_id.clone(), frames);
    }
    let (context, other) = names.map_or(("-", "-"), |n| (n.0.as_str(), n.1.as_str()));
    let entry = Entry {
        id: line_id,
        codec: id.codec.name().into(),
        rate: capture.rate,
        channels: capture.channels,
        frames,
        context: context.into(),
        other: other.into(),
        prints: prints.to_vec(),
    };
    let audio = Audio { rate: capture.rate, channels: capture.channels, samples: capture.samples };
    if writer.tx.send((entry, audio)).is_err() {
        return "writer_gone";
    }
    "saved"
}

/// `<names>-<hash>`, or `u-<hash>` for a voice no line named: safe as a file
/// name, and the same every run for the same line.
pub fn line_id(names: Option<&Names>, prints: &[u64]) -> String {
    let hash = fingerprint::combine(prints);
    match names {
        Some(n) => {
            let mut stem: String = format!("{}_{}", n.0, n.1)
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' })
                .collect();
            stem.truncate(80);
            format!("{stem}-{hash:016x}")
        }
        None => format!("u-{hash:016x}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn ids_are_file_names() {
        let names: Names = Arc::new(("CONV 12/a".into(), "MICHAEL:01".into()));
        let id = line_id(Some(&names), &[1, 2]);
        assert!(id.starts_with("CONV_12_a_MICHAEL_01-"));
        assert_eq!(id, line_id(Some(&names), &[1, 2]));
        assert_ne!(id, line_id(Some(&names), &[1, 3]));
        assert!(line_id(None, &[1]).starts_with("u-"));
    }

    #[test]
    fn capture_stops_when_too_long() {
        let mut c = Capture::new(10, 1, 1);
        let mut a = [0.5f32; 6];
        c.push(&Pcm::F32(&mut a));
        assert_eq!(c.samples.len(), 6);
        c.push(&Pcm::F32(&mut a));
        assert!(c.too_long && c.samples.is_empty());
    }
}
