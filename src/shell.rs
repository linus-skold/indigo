//! All calls to the shell (explorer) in normal operation run on one STA thread.
//!
//! The cloak interface, the taskbar list (DeleteTab and AddTab) and the virtual desktop manager
//! are COM calls to explorer. A hung explorer can block such a call for a long time. The main
//! thread therefore never makes these calls itself:
//! - A cloak call, an uncloak call and the desktop check wait for the answer for at most
//!   `CALL_TIMEOUT_MS`. After a timeout, the shell counts as busy for `BAD_MS`, and later calls
//!   fail at once (the caller then uses the SWP fallback, or marks the window as pending).
//! - A taskbar button call is only queued. The main thread does not wait for it.
//!   If an AddTab fails, `win::on_tab_add_failed` makes the window pending.
//! - A call whose caller gave up is skipped when the worker gets to it.
//!
//! The exit paths do not use this thread. They use their own objects and a helper thread with a
//! time limit (see `restore_entries` in win.rs).

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{CLSCTX_ALL, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx};
use windows::Win32::UI::Shell::{ITaskbarList, IVirtualDesktopManager, VirtualDesktopManager};
use windows::core::IUnknown;

use crate::hide::{self, Backend, CloakError};

/// The main thread waits at most this long for one call.
pub const CALL_TIMEOUT_MS: u64 = 400;
/// After a timeout, calls fail at once for this long.
const BAD_MS: u64 = 5000;

enum Job {
    Cloak { h: isize, cloak: bool, cancel: Arc<AtomicBool>, reply: Sender<Result<(), CloakError>> },
    Probe { reply: Sender<Result<(), CloakError>> },
    Desktop { h: isize, reply: Sender<bool> },
    Tab { h: isize, add: bool },
    Reset,
}

static TX: Mutex<Option<Sender<Job>>> = Mutex::new(None);
static BAD_UNTIL_MS: AtomicU64 = AtomicU64::new(0);
static EPOCH: OnceLock<Instant> = OnceLock::new();

fn now_ms() -> u64 {
    EPOCH.get_or_init(Instant::now).elapsed().as_millis() as u64
}

/// True if the shell did not answer a short time ago.
pub fn is_busy() -> bool {
    now_ms() < BAD_UNTIL_MS.load(Ordering::SeqCst)
}

fn set_busy() {
    BAD_UNTIL_MS.store(now_ms() + BAD_MS, Ordering::SeqCst);
}

fn send(job: Job) -> bool {
    let mut g = TX.lock().unwrap_or_else(|e| e.into_inner());
    let mut job = Some(job);
    for _ in 0..2 {
        if g.is_none() {
            let (tx, rx) = channel();
            if std::thread::Builder::new().name("indi-shell-com".to_string()).spawn(move || worker(rx)).is_err() {
                return false;
            }
            *g = Some(tx);
        }
        let Some(j) = job.take() else { return true };
        match g.as_ref().map(|t| t.send(j)) {
            Some(Ok(())) => return true,
            Some(Err(e)) => {
                // The thread is gone: start a new one and send again.
                job = Some(e.0);
                *g = None;
            }
            None => return false,
        }
    }
    false
}

/// Test the connection to the shell (the cloak backend).
pub fn probe() -> Result<(), CloakError> {
    let (reply, rx) = channel();
    if !send(Job::Probe { reply }) {
        return Err(CloakError::Connect("cannot start the shell thread".to_string()));
    }
    rx.recv_timeout(Duration::from_secs(3))
        .unwrap_or_else(|_| Err(CloakError::Connect("the shell does not answer".to_string())))
}

/// Cloak (true) or uncloak (false) a window. It waits at most `CALL_TIMEOUT_MS`.
pub fn cloak(h: isize, cloak: bool) -> Result<(), CloakError> {
    if is_busy() {
        return Err(CloakError::Connect("the shell is busy (it did not answer a short time ago)".to_string()));
    }
    let (reply, rx) = channel();
    let cancel = Arc::new(AtomicBool::new(false));
    if !send(Job::Cloak { h, cloak, cancel: cancel.clone(), reply }) {
        return Err(CloakError::Connect("cannot start the shell thread".to_string()));
    }
    match rx.recv_timeout(Duration::from_millis(CALL_TIMEOUT_MS)) {
        Ok(r) => r,
        Err(_) => {
            cancel.store(true, Ordering::SeqCst);
            set_busy();
            Err(CloakError::Connect("the shell does not answer".to_string()))
        }
    }
}

