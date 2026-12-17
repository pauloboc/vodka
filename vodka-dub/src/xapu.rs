//! The game's Opus decoder calls (`xapu.dll`, which VODKA implements),
//! taken over through the game's import slots.
//!
//! Every command the game queues gives one result, dequeued in submission
//! order, echoing the command's kind and stream; a decode result also
//! carries the encoded packet and the decoded float samples, still in the
//! game's memory. Dequeuing is therefore the one place needed: a voice
//! starts at an activate or reset result, stops at a deactivate, and each
//! decode result's samples are handed to [`crate::dub`] (which may write
//! Portuguese samples in their place) before the game reads them.
//! `XApuConnect` gives a connection's options (planar stereo) and
//! `XApuDisconnect` its end; a connection made before the mod attached is
//! taken as interleaved.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex};

use crate::dub::{self, Codec, Pcm, VoiceId};
use crate::patch;
use crate::pe::Image;

pub const DLL: &str = "xapu.dll";

const ACTIVATE: u32 = 1;
const DEACTIVATE: u32 = 2;
const PROCESS: u32 = 3;
const RESET: u32 = 5;
/// Connect option: stereo output as two planes, left then right.
const DEINTERLEAVED: u32 = 4;

static DEQUEUE: AtomicUsize = AtomicUsize::new(0);
static CONNECT: AtomicUsize = AtomicUsize::new(0);
static DISCONNECT: AtomicUsize = AtomicUsize::new(0);

/// Each connection's options, from `XApuConnect`.
static OPTIONS: LazyLock<Mutex<HashMap<usize, u32>>> = LazyLock::new(Mutex::default);

fn options(handle: usize) -> Option<u32> {
    OPTIONS.lock().unwrap_or_else(|e| e.into_inner()).get(&handle).copied()
}

/// The import slots of the three functions, offsets in the game image.
pub struct Slots {
    pub dequeue: Option<u32>,
    pub connect: Option<u32>,
    pub disconnect: Option<u32>,
}

impl Slots {
    pub fn of(image: &Image) -> Self {
        Self {
            dequeue: image.slot(DLL, "XApuDequeueResult"),
            connect: image.slot(DLL, "XApuConnect"),
            disconnect: image.slot(DLL, "XApuDisconnect"),
        }
    }
}

/// Takes over the bound slots of a game image mapped at `base`. Calling it
/// again takes back any slot that was bound again since, and leaves the
/// others alone.
pub fn install(base: usize, slots: &Slots) {
    let hooks: [(&str, Option<u32>, usize, &AtomicUsize); 3] = [
        ("XApuConnect", slots.connect, connect as *const () as usize, &CONNECT),
        ("XApuDisconnect", slots.disconnect, disconnect as *const () as usize, &DISCONNECT),
        ("XApuDequeueResult", slots.dequeue, dequeue as *const () as usize, &DEQUEUE),
    ];
    for (name, rva, hook, original) in hooks {
        let Some(rva) = rva else {
            if original.load(Ordering::Acquire) == 0 && !WARNED.swap(true, Ordering::AcqRel) {
                tracing::warn!("xapu: the game imports no {name}");
            }
            continue;
        };
        let slot = base + rva as usize;
        // The original first, so a call racing the swap finds it.
        // SAFETY: an aligned import slot of the game image.
        let bound = unsafe { AtomicUsize::from_ptr(slot as *mut usize) }.load(Ordering::Acquire);
        if bound == hook || bound == 0 {
            continue;
        }
        let again = original.load(Ordering::Acquire) != 0;
        original.store(bound, Ordering::Release);
        // SAFETY: as above.
        match unsafe { patch::swap_slot(slot, hook) } {
            Ok(previous) => {
                if previous != bound && previous != hook {
                    original.store(previous, Ordering::Release);
                }
                if again {
                    tracing::warn!("xapu: {name} was bound again, taken back (slot title+{rva:#x})");
                } else {
                    tracing::info!("xapu: {name} taken over (slot title+{rva:#x})");
                }
            }
            Err(e) => tracing::warn!("xapu: {name} not taken over: {e}"),
        }
    }
}

