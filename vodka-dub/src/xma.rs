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
//! The game plays a sound in chunks of a ring's worth, each its own enable
//! and disable, the next starting where the last stopped; the chunks of one
//! input make a line. Then:
//!
//! * at a line's first enable, it is known by the hashes of the input
//!   packets it starts from, which are the game's own file bytes. While a
//!   line with Portuguese audio plays, each chunk's ring address (word 7) is
//!   pointed at a scratch ring of ours: VODKA decodes the English there, and
//!   the game's own ring is filled with Portuguese samples ahead of its
//!   reads, so nothing races the decoder;
//! * at a read advance, the blocks the game just took are the English,
//!   saved for translation (dump) once the line is over, and every block it
//!   has not read yet gets the Portuguese samples of its place in the line;
//! * at a disable, the ring's address is given back.

use std::collections::HashMap;
use std::ffi::c_void;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::dub::trace::{self, Event};
use crate::dub::{self, Codec, Pcm, Ready, VoiceId};
use crate::{patch, xma_frames};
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
/// Input packets hashed to know a line by.
const PRINT_PACKETS: usize = 2;
/// The read position's bits in word 2.
const READ_BITS: u32 = (1 << 26) - 1;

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
        && dub::handles(Codec::Xma);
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
    /// Both inputs' addresses.
    inputs: [u32; 2],
    /// Where decoding starts in the input, in bits, and the subframes
    /// (128 samples) it skips there.
    read_bit: u32,
    skip: u32,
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
            inputs: [w[5] & !0x7ff, w[6] & !0x7ff],
            read_bit: w[2] & READ_BITS,
            skip: (w[1] >> 24) & 7,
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

// Lines.
//
// The game does not play a sound in one enable. Every mixer tick (about
// 16 ms) it enables a context at the next read position of the input,
// takes a ring's worth (about 90 ms) and disables it; of that it uses about
// one frame (512 samples), and the next chunk starts one frame on, with the
// subframes to skip at the start (word 1) for the samples in between. After
// a start it may enable several chunks at once, a frame apart, and a sound
// played twice at once gives two chunks at each position.
//
// A line is every chunk of one input while it keeps coming: each chunk's
// place in the line comes from the frames between the line's first read
// position and its own, so chunks out of order or twice over still land in
// the right place. The other input buffer goes on from where the first ends.

/// How long a line may go without a chunk before it is over.
const GAP: Duration = Duration::from_millis(1500);
/// How far past where decoding stood a chunk may start and still belong.
const SLACK_BITS: u32 = (PACKET_BYTES * 8) as u32;
/// A frame's size in bits when counting fails: an estimate, traced as such.
const FRAME_BITS_GUESS: u64 = 740;
const SUBFRAME_SAMPLES: u64 = 128;

enum Plan {
    English,
    /// Silenced for good (`mute`).
    Muted,
    /// Muted until the Portuguese audio is ready.
    Waiting(u32),
    Dubbing(u32, Arc<Vec<f32>>),
}

impl Plan {
    fn name(&self) -> &'static str {
        match self {
            Self::English => "english",
            Self::Muted => "muted",
            Self::Waiting(_) => "waiting",
            Self::Dubbing(..) => "dubbed",
        }
    }
}

/// One input buffer of a line: from `bit` (skipping `skip` subframes) on,
/// it holds the line from frame `at` (per channel).
#[derive(Clone, Copy, Debug)]
struct Segment {
    input: u32,
    packets: u32,
    bit: u32,
    skip: u32,
    at: u64,
    /// The furthest frame start counted, and frames to it from `bit`.
    counted: (u32, u64),
}

impl Segment {
    fn new(shape: &Shape, at: u64) -> Self {
        Self { input: shape.input, packets: shape.packets, bit: shape.read_bit, skip: shape.skip, at, counted: (shape.read_bit, 0) }
    }

