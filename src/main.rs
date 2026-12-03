#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod hide;
mod model;
mod overlay;
mod util;
mod win;

use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext};
use windows::core::w;

fn main() {
    util::init_logger();

    if std::env::args().any(|a| a == "--selftest") {
        use windows::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
        let (ok, report) = hide::selftest();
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
        win::restore_all_hidden();
        win::remove_tray();
        prev(info);
    }));

    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        // Keep the handle open until the process ends.
        let mutex = CreateMutexW(None, false, w!("Local\\indi-single-instance"));
        if mutex.is_err() || GetLastError() == ERROR_ALREADY_EXISTS {
            log::error!("another instance runs");
            return;
        }
    }
    win::install_console_handler();
    if let Err(e) = win::run() {
        log::error!("fatal: {e}");
        win::restore_all_hidden();
    }
}
