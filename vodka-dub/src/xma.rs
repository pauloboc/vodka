//! The game's XMA voices (`AcpHal.dll`, which VODKA implements), where its
//! dialogue plays.
//!
//! XMA is not decoded through calls: the game fills 64-byte contexts in a
//! shared array (input packets, an output ring of 256-byte blocks of 16-bit
//! PCM, its read block) and sends commands through the audio coprocessor
//! object's `submit` method: enable a context, disable it, and advance its
//! read block once it has taken blocks from the ring. VODKA decodes enabled
//! contexts on threads of its own into their rings.
//!
//! The mod takes over `AcpHalAllocateShapeContexts` (to know where the
//! contexts are) and `AcpHalCreate`, whose object gets a copy of its method
//! table with `submit` in our hands. Then:
//!
//! * at an enable, the voice is known by the hashes of its first input
//!   packets, which are the game's own file bytes. A voice with Portuguese
//!   audio gets its ring's address (word 7) pointed at a scratch ring of
//!   ours: VODKA decodes the English there, and the game's own ring is
//!   filled with Portuguese samples ahead of its reads, so nothing races the
//!   decoder;
//! * at a read advance, the blocks the game just took are the English,
//!   saved for translation (dump), and every block it has not read yet gets
//!   the Portuguese samples of its place in the line;
//! * at a disable, the ring's address is given back.

use std::collections::HashMap;
use std::ffi::c_void;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::Instant;

use crate::dub::trace::{self, Event};
use crate::dub::{self, Codec, Pcm, Ready, VoiceId};
use crate::patch;
use crate::pe::Image;

pub const DLL: &str = "AcpHal.dll";

const ENABLE_XMA: u32 = 5;
const ENABLE_XMAS: u32 = 6;
const DISABLE_XMA: u32 = 7;
const DISABLE_XMAS: u32 = 8;
const ADVANCE_XMA_READ: u32 = 18;

const CONTEXT_BYTES: usize = 64;
const BLOCK_BYTES: usize = 256;
const BLOCK_SAMPLES: usize = BLOCK_BYTES / 2;
/// The largest ring: the size field has five bits.
const MAX_BLOCKS: usize = 31;
const PACKET_BYTES: usize = 2048;
const SAMPLE_RATES: [u32; 4] = [24_000, 32_000, 44_100, 48_000];
/// Input packets hashed to know a voice by.
const PRINT_PACKETS: usize = 2;

/// The import slots used, offsets in the game image.
pub struct Slots {
    pub create: Option<u32>,
    pub allocate: Option<u32>,
    pub map_apu: Option<u32>,
    pub alloc: Option<u32>,
}

impl Slots {
    pub fn of(image: &Image) -> Self {
        Self {
            create: image.slot(DLL, "AcpHalCreate"),
            allocate: image.slot(DLL, "AcpHalAllocateShapeContexts"),
            map_apu: image.slot(DLL, "ApuMapApuAddress"),
            alloc: image.slot(DLL, "ApuAlloc"),
        }
    }
}

static CREATE: AtomicUsize = AtomicUsize::new(0);
static ALLOCATE: AtomicUsize = AtomicUsize::new(0);
static SUBMIT: AtomicUsize = AtomicUsize::new(0);
/// VODKA's `ApuMapApuAddress` and `ApuAlloc`, called on.
static MAP_APU: AtomicUsize = AtomicUsize::new(0);
static APU_ALLOC: AtomicUsize = AtomicUsize::new(0);
/// The XMA context array and its length.
static ARRAY: AtomicUsize = AtomicUsize::new(0);
static COUNT: AtomicU32 = AtomicU32::new(0);

