//! Patching the game's code and import slots in memory.

use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};

use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READWRITE, PAGE_PROTECTION_FLAGS, VirtualAlloc, VirtualProtect,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

/// Points an import slot at `hook`; returns what it pointed at.
///
/// # Safety
/// `slot` is an 8-byte aligned import slot of the mapped game image.
pub unsafe fn swap_slot(slot: usize, hook: usize) -> Result<usize, String> {
    let mut old: PAGE_PROTECTION_FLAGS = 0;
    // SAFETY: the slot's page belongs to the game image.
    if unsafe { VirtualProtect(slot as *const c_void, 8, PAGE_EXECUTE_READWRITE, &mut old) } == 0 {
        return Err(format!("VirtualProtect: {}", std::io::Error::last_os_error()));
    }
    // SAFETY: aligned, writable now; one atomic store, so a caller reads
    // either the old or the new address.
    let previous = unsafe { AtomicUsize::from_ptr(slot as *mut usize) }.swap(hook, Ordering::AcqRel);
    let mut unused: PAGE_PROTECTION_FLAGS = 0;
    // SAFETY: as above.
    unsafe { VirtualProtect(slot as *const c_void, 8, old, &mut unused) };
    Ok(previous)
}

/// Executable memory within ±2 GiB of `near`, for a 5-byte jump to reach.
fn alloc_near(near: usize, bytes: usize) -> Option<usize> {
    const GRANULE: usize = 0x1_0000;
    let start = near - near % GRANULE;
    for step in 1..32_000usize {
        for candidate in [start.checked_add(step * GRANULE), start.checked_sub(step * GRANULE)] {
            let Some(candidate) = candidate.filter(|&c| c != 0) else { continue };
            // SAFETY: asks for fresh memory at a free address or fails.
            let got = unsafe {
                VirtualAlloc(candidate as *const c_void, bytes, MEM_RESERVE | MEM_COMMIT, PAGE_EXECUTE_READWRITE)
            };
            if !got.is_null() {
                return Some(got as usize);
            }
        }
    }
    None
}

fn absolute_jump(to: usize) -> [u8; 14] {
    let mut code = [0u8; 14];
    code[..6].copy_from_slice(&[0xFF, 0x25, 0, 0, 0, 0]); // jmp [rip+0]
    code[6..].copy_from_slice(&(to as u64).to_le_bytes());
    code
}

/// Sends calls of the function at `target` to `hook`, when its first bytes
/// are `entry` (position-independent instructions, at least 5 bytes).
/// `original` gets the address that runs the function as it was, before
/// the jump is written, so a call that takes the jump finds it.
///
/// # Safety
/// `target` is a function of the game whose first `entry.len()` bytes are
/// whole instructions that no other code jumps into; no thread runs them
/// while they are rewritten.
/// Puts `hook` in the bound import slot at `base + rva`, keeping what it
/// held in `original` (the function the hook calls on). Calling it again
/// takes back a slot that was bound again since, and leaves one that holds
/// the hook alone. A slot not bound yet (0) is left alone too.
pub fn take_slot(name: &str, base: usize, rva: Option<u32>, hook: usize, original: &AtomicUsize) {
    let Some(rva) = rva else { return };
    let slot = base + rva as usize;
    // SAFETY: an aligned import slot of the game image.
    let bound = unsafe { AtomicUsize::from_ptr(slot as *mut usize) }.load(Ordering::Acquire);
    if bound == hook || bound == 0 {
        return;
    }
    let again = original.load(Ordering::Acquire) != 0;
    // The original first, so a call racing the swap finds it.
    original.store(bound, Ordering::Release);
    // SAFETY: as above.
    match unsafe { swap_slot(slot, hook) } {
        Ok(previous) => {
            if previous != bound && previous != hook {
                original.store(previous, Ordering::Release);
            }
            if again {
                tracing::warn!("{name} was bound again, taken back (slot title+{rva:#x})");
            } else {
                tracing::info!("{name} taken over (slot title+{rva:#x})");
            }
        }
        Err(e) => tracing::warn!("{name} not taken over: {e}"),
    }
}