static WARNED: AtomicBool = AtomicBool::new(false);
/// Whether a decoder result has passed through the mod yet, for the log.
static SEEN: AtomicBool = AtomicBool::new(false);

extern "system" fn connect(input: *const u8, output: *mut u8, handle: *mut usize) -> i32 {
    // SAFETY: the function the slot held.
    let original: extern "system" fn(*const u8, *mut u8, *mut usize) -> i32 =
        unsafe { std::mem::transmute(CONNECT.load(Ordering::Acquire)) };
    let result = original(input, output, handle);
    if result == 0 && !input.is_null() && !handle.is_null() {
        // SAFETY: the connect input (options at +20) and the handle it wrote.
        let (options, handle) = unsafe { ((input.add(20) as *const u32).read_unaligned(), handle.read()) };
        OPTIONS.lock().unwrap_or_else(|e| e.into_inner()).insert(handle, options);
    }
    result
}

extern "system" fn disconnect(handle: usize) -> i32 {
    // SAFETY: the function the slot held.
    let original: extern "system" fn(usize) -> i32 = unsafe { std::mem::transmute(DISCONNECT.load(Ordering::Acquire)) };
    let result = original(handle);
    let _ = std::panic::catch_unwind(|| {
        dub::owner_gone(Codec::Opus, handle);
        OPTIONS.lock().unwrap_or_else(|e| e.into_inner()).remove(&handle);
    });
    result
}

extern "system" fn dequeue(handle: usize, out: *mut u8) -> i32 {
    // SAFETY: the function the slot held.
    let original: extern "system" fn(usize, *mut u8) -> i32 = unsafe { std::mem::transmute(DEQUEUE.load(Ordering::Acquire)) };
    let result = original(handle, out);
    if result == 0 && !out.is_null() {
        // SAFETY: the result the decoder just wrote (80 bytes).
        let bytes = unsafe { std::slice::from_raw_parts(out as *const u8, RESULT_BYTES) };
        let parsed = ApuResult::parse(bytes);
        let _ = std::panic::catch_unwind(|| on_result(handle, parsed));
    }
    result
}

/// The decoder's result record (packed).
pub const RESULT_BYTES: usize = 80;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ApuResult {
    pub kind: u32,
    pub stream: u32,
    pub error: i32,
    pub frames: u32,
    pub output_length: u32,
    pub output: usize,
    pub input_length: u32,
    pub input: usize,
}

impl ApuResult {
    pub fn parse(b: &[u8]) -> Self {
        let u32_at = |at: usize| u32::from_le_bytes(b[at..at + 4].try_into().unwrap());
        let u64_at = |at: usize| u64::from_le_bytes(b[at..at + 8].try_into().unwrap());
        Self {
            kind: u32_at(0),
            stream: u32_at(4),
            error: u32_at(44) as i32,
            frames: u32_at(48),
            output_length: u32_at(52),
            output: u64_at(56) as usize,
            input_length: u32_at(68),
            input: u64_at(72) as usize,
        }
    }

    /// Channels of a decode result: its bytes per frame over 4.
    pub fn channels(&self) -> usize {
        if self.frames == 0 {
            return 0;
        }
        (self.output_length / self.frames / 4) as usize
    }
}

fn on_result(handle: usize, r: ApuResult) {
    if !dub::active() {
        return;
    }
    if !SEEN.swap(true, Ordering::Relaxed) {
        tracing::info!(kind = r.kind, stream = r.stream, "xapu: first decoder result seen");
    }
    let voice = VoiceId::opus(handle, r.stream);
    match r.kind {
        ACTIVATE | RESET if r.error == 0 => dub::voice_start(voice),
        DEACTIVATE => dub::voice_end(voice),
        PROCESS if r.error == 0 && r.frames > 0 && r.output != 0 && r.input != 0 => {
            let channels = r.channels();
            if !(1..=2).contains(&channels) {
                return;
            }
            let planar = channels == 2 && options(handle).is_some_and(|o| o & DEINTERLEAVED != 0);
            let frames = r.frames as usize;
            // SAFETY: the packet and the output the result points at, in the
            // connection's memory, which the game reads only after this returns.
            let (packet, output) = unsafe {
                (
                    std::slice::from_raw_parts(r.input as *const u8, r.input_length as usize),
                    std::slice::from_raw_parts_mut(r.output as *mut u8, frames * channels * 4),
                )
            };
            let mut pcm = read_samples(output, frames, channels, planar);
            dub::voice_packet(voice, packet, 48_000, channels, Pcm::F32(&mut pcm));
            // Dump dubs the lines it already has too.
            if matches!(dub::mode(), dub::Mode::Dub | dub::Mode::Dump) {
                write_samples(output, &pcm, frames, channels, planar);
            }
        }
        _ => {}
    }
}