/// Takes over the bound slots; again later, takes back any bound again.
pub fn install(base: usize, slots: &Slots) {
    patch::take_slot("xma: AcpHalCreate", base, slots.create, create as *const () as usize, &CREATE);
    patch::take_slot(
        "xma: AcpHalAllocateShapeContexts",
        base,
        slots.allocate,
        allocate as *const () as usize,
        &ALLOCATE,
    );
    for (rva, function) in [(slots.map_apu, &MAP_APU), (slots.alloc, &APU_ALLOC)] {
        let Some(rva) = rva else { continue };
        // SAFETY: an aligned import slot of the game image.
        let bound = unsafe { AtomicUsize::from_ptr((base + rva as usize) as *mut usize) }.load(Ordering::Acquire);
        if bound != 0 {
            function.store(bound, Ordering::Release);
        }
    }
}

extern "system" fn allocate(contexts: *mut u8) -> i32 {
    // SAFETY: the function the slot held.
    let original: extern "system" fn(*mut u8) -> i32 = unsafe { std::mem::transmute(ALLOCATE.load(Ordering::Acquire)) };
    let result = original(contexts);
    if result == 0 && !contexts.is_null() {
        // SAFETY: six counts, then six array pointers (packed); XMA is the fifth kind.
        let (count, array) = unsafe {
            ((contexts.add(4 * 4) as *const u32).read_unaligned(), (contexts.add(24 + 4 * 8) as *const usize).read_unaligned())
        };
        ARRAY.store(array, Ordering::Release);
        COUNT.store(count, Ordering::Release);
        tracing::info!(count, "xma: context array allocated");
    }
    result
}

extern "system" fn create(out: *mut *mut usize) -> i32 {
    // SAFETY: the function the slot held.
    let original: extern "system" fn(*mut *mut usize) -> i32 = unsafe { std::mem::transmute(CREATE.load(Ordering::Acquire)) };
    let result = original(out);
    if result != 0 || out.is_null() {
        return result;
    }
    // SAFETY: the object just made: its method table first.
    let object = unsafe { out.read() };
    if object.is_null() {
        return result;
    }
    // SAFETY: as above; the table has six methods, submit the third.
    let mut methods = unsafe {
        let table = object.read() as *const usize;
        std::array::from_fn::<usize, 6, _>(|i| table.add(i).read())
    };
    SUBMIT.store(methods[2], Ordering::Release);
    methods[2] = submit as *const () as usize;
    let ours: &'static [usize; 6] = Box::leak(Box::new(methods));
    // SAFETY: the object's first field, its own memory.
    unsafe { object.write(ours.as_ptr() as usize) };
    tracing::info!("xma: audio coprocessor commands taken over");
    result
}

type Submit = extern "system" fn(*mut c_void, u32, u64, u32, *const u32, u32) -> i32;

extern "system" fn submit(this: *mut c_void, command: u32, id: u64, frame: u32, data: *const u32, notification: u32) -> i32 {
    // SAFETY: the method the table held.
    let original: Submit = unsafe { std::mem::transmute(SUBMIT.load(Ordering::Acquire)) };
    let ours = matches!(command, ENABLE_XMA | ENABLE_XMAS | DISABLE_XMA | DISABLE_XMAS | ADVANCE_XMA_READ)
        && ARRAY.load(Ordering::Acquire) != 0
        && dub::active();
    // SAFETY: the command's data starts with these words.
    let word = |at: usize| (!data.is_null()).then(|| unsafe { data.add(at).read_unaligned() });
    if ours {
        let _ = std::panic::catch_unwind(AssertUnwindSafe(|| before(command, &word)));
    }
    let result = original(this, command, id, frame, data, notification);
    if ours {
        let _ = std::panic::catch_unwind(AssertUnwindSafe(|| after(command, &word)));
    }
    result
}

/// The contexts a command names.
fn targets(command: u32, word: &impl Fn(usize) -> Option<u32>) -> Vec<u32> {
    match command {
        ENABLE_XMAS | DISABLE_XMAS => (0..COUNT.load(Ordering::Acquire))
            .filter(|i| word(*i as usize / 32).unwrap_or(0) & (1 << (i % 32)) != 0)
            .collect(),
        _ => word(0).into_iter().collect(),
    }
}

