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
//! - A call whose caller gave up is skipped if it has not started. A call that has already
//!   started cannot be stopped. It stays in `IN_FLIGHT` until it ends, and a show of that window
//!   is never complete (the window stays pending, with its record in hidden.json). When such a
//!   call ends after its caller gave up, the main thread gets a message (`win::on_late_shell_call`)
//!   and decides (see `util::late_action`).
//! - `close` is for the exit paths: the worker then starts no new job.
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
use windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;
use windows::core::IUnknown;

use crate::hide::{self, Backend, CloakError};

/// The main thread waits at most this long for one call.
pub const CALL_TIMEOUT_MS: u64 = 400;
/// After a timeout, calls fail at once for this long.
const BAD_MS: u64 = 5000;

enum Job {
    Cloak { h: isize, pid: u32, cloak: bool, cancel: Arc<AtomicBool>, reply: Sender<Result<(), CloakError>> },
    Probe { reply: Sender<Result<(), CloakError>> },
    Desktop { h: isize, reply: Sender<bool> },
    Tab { h: isize, add: bool },
    Reset,
}

static TX: Mutex<Option<Sender<Job>>> = Mutex::new(None);
/// Windows with a cloak or uncloak call that has started and not ended.
static IN_FLIGHT: Mutex<Vec<isize>> = Mutex::new(Vec::new());
/// Windows with a taskbar button call that has started and not ended.
static TAB_FLIGHT: Mutex<Vec<isize>> = Mutex::new(Vec::new());
/// Set by `close`: the worker starts no new job.
static CLOSED: AtomicBool = AtomicBool::new(false);
/// Taskbar AddTab calls that were queued and have not ended. A skipped one (after `close`) stays here.
static TAB_ADD_QUEUED: Mutex<Vec<isize>> = Mutex::new(Vec::new());
/// A busy period ended with a successful call (one flag for the back-off, one for the failure count).
static RECOVERED: AtomicBool = AtomicBool::new(false);
static RECOVERED_CLOAK: AtomicBool = AtomicBool::new(false);
static WAS_BUSY: AtomicBool = AtomicBool::new(false);

fn lock(v: &Mutex<Vec<isize>>) -> std::sync::MutexGuard<'_, Vec<isize>> {
    v.lock().unwrap_or_else(|e| e.into_inner())
}

/// True if a cloak or uncloak call of this window has started and not ended.
pub fn in_flight(h: isize) -> bool {
    lock(&IN_FLIGHT).contains(&h)
}

/// True if a taskbar button call of this window has started and not ended.
pub fn tab_in_flight(h: isize) -> bool {
    lock(&TAB_FLIGHT).contains(&h)
}

/// True if an AddTab call of this window is queued or has not ended.
pub fn add_tab_queued(h: isize) -> bool {
    lock(&TAB_ADD_QUEUED).contains(&h)
}

/// The windows with an AddTab call that has not ended (the exit path runs them itself).
pub fn queued_add_tabs() -> Vec<isize> {
    lock(&TAB_ADD_QUEUED).clone()
}

/// True if a taskbar call of this window can still change its button: started, or an AddTab queued.
pub fn tab_pending(h: isize) -> bool {
    tab_in_flight(h) || add_tab_queued(h)
}

/// True if a call of this window is not finished: a cloak call has started, or a taskbar call is pending.
pub fn unfinished(h: isize) -> bool {
    in_flight(h) || tab_pending(h)
}

/// The exit path starts: the worker thread starts no new job. A job that has started can still end later.
pub fn close() {
    CLOSED.store(true, Ordering::SeqCst);
}

/// True once after the shell calls work again after a busy period.
pub fn take_recovered() -> bool {
    RECOVERED.swap(false, Ordering::SeqCst)
}

/// Same, for the failure counter of the cloak backend.
pub fn take_recovered_for_cloak() -> bool {
    RECOVERED_CLOAK.swap(false, Ordering::SeqCst)
}

fn note_success() {
    if WAS_BUSY.swap(false, Ordering::SeqCst) {
        RECOVERED.store(true, Ordering::SeqCst);
        RECOVERED_CLOAK.store(true, Ordering::SeqCst);
    }
}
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
    WAS_BUSY.store(true, Ordering::SeqCst);
    BAD_UNTIL_MS.store(now_ms() + BAD_MS, Ordering::SeqCst);
}

fn send(job: Job) -> bool {
    let mut g = TX.lock().unwrap_or_else(|e| e.into_inner());
    let mut job = Some(job);
    for _ in 0..2 {
        if g.is_none() {
            let (tx, rx) = channel();
            if std::thread::Builder::new().name("indigo-shell-com".to_string()).spawn(move || worker(rx)).is_err() {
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
        return Err(CloakError::Busy("the shell did not answer a short time ago".to_string()));
    }
    let (reply, rx) = channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(HWND(h as *mut std::ffi::c_void), Some(&mut pid)) };
    if !send(Job::Cloak { h, pid, cloak, cancel: cancel.clone(), reply }) {
        return Err(CloakError::Connect("cannot start the shell thread".to_string()));
    }
    match rx.recv_timeout(Duration::from_millis(CALL_TIMEOUT_MS)) {
        Ok(r) => r,
        Err(_) => {
            // Tell the worker first, then look once more: an answer that came in the meantime counts.
            cancel.store(true, Ordering::SeqCst);
            if let Ok(r) = rx.try_recv() {
                return r;
            }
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
    if add {
        let mut q = lock(&TAB_ADD_QUEUED);
        if !q.contains(&h) {
            q.push(h);
        }
    }
    if !send(Job::Tab { h, add }) && add {
        lock(&TAB_ADD_QUEUED).retain(|&w| w != h);
        crate::win::on_tab_add_failed(h);
    }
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
        // After `close` the worker starts nothing new. A skipped AddTab stays in TAB_ADD_QUEUED.
        if CLOSED.load(Ordering::SeqCst) && !matches!(job, Job::Cloak { .. }) {
            continue;
        }
        match job {
            Job::Cloak { h, pid, cloak, cancel, reply } => {
                // In flight from the moment the job is taken, also if it is skipped.
                lock(&IN_FLIGHT).push(h);
                if cancel.load(Ordering::SeqCst) || CLOSED.load(Ordering::SeqCst) {
                    lock(&IN_FLIGHT).retain(|&w| w != h);
                    continue; // the caller gave up, or the exit path runs: the call does not start
                }
                let r = st.cloak(h, cloak);
                lock(&IN_FLIGHT).retain(|&w| w != h);
                if r.is_ok() {
                    note_success();
                }
                let delivered = reply.send(r).is_ok();
                // The caller gave up while the call ran: the main thread must look at the window.
                if !delivered || cancel.load(Ordering::SeqCst) {
                    crate::win::on_late_shell_call(h, pid, cloak);
                }
            }            Job::Probe { reply } => {
                let _ = reply.send(st.backend().map(|_| ()));
            }
            Job::Desktop { h, reply } => {
                let r = st.on_desktop(h);
                note_success();
                let _ = reply.send(r);
            }
            Job::Tab { h, add } => {
                lock(&TAB_FLIGHT).push(h);
                let ok = st.tab(h, add);
                lock(&TAB_FLIGHT).retain(|&w| w != h);
                if add {
                    lock(&TAB_ADD_QUEUED).retain(|&w| w != h);
                }
                if ok {
                    note_success();
                } else if add {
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