    /// Where a chunk starting at `bit` (skipping `skip`) is in the line,
    /// and whether the frames were counted rather than guessed.
    fn place(&mut self, bit: u32, skip: u32) -> (u64, bool) {
        let (from, before) = if bit >= self.counted.0 { self.counted } else { (self.bit, 0) };
        let at = host(self.input);
        let counted = (at != 0 || bit == from)
            .then(|| {
                if bit == from {
                    return Some(0);
                }
                // SAFETY: the input the game named, `packets` whole packets in VODKA's heap.
                let buf = unsafe { std::slice::from_raw_parts(at as *const u8, self.packets as usize * PACKET_BYTES) };
                xma_frames::between(buf, from, bit)
            })
            .flatten();
        let (frames, exact) = match counted {
            Some(n) => {
                if bit >= self.counted.0 {
                    self.counted = (bit, before + n);
                }
                (before + n, true)
            }
            None => (before + (u64::from(bit - from) + FRAME_BITS_GUESS / 2) / FRAME_BITS_GUESS, false),
        };
        let samples = (self.at + frames * xma_frames::FRAME_SAMPLES + u64::from(skip) * SUBFRAME_SAMPLES)
            .saturating_sub(u64::from(self.skip) * SUBFRAME_SAMPLES);
        (samples, exact)
    }
}

struct Line {
    rate: u32,
    channels: usize,
    /// Both inputs of its last chunk.
    inputs: [u32; 2],
    segment: Segment,
    /// The furthest a chunk started, in bits of the segment's input (and
    /// where decoding stood at its end), and in frames of the line.
    max_bit: u32,
    max_at: u64,
    start_bit: u32,
    prints: Vec<u64>,
    /// Frames (per channel) captured so far.
    written: u64,
    capture: Option<dub::Capture>,
    plan: Plan,
    chunks: u32,
    guessed: u32,
    first: Instant,
    last: Instant,
    /// Its chunks playing now.
    playing: u32,
}

impl Line {
    /// Whether a chunk about to start belongs to this line.
    fn takes(&self, shape: &Shape, now: Instant) -> bool {
        let fits = if shape.input == self.segment.input {
            shape.read_bit >= self.segment.bit && shape.read_bit <= self.max_bit.saturating_add(SLACK_BITS)
        } else {
            // On to the other input buffer.
            self.inputs.contains(&shape.input)
        };
        (self.playing > 0 || now.saturating_duration_since(self.last) < GAP)
            && (self.rate, self.channels) == (shape.rate, shape.channels)
            && fits
    }

    /// A chunk of this line starts: its place in the line.
    fn place(&mut self, shape: &Shape) -> (u64, bool) {
        if shape.input != self.segment.input {
            // The first buffer was used up about a frame past its last chunk.
            self.segment = Segment::new(shape, self.max_at + xma_frames::FRAME_SAMPLES);
            self.max_bit = shape.read_bit;
        }
        let placed = self.segment.place(shape.read_bit, shape.skip);
        self.max_bit = self.max_bit.max(shape.read_bit);
        self.max_at = self.max_at.max(placed.0);
        self.inputs = shape.inputs;
        self.chunks += 1;
        self.guessed += u32::from(!placed.1);
        placed
    }
}

/// A context's chunk of a line.
struct Chunk {
    line: u64,
    shape: Shape,
    /// Its first sample's place in the line, frames per channel.
    at: u64,
    /// The game's ring.
    ring: usize,
    /// The scratch ring VODKA decodes into while the chunk is redirected.
    scratch: Option<(u32, usize)>,
    /// Samples (all channels) the game has taken.
    taken: u64,
    since: Instant,
}

impl Chunk {
    /// Where the next sample the game reads is in the line, in samples.
    fn position(&self) -> usize {
        (self.at * self.shape.channels as u64 + self.taken) as usize
    }
}