fn before(command: u32, word: &impl Fn(usize) -> Option<u32>) {
    match command {
        ENABLE_XMA | ENABLE_XMAS => targets(command, word).into_iter().for_each(start),
        ADVANCE_XMA_READ => taken(word(0).unwrap_or(u32::MAX), word(1).unwrap_or(0)),
        _ => {}
    }
}

fn after(command: u32, word: &impl Fn(usize) -> Option<u32>) {
    match command {
        DISABLE_XMA | DISABLE_XMAS => targets(command, word).into_iter().for_each(end),
        ADVANCE_XMA_READ => advanced(word(0).unwrap_or(u32::MAX), word(1).unwrap_or(0)),
        _ => {}
    }
}

// A context's words in the game's memory.

fn cell(index: u32, word: usize) -> Option<&'static AtomicU32> {
    let array = ARRAY.load(Ordering::Acquire);
    (array != 0 && index < COUNT.load(Ordering::Acquire)).then(|| {
        // SAFETY: an aligned word of a context in the live array.
        unsafe { AtomicU32::from_ptr((array + index as usize * CONTEXT_BYTES + word * 4) as *mut u32) }
    })
}

fn get(index: u32, word: usize) -> u32 {
    cell(index, word).map_or(0, |c| c.load(Ordering::Acquire))
}

/// What a context's words say about its voice.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Shape {
    blocks: u32,
    channels: usize,
    rate: u32,
    loops: u32,
    /// The input decoding starts from: its device address and packets.
    input: u32,
    packets: u32,
    ring: u32,
}

impl Shape {
    fn parse(w: [u32; 10]) -> Self {
        let valid = (w[0] >> 20) & 3;
        let mut current = w[4] >> 31;
        if valid & (1 << current) == 0 {
            current = 1 - current;
        }
        let (input, packets) = match current {
            0 => (w[5], w[0] & 0xfff),
            _ => (w[6], w[1] & 0xfff),
        };
        Self {
            blocks: (w[0] >> 22) & 31,
            channels: 1 + ((w[1] >> 29) & 1) as usize,
            rate: SAMPLE_RATES[((w[1] >> 27) & 3) as usize],
            loops: (w[0] >> 12) & 0xff,
            input: input & !0x7ff,
            packets: if valid == 0 { 0 } else { packets },
            ring: w[7],
        }
    }
}

/// The host address of a device address; 0 outside VODKA's audio heap.
fn host(apu: u32) -> usize {
    let f = MAP_APU.load(Ordering::Acquire);
    if f == 0 || apu == 0 {
        return 0;
    }
    // SAFETY: VODKA's `ApuMapApuAddress`.
    let map: extern "system" fn(u32) -> *mut c_void = unsafe { std::mem::transmute(f) };
    map(apu) as usize
}

// Voices.

enum Plan {
    English,
    /// Muted until the Portuguese audio is ready.
    Waiting(u32),
    Dubbing(u32, Arc<Vec<f32>>),
}

impl Plan {
    fn name(&self) -> &'static str {
        match self {
            Self::English => "english",
            Self::Waiting(_) => "waiting",
            Self::Dubbing(..) => "dubbed",
        }
    }
}

struct Voice {
    shape: Shape,
    prints: Vec<u64>,
    /// The game's ring.
    ring: usize,
    /// The scratch ring VODKA decodes into while the voice is redirected.
    scratch: Option<(u32, usize)>,
    /// Samples (all channels) the game has taken.
    taken: u64,
    capture: Option<dub::Capture>,
    plan: Plan,
    since: Instant,
}

static VOICES: LazyLock<Mutex<HashMap<u32, Voice>>> = LazyLock::new(Mutex::default);
/// A scratch ring per context, made once: device address and host address.
static SCRATCH: LazyLock<Mutex<HashMap<u32, (u32, usize)>>> = LazyLock::new(Mutex::default);
static FIRST: AtomicU32 = AtomicU32::new(0);

