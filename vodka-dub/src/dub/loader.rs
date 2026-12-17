//! Phase 2: Portuguese audio, read and prepared off the audio threads.
//!
//! A line is requested as early as possible: when the speech hook names it
//! (every line with those names), else when its first sounding packet is
//! recognized. A thread of its own reads the file, brings it to the
//! English line's format ([`super::resample`]), fits it to its length
//! ([`super::stretch`]) and applies the gain. Prepared lines are kept up to
//! a memory budget, oldest dropped first; voices playing one keep their
//! own reference.

use std::collections::{HashMap, VecDeque};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};

use super::config::Config;
use super::pack::{Entry, Pack};
use super::stretch::{self, Fit};
use super::{resample, wav};

pub enum Load {
    Ready(Arc<Vec<f32>>),
    Loading,
    Failed,
}

enum Slot {
    Loading,
    Ready(Arc<Vec<f32>>),
    Failed,
}

#[derive(Default)]
struct Cache {
    slots: HashMap<u32, Slot>,
    /// Ready lines, oldest first.
    order: VecDeque<u32>,
    bytes: usize,
}

static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(Mutex::default);
static TX: OnceLock<Sender<u32>> = OnceLock::new();

fn cache() -> std::sync::MutexGuard<'static, Cache> {
    CACHE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Starts the loader for this pack.
pub fn start(pack: &'static Pack, config: &'static Config) {
    let (tx, rx) = channel::<u32>();
    if TX.set(tx).is_err() {
        return;
    }
    let spawned = std::thread::Builder::new().name("larp dub loader".into()).spawn(move || {
        while let Ok(index) = rx.recv() {
            let entry = pack.entry(index);
            let prepared = prepare(entry, config);
            let mut c = cache();
            match prepared {
                Ok(samples) => {
                    c.bytes += samples.len() * 4;
                    c.slots.insert(index, Slot::Ready(Arc::new(samples)));
                    c.order.push_back(index);
                    while c.bytes > config.cache_bytes && c.order.len() > 1 {
                        let Some(old) = c.order.pop_front() else { break };
                        if let Some(Slot::Ready(a)) = c.slots.remove(&old) {
                            c.bytes = c.bytes.saturating_sub(a.len() * 4);
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!(id = %entry.id, "dubbing: line not loaded: {e}");
                    c.slots.insert(index, Slot::Failed);
                }
            }
        }
    });
    if let Err(e) = spawned {
        tracing::warn!("dubbing: loader not started: {e}");
    }
}

/// Asks for a line, unless it is loaded or on its way.
pub fn request(index: u32) {
    let Some(tx) = TX.get() else { return };
    let mut c = cache();
    if c.slots.contains_key(&index) {
        return;
    }
    c.slots.insert(index, Slot::Loading);
    drop(c);
    let _ = tx.send(index);
}

pub fn get(index: u32) -> Load {
    // The guard ends with this statement: `request` takes the lock again.
    let found = match cache().slots.get(&index) {
        Some(Slot::Ready(a)) => Some(Load::Ready(Arc::clone(a))),
        Some(Slot::Failed) => Some(Load::Failed),
        Some(Slot::Loading) => Some(Load::Loading),
        None => None,
    };
    found.unwrap_or_else(|| {
        request(index);
        Load::Loading
    })
}

/// The line as the voice will need it: its rate, its channels, its length.
fn prepare(entry: &Entry, config: &Config) -> Result<Vec<f32>, String> {
    let audio = wav::read(&entry.path)?;
    let source_seconds = audio.frames() as f64 / f64::from(audio.rate);
    let samples = resample::convert(&audio, entry.rate, entry.channels);
    let (mut samples, how) =
        stretch::fit(samples, entry.channels, entry.rate, entry.frames as usize, config.max_stretch);
    if config.gain != 1.0 {
        for s in &mut samples {
            *s = (*s * config.gain).clamp(-1.0, 1.0);
        }
    }
    let english_seconds = entry.frames as f64 / f64::from(entry.rate);
    match how {
        Fit::StretchedAndCut(_) | Fit::Cut => tracing::warn!(
            id = %entry.id,
            portuguese_s = format_args!("{source_seconds:.2}"),
            english_s = format_args!("{english_seconds:.2}"),
            "dubbing: line too long for its English timing, its end is cut"
        ),
        _ => tracing::debug!(id = %entry.id, fit = ?how, "dubbing: line loaded"),
    }
    Ok(samples)
}