/// Interleaved samples from the output bytes (possibly unaligned).
pub fn read_samples(output: &[u8], frames: usize, channels: usize, planar: bool) -> Vec<f32> {
    let at = |i: usize| f32::from_le_bytes(output[i * 4..i * 4 + 4].try_into().unwrap());
    let mut pcm = Vec::with_capacity(frames * channels);
    for f in 0..frames {
        for c in 0..channels {
            pcm.push(at(if planar { c * frames + f } else { f * channels + c }));
        }
    }
    pcm
}

pub fn write_samples(output: &mut [u8], pcm: &[f32], frames: usize, channels: usize, planar: bool) {
    for f in 0..frames {
        for c in 0..channels {
            let i = if planar { c * frames + f } else { f * channels + c };
            output[i * 4..i * 4 + 4].copy_from_slice(&pcm[f * channels + c].to_le_bytes());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_result() {
        let mut b = [0u8; RESULT_BYTES];
        b[0..4].copy_from_slice(&PROCESS.to_le_bytes());
        b[4..8].copy_from_slice(&7u32.to_le_bytes());
        b[48..52].copy_from_slice(&960u32.to_le_bytes());
        b[52..56].copy_from_slice(&(960u32 * 4 * 2).to_le_bytes());
        b[56..64].copy_from_slice(&0x1234_5678u64.to_le_bytes());
        b[68..72].copy_from_slice(&40u32.to_le_bytes());
        b[72..80].copy_from_slice(&0xABCDu64.to_le_bytes());
        let r = ApuResult::parse(&b);
        assert_eq!((r.kind, r.stream, r.error, r.frames), (PROCESS, 7, 0, 960));
        assert_eq!((r.output, r.input, r.input_length), (0x1234_5678, 0xABCD, 40));
        assert_eq!(r.channels(), 2);
    }

    #[test]
    fn takes_slots_back_when_bound_again() {
        let slot = Box::leak(Box::new(AtomicUsize::new(0)));
        let base = slot as *const AtomicUsize as usize;
        let slots = Slots { dequeue: Some(0), connect: None, disconnect: None };
        let hook = dequeue as *const () as usize;
        // Not bound yet: left alone.
        install(base, &slots);
        assert_eq!(slot.load(Ordering::Acquire), 0);
        slot.store(0x1111, Ordering::Release);
        install(base, &slots);
        assert_eq!((slot.load(Ordering::Acquire), DEQUEUE.load(Ordering::Acquire)), (hook, 0x1111));
        // Already ours: nothing changes.
        install(base, &slots);
        assert_eq!(DEQUEUE.load(Ordering::Acquire), 0x1111);
        // Bound again: taken back, calling on the new function.
        slot.store(0x2222, Ordering::Release);
        install(base, &slots);
        assert_eq!((slot.load(Ordering::Acquire), DEQUEUE.load(Ordering::Acquire)), (hook, 0x2222));
    }

    #[test]
    fn planar_round_trip() {
        let frames = 3;
        let planar: Vec<f32> = vec![1.0, 2.0, 3.0, -1.0, -2.0, -3.0];
        let mut bytes: Vec<u8> = planar.iter().flat_map(|s| s.to_le_bytes()).collect();
        let pcm = read_samples(&bytes, frames, 2, true);
        assert_eq!(pcm, vec![1.0, -1.0, 2.0, -2.0, 3.0, -3.0]);
        let doubled: Vec<f32> = pcm.iter().map(|s| s * 2.0).collect();
        write_samples(&mut bytes, &doubled, frames, 2, true);
        assert_eq!(read_samples(&bytes, frames, 2, false), vec![2.0, 4.0, 6.0, -2.0, -4.0, -6.0]);
    }
}