fn voices() -> MutexGuard<'static, HashMap<u32, Voice>> {
    VOICES.lock().unwrap_or_else(|e| e.into_inner())
}

/// A context is about to be enabled (before VODKA sees the command).
fn start(index: u32) {
    let old = voices().remove(&index);
    if let Some(old) = old {
        finish(index, old, true);
    }
    let shape = Shape::parse(std::array::from_fn(|w| get(index, w)));
    let ring = host(shape.ring);
    if shape.blocks == 0 || ring == 0 {
        return;
    }
    let prints = prints(shape.input, shape.packets);
    if FIRST.fetch_add(1, Ordering::Relaxed) == 0 {
        tracing::info!(index, prints = prints.len(), "xma: first voice seen");
    }
    // Looping voices are music and ambience, never a line.
    let line = shape.loops == 0 && !prints.is_empty();
    let mut plan = Plan::English;
    if line && let Some(entry) = dub::line_for(&prints, shape.rate, shape.channels) {
        plan = match dub::line_audio(entry) {
            Ready::Now(audio) => Plan::Dubbing(entry, audio),
            Ready::Later => Plan::Waiting(entry),
            Ready::Never => Plan::English,
        };
    }
    let capture =
        (line && matches!(plan, Plan::English) && dub::dumping(Codec::Xma, shape.channels)).then(|| dub::new_capture(shape.rate, shape.channels));
    let mut voice = Voice { shape, prints, ring, scratch: None, taken: 0, capture, plan, since: Instant::now() };
    if !matches!(voice.plan, Plan::English) {
        redirect(index, &mut voice);
    }
    if trace::enabled() {
        let line = match &voice.plan {
            Plan::Waiting(e) | Plan::Dubbing(e, _) => dub::line_name(*e),
            Plan::English => String::new(),
        };
        Event::new("xma_start")
            .num("index", index)
            .num("rate", shape.rate)
            .num("channels", shape.channels)
            .num("loops", shape.loops)
            .num("blocks", shape.blocks)
            .num("packets", shape.packets)
            .str("prints", &prints_text(&voice.prints))
            .str("plan", voice.plan.name())
            .str("line", &line)
            .send();
    }
    voices().insert(index, voice);
}

/// Hashes of a voice's first input packets.
fn prints(input: u32, packets: u32) -> Vec<u64> {
    let at = host(input);
    if at == 0 {
        return Vec::new();
    }
    (0..(packets as usize).min(PRINT_PACKETS))
        .map(|i| {
            // SAFETY: the input the game named, `packets` whole packets in VODKA's heap.
            let packet = unsafe { std::slice::from_raw_parts((at + i * PACKET_BYTES) as *const u8, PACKET_BYTES) };
            dub::print(packet)
        })
        .collect()
}

fn prints_text(prints: &[u64]) -> String {
    prints.iter().map(|p| format!("{p:016x}")).collect::<Vec<_>>().join(",")
}

/// Points the context at a scratch ring and fills the game's ring ahead.
fn redirect(index: u32, voice: &mut Voice) {
    let Some(scratch) = scratch(index) else {
        voice.plan = Plan::English;
        return;
    };
    let Some(word) = cell(index, 7) else { return };
    word.store(scratch.0, Ordering::Release);
    voice.scratch = Some(scratch);
    write_ahead(index, voice);
}

