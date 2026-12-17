//! The game's speech line play, detoured to name each line for
//! [`crate::dub`] before the game plays it.
//!
//! `aud_speech_line_play_q(line, params)`: `line+48` points at the line's
//! description, whose `+0` and `+8` are its two names. Known for build
//! 1.0.2.1 (the address and first bytes VODKA's `larp_game::hooks::Speech`
//! lists); on another build the bytes differ and nothing is placed, and
//! lines are still recognized by their audio.

use std::sync::atomic::{AtomicUsize, Ordering};

use crate::patch;

/// Build 1.0.2.1: the function's offset and first instructions
/// (push r15; push r14; push r13).
const LINE_PLAY_RVA: usize = 0x1AA_9BB0;
const LINE_PLAY_ENTRY: [u8; 6] = [0x41, 0x57, 0x41, 0x56, 0x41, 0x55];

static LINE_PLAY: AtomicUsize = AtomicUsize::new(0);

/// A game string of at most 96 bytes, or `-` for a null pointer.
fn game_str(at: usize) -> String {
    if at == 0 {
        return "-".into();
    }
    // SAFETY: a string the game reads in the same function.
    let bytes = (0..96).map(|i| unsafe { ((at + i) as *const u8).read() }).take_while(|&b| b != 0);
    String::from_utf8_lossy(&bytes.collect::<Vec<_>>()).into_owned()
}

extern "system" fn line_play(line: usize, params: usize) -> u64 {
    // SAFETY: the function as it was.
    let original: extern "system" fn(usize, usize) -> u64 =
        unsafe { std::mem::transmute(LINE_PLAY.load(Ordering::Acquire)) };
    if line != 0 {
        // SAFETY: the game's line, which the function reads the same way.
        let (context, other) = unsafe {
            let desc = ((line + 48) as *const usize).read();
            if desc == 0 {
                ("-".to_string(), "-".to_string())
            } else {
                (game_str((desc as *const usize).read()), game_str(((desc + 8) as *const usize).read()))
            }
        };
        let _ = std::panic::catch_unwind(|| {
            tracing::debug!(%context, %other, "speech line");
            crate::dub::speech_line(&context, &other);
        });
    }
    original(line, params)
}

/// Places the detour in the game image at `base`, when it is build 1.0.2.1.
pub fn install(base: usize, size: usize) {
    if LINE_PLAY_RVA + LINE_PLAY_ENTRY.len() > size {
        tracing::warn!("speech: the game image is too small for build 1.0.2.1: lines are recognized by audio only");
        return;
    }
    let target = base + LINE_PLAY_RVA;
    // The trampoline must be known before the jump is in place.
    // SAFETY: inside the mapped game image, which runs none of its code yet
    // (VODKA maps it before starting it); the entry bytes are checked first.
    match unsafe { patch::detour_with(target, &LINE_PLAY_ENTRY, line_play as *const () as usize, &LINE_PLAY) } {
        Ok(()) => tracing::info!("speech: lines hooked at title+{LINE_PLAY_RVA:#x}"),
        Err(e) => tracing::warn!("speech: line hook not placed ({e}): lines are recognized by audio only"),
    }
}