pub unsafe fn detour_with(target: usize, entry: &[u8], hook: usize, original: &AtomicUsize) -> Result<(), String> {
    if !(5..=16).contains(&entry.len()) {
        return Err("entry must be 5 to 16 bytes".into());
    }
    // SAFETY: the caller's function, readable.
    let found = unsafe { std::slice::from_raw_parts(target as *const u8, entry.len()) };
    if found != entry {
        return Err(format!("unexpected bytes {found:02x?} (another build, or hooked already)"));
    }
    let stub = alloc_near(target, 64).ok_or("no memory near the function")?;
    // The stub: a jump to the hook, then the original entry and a jump back.
    let mut code = Vec::with_capacity(64);
    code.extend_from_slice(&absolute_jump(hook));
    code.resize(16, 0xCC);
    code.extend_from_slice(entry);
    code.extend_from_slice(&absolute_jump(target + entry.len()));
    // SAFETY: our fresh 64-byte RWX block.
    unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), stub as *mut u8, code.len()) };
    original.store(stub + 16, Ordering::Release);
    let rel = (stub as i64 - (target as i64 + 5)) as i32;
    let mut patch = vec![0xE9];
    patch.extend_from_slice(&rel.to_le_bytes());
    patch.resize(entry.len(), 0x90);
    let mut old: PAGE_PROTECTION_FLAGS = 0;
    // SAFETY: the game's code page, made writable for the jump.
    if unsafe { VirtualProtect(target as *const c_void, entry.len(), PAGE_EXECUTE_READWRITE, &mut old) } == 0 {
        return Err(format!("VirtualProtect: {}", std::io::Error::last_os_error()));
    }
    // SAFETY: as above; the caller ensures no thread is inside these bytes.
    unsafe {
        std::ptr::copy_nonoverlapping(patch.as_ptr(), target as *mut u8, patch.len());
        let mut unused: PAGE_PROTECTION_FLAGS = 0;
        VirtualProtect(target as *const c_void, entry.len(), old, &mut unused);
        FlushInstructionCache(GetCurrentProcess(), target as *const c_void, entry.len());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    static ORIGINAL: AtomicUsize = AtomicUsize::new(0);

    extern "system" fn hooked() -> u32 {
        // SAFETY: the trampoline runs the function as it was.
        let original: extern "system" fn() -> u32 = unsafe { std::mem::transmute(ORIGINAL.load(Ordering::Acquire)) };
        original() + 100
    }

    #[test]
    fn detours_a_function() {
        // push r15; push r14; push r13; pop r13; pop r14; pop r15; mov eax, 7; ret
        let body = [
            0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x5D, 0x41, 0x5E, 0x41, 0x5F, 0xB8, 7, 0, 0, 0, 0xC3,
        ];
        // SAFETY: fresh RWX memory for the test function.
        let f = unsafe { VirtualAlloc(std::ptr::null(), 4096, MEM_RESERVE | MEM_COMMIT, PAGE_EXECUTE_READWRITE) } as usize;
        assert_ne!(f, 0);
        // SAFETY: as above.
        unsafe { std::ptr::copy_nonoverlapping(body.as_ptr(), f as *mut u8, body.len()) };
        // SAFETY: the function was just written, with these bytes.
        let call: extern "system" fn() -> u32 = unsafe { std::mem::transmute(f) };
        assert_eq!(call(), 7);
        // SAFETY: nothing else runs it.
        unsafe { detour_with(f, &body[..6], hooked as *const () as usize, &ORIGINAL) }.unwrap();
        assert_eq!(call(), 107);
        // SAFETY: hooked already, so the bytes differ.
        let unused = AtomicUsize::new(0);
        // SAFETY: as above.
        assert!(unsafe { detour_with(f, &body[..6], hooked as *const () as usize, &unused) }.is_err());
    }

    #[test]
    fn swaps_a_slot() {
        let slot = Box::new(AtomicUsize::new(5));
        // SAFETY: our own aligned word.
        let before = unsafe { swap_slot(slot.as_ptr() as usize, 9) }.unwrap();
        assert_eq!((before, slot.load(Ordering::Acquire)), (5, 9));
    }
}