/// Gives the context its own ring back, with what VODKA already decoded
/// into the scratch ring and the game has not read.
fn restore(index: u32, voice: &mut Voice) {
    let Some((apu, at)) = voice.scratch.take() else { return };
    if let Some(word) = cell(index, 7)
        && word.compare_exchange(apu, voice.shape.ring, Ordering::AcqRel, Ordering::Acquire).is_ok()
    {
        let blocks = voice.shape.blocks as usize;
        let read = (get(index, 9) & 31) as usize % blocks;
        let write = ((get(index, 0) >> 27) & 31) as usize % blocks;
        let full = (get(index, 1) >> 31) & 1 == 0;
        for k in 0..unread(read, write, full, blocks) {
            let b = (read + k) % blocks;
            // SAFETY: block b of both rings, each `blocks` blocks long.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    (at + b * BLOCK_BYTES) as *const u8,
                    (voice.ring + b * BLOCK_BYTES) as *mut u8,
                    BLOCK_BYTES,
                );
            }
        }
    }
}

/// Blocks published and not read yet.
fn unread(read: usize, write: usize, full: bool, blocks: usize) -> usize {
    match (write + blocks - read) % blocks {
        0 if full => blocks,
        n => n,
    }
}

fn scratch(index: u32) -> Option<(u32, usize)> {
    let mut rings = SCRATCH.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(&ring) = rings.get(&index) {
        return Some(ring);
    }
    let f = APU_ALLOC.load(Ordering::Acquire);
    if f == 0 {
        return None;
    }
    // SAFETY: VODKA's `ApuAlloc(out, apu, size, align, flags)`.
    let alloc: extern "system" fn(*mut *mut c_void, *mut u32, u32, u32, u32) -> i32 = unsafe { std::mem::transmute(f) };
    let mut at = std::ptr::null_mut();
    let mut apu = 0u32;
    if alloc(&mut at, &mut apu, (MAX_BLOCKS * BLOCK_BYTES) as u32, 256, 0) != 0 || at.is_null() || apu == 0 {
        tracing::warn!(index, "xma: no scratch ring, the voice stays in English");
        return None;
    }
    rings.insert(index, (apu, at as usize));
    Some((apu, at as usize))
}

/// Every block the game has not read gets the samples of its place in the
/// line (silence while waiting, and past the line's end).
fn write_ahead(index: u32, voice: &Voice) {
    let audio = match &voice.plan {
        Plan::Dubbing(_, audio) => Some(audio.as_slice()),
        Plan::Waiting(_) => None,
        Plan::English => return,
    };
    let blocks = voice.shape.blocks as usize;
    let read = (get(index, 9) & 31) as usize % blocks;
    // SAFETY: the game's ring, `blocks` blocks of VODKA's heap.
    let ring = unsafe { std::slice::from_raw_parts_mut(voice.ring as *mut u8, blocks * BLOCK_BYTES) };
    fill(ring, read, voice.taken as usize, audio);
}

/// Fills a ring from block `read` on with `audio` from sample `taken`.
fn fill(ring: &mut [u8], read: usize, taken: usize, audio: Option<&[f32]>) {
    let blocks = ring.len() / BLOCK_BYTES;
    for k in 0..blocks {
        let block = (read + k) % blocks;
        let at = taken + k * BLOCK_SAMPLES;
        for i in 0..BLOCK_SAMPLES {
            let sample = audio.and_then(|a| a.get(at + i)).map_or(0, |&s| dub::to_i16(s));
            let o = block * BLOCK_BYTES + i * 2;
            ring[o..o + 2].copy_from_slice(&sample.to_le_bytes());
        }
    }
}

/// The game took `blocks` blocks (before VODKA moves its read block on):
/// those are the English samples, kept for the dump.
fn taken(index: u32, blocks: u32) {
    let mut voices = voices();
    let Some(voice) = voices.get_mut(&index) else { return };
    let Some(capture) = &mut voice.capture else { return };
    let size = voice.shape.blocks as usize;
    let count = (blocks as usize).min(size);
    let read = (get(index, 9) & 31) as usize % size;
    let mut samples = Vec::with_capacity(count * BLOCK_SAMPLES);
    for k in 0..count {
        let block = (read + k) % size;
        // SAFETY: block `block` of the game's ring.
        let bytes = unsafe { std::slice::from_raw_parts((voice.ring + block * BLOCK_BYTES) as *const u8, BLOCK_BYTES) };
        samples.extend(bytes.as_chunks::<2>().0.iter().map(|&b| i16::from_le_bytes(b)));
    }
    capture.push(&Pcm::I16(&mut samples));
}