/// True if the window is on the current native virtual desktop. If the check fails or
/// times out, the answer is true.
pub fn on_current_desktop(h: isize) -> bool {
    if is_busy() {
        return true;
    }
    let (reply, rx) = channel();
    if !send(Job::Desktop { h, reply }) {
        return true;
    }
    match rx.recv_timeout(Duration::from_millis(CALL_TIMEOUT_MS)) {
        Ok(b) => b,
        Err(_) => {
            set_busy();
            true
        }
    }
}

/// Queue the removal (`add` false) or the return (`add` true) of the taskbar button. It does not wait.
pub fn tab(h: isize, add: bool) {
    let _ = send(Job::Tab { h, add });
}

/// The shell restarted: make new objects on the next call.
pub fn reset() {
    BAD_UNTIL_MS.store(0, Ordering::SeqCst);
    let _ = send(Job::Reset);
}

struct State {
    backend: Option<Backend>,
    tabs: Option<ITaskbarList>,
    vdm: Option<IVirtualDesktopManager>,
}

impl State {
    fn backend(&mut self) -> Result<&Backend, CloakError> {
        if self.backend.is_none() {
            self.backend = Some(Backend::new()?);
        }
        self.backend.as_ref().ok_or_else(|| CloakError::Connect("no backend".to_string()))
    }

    /// One retry with a new connection after a connection failure (for example an explorer restart).
    fn cloak(&mut self, h: isize, cloak: bool) -> Result<(), CloakError> {
        let w = HWND(h as *mut std::ffi::c_void);
        match self.backend().and_then(|b| b.set_cloak(w, cloak)) {
            Err(CloakError::Connect(first)) => {
                self.backend = None;
                self.backend()
                    .and_then(|b| b.set_cloak(w, cloak))
                    .map_err(|e| CloakError::Connect(format!("{first}; retry: {e}")))
            }
            other => other,
        }
    }

    fn tab(&mut self, h: isize, add: bool) -> bool {
        let w = HWND(h as *mut std::ffi::c_void);
        for attempt in 0..2 {
            if self.tabs.is_none() {
                self.tabs = hide::new_taskbar_list().ok();
            }
            let r = self.tabs.as_ref().map(|l| unsafe { if add { l.AddTab(w) } else { l.DeleteTab(w) } });
            match r {
                Some(Ok(())) => return true,
                _ => {
                    if attempt == 0 {
                        self.tabs = None;
                    }
                }
            }
        }
        false
    }

    fn on_desktop(&mut self, h: isize) -> bool {
        if self.vdm.is_none() {
            self.vdm = unsafe { CoCreateInstance::<_, IVirtualDesktopManager>(&VirtualDesktopManager, None::<&IUnknown>, CLSCTX_ALL) }.ok();
        }
        match self.vdm.as_ref() {
            Some(m) => unsafe { m.IsWindowOnCurrentVirtualDesktop(HWND(h as *mut std::ffi::c_void)) }
                .map(|b| b.as_bool())
                .unwrap_or(true),
            None => true,
        }
    }
}

fn worker(rx: Receiver<Job>) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }
    let mut st = State { backend: None, tabs: None, vdm: None };
    while let Ok(job) = rx.recv() {
        match job {
            Job::Cloak { h, cloak, cancel, reply } => {
                if cancel.load(Ordering::SeqCst) {
                    continue; // the caller gave up
                }
                let _ = reply.send(st.cloak(h, cloak));
            }
            Job::Probe { reply } => {
                let _ = reply.send(st.backend().map(|_| ()));
            }
            Job::Desktop { h, reply } => {
                let _ = reply.send(st.on_desktop(h));
            }
            Job::Tab { h, add } => {
                if !st.tab(h, add) && add {
                    crate::win::on_tab_add_failed(h);
                }
            }
            Job::Reset => {
                st.backend = None;
                st.tabs = None;
                st.vdm = None;
            }
        }
    }
}
