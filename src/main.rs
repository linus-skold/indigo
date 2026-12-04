#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod anim;
mod hide;
mod model;
mod overlay;
mod overview;
mod ovlayout;
mod shell;
mod util;
mod win;

use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError};
use windows::Win32::System::Threading::{CreateMutexW, OpenMutexW, SYNCHRONIZATION_SYNCHRONIZE};
use windows::Win32::UI::WindowsAndMessaging::{MB_ICONWARNING, MB_OK, MessageBoxW};
use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext};
use windows::core::w;

fn main() {
    util::init_logger();
    // Per-monitor DPI v2: all rectangles and textures are in physical pixels.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    let visual = std::env::args().any(|a| a == "--selftest-visual");
    if visual || std::env::args().any(|a| a == "--selftest") {
        use windows::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
        // --selftest has no overlay and no animation. --selftest-visual shows overlays for about 2 s.
        let (ok, report) = if visual { hide::selftest_visual() } else { hide::selftest() };
        let _ = std::fs::write(util::data_dir().join("selftest.txt"), &report);
        unsafe {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
        print!("{report}");
        std::process::exit(if ok { 0 } else { 1 });
    }

    // Show all hidden windows if the app panics.
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        log::error!("panic: {info}");
        // A panic of an animation thread only turns the animation off. It must not uncloak windows.
        if std::thread::current().name().is_some_and(|n| n.starts_with("indigo-anim")) {
            anim::destroy_all();
            return;
        }
        win::restore_all_hidden();
        win::remove_tray();
        prev(info);
    }));

    unsafe {
        // Keep the handle open until the process ends.
        let mutex = CreateMutexW(None, false, w!("Local\\indigo-single-instance"));
        if mutex.is_err() || GetLastError() == ERROR_ALREADY_EXISTS {
            log::error!("another instance runs");
            return;
        }
    }
    // An old "indi" instance can still run. Do not migrate its hidden.json while it runs.
    unsafe {
        if let Ok(h) = OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, w!("Local\\indi-single-instance")) {
            let _ = CloseHandle(h);
            log::error!("an old indi instance runs: quit it first");
            MessageBoxW(
                None,
                w!("An old indi instance runs. Quit it from its tray icon, then start indigo again."),
                w!("indigo"),
                MB_OK | MB_ICONWARNING,
            );
            return;
        }
    }
    util::migrate_legacy_hidden();
    win::install_console_handler();
    if let Err(e) = win::run() {
        log::error!("fatal: {e}");
        win::restore_all_hidden();
    }
}