/// VODKA moved the read block on (and may have refilled the ring).
fn advanced(index: u32, blocks: u32) {
    let mut voices = voices();
    let Some(voice) = voices.get_mut(&index) else { return };
    voice.taken += u64::from(blocks) * BLOCK_SAMPLES as u64;
    if let Plan::Waiting(entry) = voice.plan {
        match dub::line_audio(entry) {
            Ready::Now(audio) => voice.plan = Plan::Dubbing(entry, audio),
            Ready::Later if voice.taken / voice.shape.channels as u64 <= dub::wait_frames(voice.shape.rate) => {}
            _ => {
                tracing::debug!(index, id = %dub::line_name(entry), "xma: line not ready in time, kept in English");
                voice.plan = Plan::English;
                restore(index, voice);
            }
        }
    }
    write_ahead(index, voice);
}

/// The context was disabled.
fn end(index: u32) {
    let voice = voices().remove(&index);
    if let Some(voice) = voice {
        finish(index, voice, false);
    }
}

fn finish(index: u32, mut voice: Voice, restarted: bool) {
    restore(index, &mut voice);
    let outcome = match voice.capture.take() {
        Some(capture) => dub::finish_capture(VoiceId::xma(index as usize), capture, &voice.prints),
        None => voice.plan.name(),
    };
    if trace::enabled() {
        Event::new("xma_end")
            .num("index", index)
            .num("frames", voice.taken / voice.shape.channels as u64)
            .float("ms", voice.since.elapsed().as_secs_f64() * 1000.0)
            .str("outcome", outcome)
            .str("restarted", if restarted { "1" } else { "0" })
            .send();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_context() {
        let mut w = [0u32; 10];
        w[0] = 12 | (1 << 20) | (8 << 22);
        w[1] = 5 | (3 << 27) | (1 << 29);
        w[5] = 0x0012_3456;
        w[6] = 0x0099_0000;
        w[7] = 0x0004_0000;
        let s = Shape::parse(w);
        assert_eq!((s.blocks, s.channels, s.rate, s.loops), (8, 2, 48_000, 0));
        assert_eq!((s.input, s.packets, s.ring), (0x0012_3000, 12, 0x0004_0000));
        // Input 0 not valid: decoding starts from input 1.
        w[0] = 12 | (2 << 20) | (8 << 22) | (255 << 12);
        let s = Shape::parse(w);
        assert_eq!((s.input, s.packets, s.loops), (0x0099_0000, 5, 255));
    }

    #[test]
    fn counts_unread_blocks() {
        assert_eq!(unread(2, 5, false, 8), 3);
        assert_eq!(unread(6, 1, false, 8), 3);
        assert_eq!(unread(4, 4, false, 8), 0);
        assert_eq!(unread(4, 4, true, 8), 8);
    }

    #[test]
    fn fills_from_the_read_block() {
        let mut ring = vec![0xAAu8; 2 * BLOCK_BYTES];
        let audio: Vec<f32> = (0..BLOCK_SAMPLES * 3).map(|i| if i < BLOCK_SAMPLES * 2 { 0.5 } else { -0.5 }).collect();
        // The game reads block 1 next, at sample 128 of the line.
        fill(&mut ring, 1, BLOCK_SAMPLES, Some(&audio));
        let at = |block: usize| i16::from_le_bytes([ring[block * BLOCK_BYTES], ring[block * BLOCK_BYTES + 1]]);
        assert_eq!(at(1), dub::to_i16(0.5));
        assert_eq!(at(0), dub::to_i16(-0.5));
        // Silence while waiting.
        fill(&mut ring, 0, 0, None);
        assert!(ring.iter().all(|&b| b == 0));
    }
}