#[derive(Default)]
struct State {
    chunks: HashMap<u32, Chunk>,
    lines: HashMap<u64, Line>,
    next: u64,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(Mutex::default);
/// A scratch ring per context, made once: device address and host address.
static SCRATCH: LazyLock<Mutex<HashMap<u32, (u32, usize)>>> = LazyLock::new(Mutex::default);
static FIRST: AtomicU32 = AtomicU32::new(0);

fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// A context is about to be enabled (before VODKA sees the command).
fn start(index: u32) {
    let now = Instant::now();
    let mut guard = state();
    let st = &mut *guard;
    if let Some(old) = st.chunks.remove(&index) {
        end_chunk(&mut st.lines, index, old, true);
    }
    close_stale(&mut st.lines, now);
    let words: [u32; 10] = std::array::from_fn(|w| get(index, w));
    let shape = Shape::parse(words);
    let ring = host(shape.ring);
    if shape.blocks == 0 || ring == 0 || shape.packets == 0 {
        return;
    }
    // The line that has played longest, if several could take it.
    let found = st.lines.iter().filter(|(_, l)| l.takes(&shape, now)).min_by_key(|(_, l)| l.first).map(|(&id, _)| id);
    let (id, new) = match found {
        Some(id) => (id, false),
        None => {
            st.next += 1;
            st.lines.insert(st.next, new_line(&shape, now));
            (st.next, true)
        }
    };
    let Some(line) = st.lines.get_mut(&id) else { return };
    let (at, exact) = line.place(&shape);
    line.playing += 1;
    line.last = now;
    let mut chunk = Chunk { line: id, shape, at, ring, scratch: None, taken: 0, since: now };
    if !matches!(line.plan, Plan::English) {
        redirect(index, &mut chunk, line);
    }
    if trace::enabled() {
        let mut e = Event::new("xma_start")
            .num("index", index)
            .num("line", id)
            .str("new", if new { "1" } else { "0" })
            .num("read_bit", shape.read_bit)
            .num("skip", shape.skip)
            .str("input", &format!("{:08x}", shape.input))
            .num("packets", shape.packets)
            .num("at", at)
            .str("exact", if exact { "1" } else { "0" });
        if new {
            let name = match &line.plan {
                Plan::Waiting(e) | Plan::Dubbing(e, _) => dub::line_name(*e),
                Plan::English | Plan::Muted => String::new(),
            };
            e = e
                .num("rate", shape.rate)
                .num("channels", shape.channels)
                .num("loops", shape.loops)
                .num("blocks", shape.blocks)
                .str("words", &words.iter().map(|w| format!("{w:08x}")).collect::<Vec<_>>().join(" "))
                .str("prints", &prints_text(&line.prints))
                .str("plan", line.plan.name())
                .str("name", &name);
        }
        e.send();
    }
    st.chunks.insert(index, chunk);
}

fn new_line(shape: &Shape, now: Instant) -> Line {
    let prints = prints(shape);
    if FIRST.fetch_add(1, Ordering::Relaxed) == 0 {
        tracing::info!(prints = prints.len(), "xma: first line seen");
    }
    // Looping voices are music and ambience, never a line.
    let speech = shape.loops == 0 && !prints.is_empty();
    let mut plan = if dub::muted(Codec::Xma) { Plan::Muted } else { Plan::English };
    if speech && matches!(plan, Plan::English) && let Some(entry) = dub::line_for(&prints, shape.rate, shape.channels) {
        plan = match dub::line_audio(entry) {
            Ready::Now(audio) => Plan::Dubbing(entry, audio),
            Ready::Later => Plan::Waiting(entry),
            Ready::Never => Plan::English,
        };
    }
    let capture = (speech && matches!(plan, Plan::English) && dub::dumping(Codec::Xma, shape.channels))
        .then(|| dub::new_capture(shape.rate, shape.channels));
    Line {
        rate: shape.rate,
        channels: shape.channels,
        inputs: shape.inputs,
        segment: Segment::new(shape, 0),
        max_bit: shape.read_bit,
        max_at: 0,
        start_bit: shape.read_bit,
        prints,
        written: 0,
        capture,
        plan,
        chunks: 0,
        guessed: 0,
        first: now,
        last: now,
        playing: 0,
    }
}

/// What a line is known by: hashes of the input packets from its first read
/// position on (the game's own file bytes), and that position's bit within
/// its packet and the subframes skipped there. Where the input lies in
/// memory does not count.
fn prints(shape: &Shape) -> Vec<u64> {
    let at = host(shape.input);
    if at == 0 {
        return Vec::new();
    }
    let packet_bits = (PACKET_BYTES * 8) as u32;
    let first = (shape.read_bit / packet_bits) as usize;
    let mut prints: Vec<u64> = (first..(shape.packets as usize).min(first + PRINT_PACKETS))
        .map(|i| {
            // SAFETY: the input the game named, `packets` whole packets in VODKA's heap.
            let packet = unsafe { std::slice::from_raw_parts((at + i * PACKET_BYTES) as *const u8, PACKET_BYTES) };
            dub::print(packet)
        })
        .collect();
    if !prints.is_empty() {
        prints.push(u64::from(shape.read_bit % packet_bits) | u64::from(shape.skip) << 32);
    }
    prints
}

fn prints_text(prints: &[u64]) -> String {
    prints.iter().map(|p| format!("{p:016x}")).collect::<Vec<_>>().join(",")
}

/// Points the context at a scratch ring and fills the game's ring ahead.
fn redirect(index: u32, chunk: &mut Chunk, line: &mut Line) {
    let Some(scratch) = scratch(index) else {
        line.plan = Plan::English;
        return;
    };
    let Some(word) = cell(index, 7) else { return };
    word.store(scratch.0, Ordering::Release);
    chunk.scratch = Some(scratch);
    write_ahead(index, chunk, line);
}

/// Gives the context its own ring back, with what VODKA already decoded
/// into the scratch ring and the game has not read.
fn restore(index: u32, chunk: &mut Chunk) {
    let Some((apu, at)) = chunk.scratch.take() else { return };
    if let Some(word) = cell(index, 7)
        && word.compare_exchange(apu, chunk.shape.ring, Ordering::AcqRel, Ordering::Acquire).is_ok()
    {
        let blocks = chunk.shape.blocks as usize;
        let read = (get(index, 9) & 31) as usize % blocks;
        let write = ((get(index, 0) >> 27) & 31) as usize % blocks;
        let full = (get(index, 1) >> 31) & 1 == 0;
        for k in 0..unread(read, write, full, blocks) {
            let b = (read + k) % blocks;
            // SAFETY: block b of both rings, each `blocks` blocks long.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    (at + b * BLOCK_BYTES) as *const u8,
                    (chunk.ring + b * BLOCK_BYTES) as *mut u8,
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
fn write_ahead(index: u32, chunk: &Chunk, line: &Line) {
    let audio = match &line.plan {
        Plan::Dubbing(_, audio) => Some(audio.as_slice()),
        Plan::Waiting(_) | Plan::Muted => None,
        Plan::English => return,
    };
    let blocks = chunk.shape.blocks as usize;
    let read = (get(index, 9) & 31) as usize % blocks;
    // SAFETY: the game's ring, `blocks` blocks of VODKA's heap.
    let ring = unsafe { std::slice::from_raw_parts_mut(chunk.ring as *mut u8, blocks * BLOCK_BYTES) };
    fill(ring, read, chunk.position(), audio);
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
/// the English samples, kept for the dump where the line has none yet.
fn taken(index: u32, blocks: u32) {
    let mut guard = state();
    let st = &mut *guard;
    let Some(chunk) = st.chunks.get(&index) else { return };
    let Some(line) = st.lines.get_mut(&chunk.line) else { return };
    let Some(capture) = &mut line.capture else { return };
    let size = chunk.shape.blocks as usize;
    let count = (blocks as usize).min(size);
    let read = (get(index, 9) & 31) as usize % size;
    let mut samples = Vec::with_capacity(count * BLOCK_SAMPLES);
    for k in 0..count {
        let block = (read + k) % size;
        // SAFETY: block `block` of the game's ring.
        let bytes = unsafe { std::slice::from_raw_parts((chunk.ring + block * BLOCK_BYTES) as *const u8, BLOCK_BYTES) };
        samples.extend(bytes.as_chunks::<2>().0.iter().map(|&b| i16::from_le_bytes(b)));
    }
    let channels = line.channels;
    let from = chunk.position() / channels;
    if let Some(mut new) = past(&samples, from as u64, line.written, channels) {
        line.written += (new.len() / channels) as u64;
        capture.push(&Pcm::I16(&mut new));
    }
}

/// The part of `samples` (starting at frame `from` of the line) past frame
/// `written`, after silence for any gap.
fn past(samples: &[i16], from: u64, written: u64, channels: usize) -> Option<Vec<i16>> {
    let frames = (samples.len() / channels) as u64;
    if from + frames <= written {
        return None;
    }
    let gap = from.saturating_sub(written) as usize * channels;
    let skip = written.saturating_sub(from) as usize * channels;
    let mut out = vec![0i16; gap];
    out.extend_from_slice(&samples[skip..]);
    Some(out)
}

/// VODKA moved the read block on (and may have refilled the ring).
fn advanced(index: u32, blocks: u32) {
    let mut guard = state();
    let st = &mut *guard;
    let Some(chunk) = st.chunks.get_mut(&index) else { return };
    let Some(line) = st.lines.get_mut(&chunk.line) else { return };
    chunk.taken += u64::from(blocks) * BLOCK_SAMPLES as u64;
    if let Plan::Waiting(entry) = line.plan {
        match dub::line_audio(entry) {
            Ready::Now(audio) => line.plan = Plan::Dubbing(entry, audio),
            Ready::Later if (chunk.position() / line.channels) as u64 <= dub::wait_frames(line.rate) => {}
            _ => {
                tracing::debug!(index, id = %dub::line_name(entry), "xma: line not ready in time, kept in English");
                line.plan = Plan::English;
                restore(index, chunk);
            }
        }
    }
    write_ahead(index, chunk, line);
}

/// The context was disabled.
fn end(index: u32) {
    let mut guard = state();
    let st = &mut *guard;
    if let Some(chunk) = st.chunks.remove(&index) {
        end_chunk(&mut st.lines, index, chunk, false);
    }
}

fn end_chunk(lines: &mut HashMap<u64, Line>, index: u32, mut chunk: Chunk, restarted: bool) {
    restore(index, &mut chunk);
    let read_bit = get(index, 2) & READ_BITS;
    if let Some(line) = lines.get_mut(&chunk.line) {
        line.playing = line.playing.saturating_sub(1);
        if chunk.shape.input == line.segment.input {
            line.max_bit = line.max_bit.max(read_bit);
        }
        line.last = Instant::now();
    }
    if trace::enabled() {
        Event::new("xma_end")
            .num("index", index)
            .num("line", chunk.line)
            .num("read_bit", read_bit)
            .num("frames", chunk.taken / chunk.shape.channels as u64)
            .float("ms", chunk.since.elapsed().as_secs_f64() * 1000.0)
            .str("restarted", if restarted { "1" } else { "0" })
            .send();
    }
}

/// Lines with no chunk for a while are over: saved for translation if
/// captured.
fn close_stale(lines: &mut HashMap<u64, Line>, now: Instant) {
    let over: Vec<u64> = lines
        .iter()
        .filter(|(_, l)| l.playing == 0 && now.saturating_duration_since(l.last) >= GAP)
        .map(|(&id, _)| id)
        .collect();
    for id in over {
        if let Some(line) = lines.remove(&id) {
            close(id, line);
        }
    }
}

fn close(id: u64, mut line: Line) {
    let outcome = match line.capture.take() {
        Some(capture) => dub::finish_capture(VoiceId::xma(id as usize), capture, &line.prints),
        None => line.plan.name(),
    };
    if trace::enabled() {
        Event::new("xma_line")
            .num("line", id)
            .num("chunks", line.chunks)
            .num("guessed", line.guessed)
            .num("frames", line.max_at)
            .num("written", line.written)
            .float("ms", line.last.saturating_duration_since(line.first).as_secs_f64() * 1000.0)
            .num("start_bit", line.start_bit)
            .str("prints", &prints_text(&line.prints))
            .str("outcome", outcome)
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
        assert_eq!(s.read_bit, 0);
        w[2] = 0x8000_1234;
        assert_eq!(Shape::parse(w).read_bit, 0x1234);
        // Input 0 not valid: decoding starts from input 1.
        w[0] = 12 | (2 << 20) | (8 << 22) | (255 << 12);
        let s = Shape::parse(w);
        assert_eq!((s.input, s.packets, s.loops), (0x0099_0000, 5, 255));
    }

    fn shape(bit: u32, skip: u32, input: u32) -> Shape {
        let mut w = [0u32; 10];
        w[0] = 40 | (3 << 20) | (23 << 22);
        w[1] = 40 | (1 << 27) | (skip << 24);
        w[2] = bit;
        w[4] = if input == 1 { 1 << 31 } else { 0 };
        w[5] = 0x0010_0000;
        w[6] = 0x0020_0000;
        Shape::parse(w)
    }

    #[test]
    fn takes_the_chunks_of_its_input() {
        let now = Instant::now();
        let mut line = new_line(&shape(32, 0, 0), now);
        line.max_bit = 30_000;
        // Anywhere from its start to a little past where decoding stood.
        assert!(line.takes(&shape(32, 0, 0), now));
        assert!(line.takes(&shape(20_000, 1, 0), now));
        assert!(!line.takes(&shape(30_000 + SLACK_BITS + 1, 0, 0), now));
        // On to the other input buffer.
        assert!(line.takes(&shape(32, 0, 1), now));
        // Quiet too long, unless a chunk still plays.
        assert!(!line.takes(&shape(20_000, 0, 0), now + GAP));
        line.playing = 1;
        assert!(line.takes(&shape(20_000, 0, 0), now + GAP));
        // Before its first chunk: another sound.
        let later = new_line(&shape(5_000, 0, 0), now);
        assert!(!later.takes(&shape(32, 0, 0), now));
    }

    #[test]
    fn places_chunks_by_frames_and_skips() {
        let first = shape(32, 1, 0);
        let mut line = new_line(&first, Instant::now());
        assert_eq!(line.place(&first).0, 0);
        // No input in memory here: frames are guessed from the bits.
        let (at, exact) = line.place(&shape(32 + 2 * 740, 3, 0));
        assert!(!exact);
        assert_eq!(at, 2 * 512 + 2 * 128);
        // The other buffer goes on a frame past the furthest chunk.
        assert_eq!(line.place(&shape(32, 0, 1)).0, at + 512);
        assert_eq!(line.guessed, 1);
    }

    #[test]
    fn keeps_only_new_samples() {
        let samples = [1i16, 2, 3, 4];
        assert_eq!(past(&samples, 0, 0, 1), Some(vec![1, 2, 3, 4]));
        assert_eq!(past(&samples, 2, 4, 1), Some(vec![3, 4]));
        assert_eq!(past(&samples, 0, 4, 1), None);
        assert_eq!(past(&samples, 6, 4, 1), Some(vec![0, 0, 1, 2, 3, 4]));
        assert_eq!(past(&samples, 1, 2, 2), Some(vec![3, 4]));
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
