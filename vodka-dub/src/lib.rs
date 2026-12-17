//! PT-BR dubbing for VODKA, as a native mod: put `vodka_dub.dll` in the
//! `mods` folder beside `vodka.exe` and the `vodka-dub` data folder next to
//! it. Nothing in VODKA changes.
//!
//! When VODKA loads the mod (before it maps the game), [`DllMain`] starts a
//! thread that reads `vodka-dub\dub.ini`, opens `vodka-dub\vodka-dub.log`,
//! waits for the game and hooks it ([`game`]): the speech line play
//! ([`speech`]) names each line, and the Opus decoder's results ([`xapu`])
//! go through [`dub`], which logs them (trace), saves them (dump) or
//! replaces them with the Portuguese lines (on). See `README.md`.

pub mod dub;
mod game;
mod patch;
mod pe;
mod speech;
mod xapu;
mod xma;
mod xma_frames;

use std::ffi::c_void;
use std::path::PathBuf;

use windows_sys::Win32::Foundation::{HMODULE, TRUE};
use windows_sys::Win32::System::LibraryLoader::{
    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, GetModuleFileNameW,
    GetModuleHandleExW,
};
use windows_sys::Win32::System::SystemServices::DLL_PROCESS_ATTACH;

/// `vodka-dub` beside this DLL.
fn data_dir() -> PathBuf {
    let mut module: HMODULE = std::ptr::null_mut();
    let mut path = [0u16; 1024];
    // SAFETY: an address inside this DLL; the handle is not counted.
    let len = unsafe {
        if GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            data_dir as *const () as *const u16,
            &mut module,
        ) == 0
        {
            0
        } else {
            GetModuleFileNameW(module, path.as_mut_ptr(), path.len() as u32) as usize
        }
    };
    let dll = PathBuf::from(String::from_utf16_lossy(&path[..len.min(path.len())]));
    dll.parent().map_or_else(|| PathBuf::from("vodka-dub"), |dir| dir.join("vodka-dub"))
}

/// Opens the log; `LARP_DUB_LOG=debug` (or `log = debug` in `dub.ini`) for
/// every speech line and loaded file.
fn start_log(dir: &std::path::Path, level: tracing::Level) {
    let _ = std::fs::create_dir_all(dir);
    let Ok(file) = std::fs::File::create(dir.join("vodka-dub.log")) else { return };
    let _ = tracing_subscriber::fmt()
        .with_writer(std::sync::Mutex::new(file))
        .with_ansi(false)
        .with_max_level(level)
        .try_init();
}

fn start() {
    let dir = data_dir();
    let config = dub::configure(&dir);
    start_log(&dir, if config.debug_log { tracing::Level::DEBUG } else { tracing::Level::INFO });
    tracing::info!(version = env!("CARGO_PKG_VERSION"), dir = %dir.display(), "vodka-dub loaded");
    dub::init();
    if dub::active() {
        game::attach();
    }
}

/// Starts the mod's thread; nothing else runs under the loader lock.
#[unsafe(no_mangle)]
pub extern "system" fn DllMain(_module: HMODULE, reason: u32, _reserved: *mut c_void) -> i32 {
    if reason == DLL_PROCESS_ATTACH {
        let _ = std::thread::Builder::new().name("vodka-dub".into()).spawn(start);
    }
    TRUE
}
