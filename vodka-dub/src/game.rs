//! Finding the game in VODKA's process and attaching to it.
//!
//! Mods load before VODKA maps the game, so a thread of the mod waits for
//! it: the game's executable (from VODKA's command line, `run <exe>`) gives
//! the image size to look for among the loaded modules and the offsets of
//! the import slots to take over. The speech line hook goes in as soon as
//! the image appears, before the game runs; the decoder slots once VODKA
//! has bound them (they point into a loaded module), and they are watched
//! for a while in case they are bound again.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::HMODULE;
use windows_sys::Win32::System::ProcessStatus::{K32EnumProcessModules, K32GetModuleInformation, MODULEINFO};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

use crate::{pe, speech, xapu, xma};

/// How long the mod waits for the game.
const PATIENCE: Duration = Duration::from_secs(15 * 60);

/// The game's executable: `LARP_DUB_GAME_EXE`, else the path after `run`.
pub fn game_exe() -> Option<PathBuf> {
    if let Some(exe) = std::env::var_os("LARP_DUB_GAME_EXE").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(exe));
    }
    exe_from_args(std::env::args_os().map(|a| a.to_string_lossy().into_owned()))
}

fn exe_from_args(args: impl Iterator<Item = String>) -> Option<PathBuf> {
    let args: Vec<String> = args.collect();
    let at = args.iter().position(|a| a == "run")?;
    args[at + 1..].iter().find(|a| !a.starts_with('-')).map(PathBuf::from)
}

/// Every loaded module: base and size.
pub fn modules() -> Vec<(usize, usize)> {
    let mut handles: Vec<HMODULE> = vec![std::ptr::null_mut(); 2048];
    let mut needed = 0u32;
    // SAFETY: a buffer of `handles.len()` module handles.
    let ok = unsafe {
        K32EnumProcessModules(
            GetCurrentProcess(),
            handles.as_mut_ptr(),
            (handles.len() * size_of::<HMODULE>()) as u32,
            &mut needed,
        )
    };
    if ok == 0 {
        return Vec::new();
    }
    handles.truncate((needed as usize / size_of::<HMODULE>()).min(handles.len()));
    handles
        .into_iter()
        .filter_map(|h| {
            let mut info = MODULEINFO { lpBaseOfDll: std::ptr::null_mut(), SizeOfImage: 0, EntryPoint: std::ptr::null_mut() };
            // SAFETY: a module of this process, and room for its information.
            let ok = unsafe { K32GetModuleInformation(GetCurrentProcess(), h, &mut info, size_of::<MODULEINFO>() as u32) };
            (ok != 0).then_some((info.lpBaseOfDll as usize, info.SizeOfImage as usize))
        })
        .collect()
}

/// The loaded module of exactly this size.
pub fn find(size: usize) -> Option<(usize, usize)> {
    modules().into_iter().find(|&(_, s)| s == size)
}

/// Waits for the game and hooks it. Runs on the mod's own thread.
pub fn attach() {
    let Some(exe) = game_exe() else {
        tracing::warn!("game: no `run <exe>` on VODKA's command line (set LARP_DUB_GAME_EXE): nothing to dub");
        return;
    };
    let image = match std::fs::read(&exe).map_err(|e| e.to_string()).and_then(|b| pe::parse(&b)) {
        Ok(image) => image,
        Err(e) => {
            tracing::warn!("game: {}: {e}", exe.display());
            return;
        }
    };
    let slots = xapu::Slots::of(&image);
    tracing::info!(
        exe = %exe.display(),
        size = format_args!("{:#x}", image.size_of_image),
        dequeue = ?slots.dequeue,
        "game: waiting for it to be mapped"
    );
    if slots.dequeue.is_none() {
        tracing::warn!("game: it imports no xapu.dll!XApuDequeueResult: no Opus voices to dub");
    }
    let xma = xma::Slots::of(&image);
    if xma.create.is_none() || xma.allocate.is_none() || xma.map_apu.is_none() {
        tracing::warn!("game: it imports no AcpHal.dll XMA functions: no XMA voices to dub");
    }
    let start = Instant::now();
    let (base, size) = loop {
        if let Some(found) = find(image.size_of_image as usize) {
            break found;
        }
        if start.elapsed() > PATIENCE {
            tracing::warn!("game: not mapped after {} s, giving up", PATIENCE.as_secs());
            return;
        }
        std::thread::sleep(Duration::from_millis(1));
    };
    tracing::info!(base = format_args!("{base:#x}"), after_ms = start.elapsed().as_millis() as u64, "game: mapped");
    speech::install(base, size);
    // VODKA binds the slots one by one: wait for every one the mod uses, so
    // none is taken while it still holds the import's name.
    let wanted: Vec<u32> = [slots.dequeue, slots.connect, slots.disconnect]
        .into_iter()
        .chain([xma.create, xma.allocate, xma.map_apu, xma.alloc])
        .flatten()
        .collect();
    if wanted.is_empty() {
        return;
    }
    loop {
        let all = wanted.iter().all(|&rva| {
            // SAFETY: an aligned import slot of the mapped image.
            let value = unsafe { AtomicUsize::from_ptr((base + rva as usize) as *mut usize) }.load(Ordering::Acquire);
            bound(value, base)
        });
        if all {
            break;
        }
        if start.elapsed() > PATIENCE {
            tracing::warn!("game: the decoder imports were never bound, giving up");
            return;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    tracing::info!(after_ms = start.elapsed().as_millis() as u64, "game: decoder imports bound");
    xapu::install(base, &slots);
    xma::install(base, &xma);
    // Should anything bind the slots again, take them back.
    let watched = Instant::now();
    while watched.elapsed() < WATCH {
        std::thread::sleep(Duration::from_millis(250));
        xapu::install(base, &slots);
        xma::install(base, &xma);
    }
}

/// How long the decoder slots are watched after they are taken over.
const WATCH: Duration = Duration::from_secs(10 * 60);

/// Whether an import slot holds a bound function: an address in a loaded
/// module other than the game. Before binding, a slot holds the RVA of the
/// import's name (or an ordinal), which is not such an address.
fn bound(value: usize, game: usize) -> bool {
    value != 0 && modules().into_iter().any(|(b, s)| b != game && (b..b + s).contains(&value))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_game_on_the_command_line() {
        let args = ["vodka.exe", "run", "--strict", "F:\\Game\\game.exe", "--execute"].map(String::from);
        assert_eq!(exe_from_args(args.into_iter()), Some(PathBuf::from("F:\\Game\\game.exe")));
        assert_eq!(exe_from_args(["vodka.exe", "config"].map(String::from).into_iter()), None);
    }

    #[test]
    fn only_addresses_in_other_modules_are_bound() {
        // SAFETY: this process's own executable module.
        let own = unsafe { windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(std::ptr::null()) } as usize;
        let function = windows_sys::Win32::Foundation::GetLastError as *const () as usize;
        assert!(bound(function, own));
        // An unbound slot: the RVA of the import's name.
        assert!(!bound(0x0679_4A10, own));
        assert!(!bound(0, own));
        // An address in the game itself.
        assert!(!bound(own + 0x1000, own));
    }

    #[test]
    fn finds_a_module_by_size() {
        let exe = std::fs::read(std::env::current_exe().unwrap()).unwrap();
        let size = pe::parse(&exe).unwrap().size_of_image as usize;
        // SAFETY: this process's own executable module.
        let own = unsafe { windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(std::ptr::null()) } as usize;
        assert_eq!(find(size).map(|m| m.0), Some(own));
    }
}
