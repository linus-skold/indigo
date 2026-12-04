//! Win32 layer: monitors, window events, hotkeys, tray icon, and action execution.

use std::cell::RefCell;
use std::collections::HashMap;
use std::time::{Duration, Instant};
use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};

use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, PCWSTR, w};

use crate::anim::{self, Animator, Geo};
use crate::hide::{self, Backend, CloakError};
use crate::model::{self, Action, Hwnd, Model};
use crate::overlay::Overlay;
use crate::overview::{self, CardData, WM_OV_CLOSE, WM_OV_PICK, WinRow};
use crate::ovlayout;
use crate::shell;
use crate::util::{self, HiddenEntry, Method};

// ---- Hotkey configuration (all hotkeys are defined here) ----
const BASE_MODS: HOT_KEY_MODIFIERS = HOT_KEY_MODIFIERS(MOD_WIN.0 | MOD_CONTROL.0 | MOD_ALT.0 | MOD_NOREPEAT.0);
// No MOD_WIN: the shell uses Win+arrow for window snapping and wins.
const NAV_MODS: HOT_KEY_MODIFIERS = HOT_KEY_MODIFIERS(MOD_CONTROL.0 | MOD_ALT.0 | MOD_NOREPEAT.0);
const MOVE_MODS: HOT_KEY_MODIFIERS = HOT_KEY_MODIFIERS(BASE_MODS.0 | MOD_SHIFT.0);
// Move the foreground window to the previous or next workspace (a new one at the end).
const NAV_MOVE_MODS: HOT_KEY_MODIFIERS = HOT_KEY_MODIFIERS(NAV_MODS.0 | MOD_SHIFT.0);
const ID_SWITCH: i32 = 100; // + workspace number
const ID_MOVE: i32 = 200; // + workspace number
const ID_PREV: i32 = 300;
const ID_NEXT: i32 = 301;
const ID_MOVE_PREV: i32 = 302;
const ID_MOVE_NEXT: i32 = 303;
// Ctrl+Alt+Up opens or closes the workspace overview. Ctrl+Alt+Down closes it.
const ID_OVERVIEW: i32 = 304;
const ID_OVERVIEW_CLOSE: i32 = 305;
/// Number keys 1..=9 are registered. A key beyond the number of workspaces does nothing.
const NUMBER_KEYS: i32 = 9;

const WM_TRAY: u32 = WM_APP + 1;
const WM_APP_EVENT: u32 = WM_APP + 2;
/// The shell thread tells the main thread: a call ended after its caller gave up (wParam: window, lParam: 1 = cloak).
const WM_LATE_CALL: u32 = WM_APP + 4;
/// The shell thread tells the main thread: AddTab failed (wParam: window).
const WM_TAB_FAILED: u32 = WM_APP + 5;
const MENU_EXIT: usize = 1;
const TIMER_VERIFY: usize = 1;
const TIMER_RETRY: usize = 2;
const TIMER_ANIM: usize = 3;
/// The main thread removes the overlays this long after a slide starts, if the worker did not.
const ANIM_BACKSTOP_MS: u32 = anim::spring::WATCHDOG_MS as u32 + 100;
const MAX_REHIDE: u32 = 3;
const VERIFY_MS: u32 = 300;

/// Mirror of the hidden windows. Exit paths, the panic hook and the console
/// handler use this list. They run when the app state may be locked or gone.
static HIDDEN: Mutex<Vec<HiddenEntry>> = Mutex::new(Vec::new());
static MAIN_HWND: AtomicIsize = AtomicIsize::new(0);
const TRAY_ID: u32 = 1;

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    static HOOKS: RefCell<Vec<HWINEVENTHOOK>> = const { RefCell::new(Vec::new()) };
    static TASKBAR_CREATED: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Retry state of one pending window.
struct Backoff {
    next: Instant,
    delay: Duration,
    last_log: Option<Instant>,
    touched: Instant,
}

struct App {
    model: Model,
    overlay: Overlay,
    /// Per window: start of the try window and number of re-hides.
    rehide: HashMap<Hwnd, (Instant, u32)>,
    /// Per window: time of the last hide that we posted.
    last_hide: HashMap<Hwnd, Instant>,
    /// Time of the last workspace switch.
    last_switch: Option<Instant>,
    /// Per monitor: time of the last automatic switch (focus on a hidden window).
    last_auto: HashMap<String, Instant>,
    /// The slide animation. None if INDIGO_NO_ANIM is set.
    anim: Option<Animator>,
    /// Retry state of the pending windows.
    backoff: HashMap<Hwnd, Backoff>,
    /// The workspace overview, if it is open.
    overview: Option<OverviewState>,
}

/// An open workspace overview.
struct OverviewState {
    monitor: String,
    /// The window that had the focus before the overview opened.
    prev_fg: Option<Hwnd>,
    /// The number of this overview. A message with another number is stale.
    seq: u32,
}

fn hw(h: Hwnd) -> HWND {
    HWND(h as *mut c_void)
}

fn id_of(h: HWND) -> Hwnd {
    h.0 as isize
}

fn pid_of(h: HWND) -> u32 {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(h, Some(&mut pid)) };
    pid
}

fn alive(h: Hwnd) -> bool {
    unsafe { IsWindow(Some(hw(h))).as_bool() }
}

// ---- Hidden window list: shared state, file and restore ----

/// Hide method of each window that is hidden now (or is about to be hidden).
static METHODS: Mutex<Vec<(Hwnd, Method)>> = Mutex::new(Vec::new());
/// Windows that must be uncloaked but are not (the uncloak failed, or the window is on
/// another native desktop). They stay in hidden.json and in the mirror. A timer retries them.
static PENDING: Mutex<Vec<Hwnd>> = Mutex::new(Vec::new());
/// Windows whose taskbar button indigo removed (DeleteTab), or is about to remove. Every restore
/// path must add the button again (AddTab).
static TABS: Mutex<Vec<Hwnd>> = Mutex::new(Vec::new());
/// False if the cloak backend does not work. Then all hides use SWP_HIDEWINDOW.
static CLOAK_ENABLED: AtomicBool = AtomicBool::new(false);
/// Number of connection failures in a row (per-window failures do not count).
static CLOAK_FAILS: AtomicU32 = AtomicU32::new(0);
const MAX_CLOAK_FAILS: u32 = 3;
const RETRY_MS: u32 = 1000;

/// Where an uncloak call goes.
enum Src<'a> {
    /// The shell thread (normal operation, with time limits).
    Shared,
    /// New objects that the caller made (None: it could not connect).
    Fresh(Option<&'a Backend>, Option<&'a ITaskbarList>),
}

fn lock_hidden() -> std::sync::MutexGuard<'static, Vec<HiddenEntry>> {
    HIDDEN.lock().unwrap_or_else(|e| e.into_inner())
}

fn lock_methods() -> std::sync::MutexGuard<'static, Vec<(Hwnd, Method)>> {
    METHODS.lock().unwrap_or_else(|e| e.into_inner())
}

fn lock_tabs() -> std::sync::MutexGuard<'static, Vec<Hwnd>> {
    TABS.lock().unwrap_or_else(|e| e.into_inner())
}

fn has_tab(h: Hwnd) -> bool {
    lock_tabs().contains(&h)
}

fn set_tab(h: Hwnd) {
    let mut t = lock_tabs();
    if !t.contains(&h) {
        t.push(h);
    }
}

/// Queue the removal or the return of a taskbar button (the shell thread does it; nobody waits).
fn tab_call(h: Hwnd, add: bool) {
    shell::tab(h, add);
}

fn post_to_main(msg: u32, wp: usize, lp: isize) {
    let main = MAIN_HWND.load(Ordering::SeqCst);
    if main != 0 {
        unsafe {
            let _ = PostMessageW(Some(hw(main)), msg, WPARAM(wp), LPARAM(lp));
        }
    }
}

/// The shell thread could not add the taskbar button again. The main thread makes the window
/// pending (it is the only writer of the list and of hidden.json).
pub fn on_tab_add_failed(h: Hwnd) {
    post_to_main(WM_TAB_FAILED, h as usize, 0);
}

/// A shell call ended after its caller gave up. The main thread decides what to do.
pub fn on_late_shell_call(h: Hwnd, pid: u32, cloak: bool) {
    // lParam: bit 0 = cloak call, the other bits = the process id of the window (HWND reuse).
    post_to_main(WM_LATE_CALL, h as usize, ((pid as isize) << 1) | isize::from(cloak));
}

/// Make sure that the mirror and the file hold a record of a window (it is pending).
fn ensure_record(h: Hwnd) {
    let mut m = lock_hidden();
    if !m.iter().any(|e| e.hwnd == h) {
        m.push(HiddenEntry { hwnd: h, pid: pid_of(hw(h)), method: Method::Cloak, tab_removed: has_tab(h) });
        util::save_hidden(&m);
    }
}
fn lock_pending() -> std::sync::MutexGuard<'static, Vec<Hwnd>> {
    PENDING.lock().unwrap_or_else(|e| e.into_inner())
}

fn add_pending(h: Hwnd) {
    let mut p = lock_pending();
    if !p.contains(&h) {
        p.push(h);
    }
}

fn remove_pending(h: Hwnd) {
    lock_pending().retain(|&w| w != h);
}

fn preferred_method() -> Method {
    if CLOAK_ENABLED.load(Ordering::SeqCst) { Method::Cloak } else { Method::Hide }
}

fn method_of(h: Hwnd) -> Option<Method> {
    lock_methods().iter().find(|(w, _)| *w == h).map(|(_, m)| *m)
}

fn set_method(h: Hwnd, m: Method) {
    let mut v = lock_methods();
    match v.iter_mut().find(|(w, _)| *w == h) {
        Some(e) => e.1 = m,
        None => v.push((h, m)),
    }
}

/// Cloak or uncloak through the shell thread (with a time limit).
fn cloak_call(h: Hwnd, cloak: bool) -> Result<(), CloakError> {
    shell::cloak(h, cloak)
}

/// True if the window is on the current native virtual desktop (documented
/// IVirtualDesktopManager, asked on the shell thread). If the check fails, the answer is true.
fn on_current_desktop(h: Hwnd) -> bool {
    shell::on_current_desktop(h)
}

/// Write the list of hidden windows (with PID and method) to the mirror and to hidden.json.
/// Pending windows are part of the list.
fn sync_hidden(list: &[Hwnd]) {
    let old = lock_hidden().clone();
    let pending = lock_pending().clone();
    let entries = util::merge_entries(list, &pending, &old, |h| pid_of(hw(h)), method_of, has_tab);
    util::save_hidden(&entries);
    lock_methods().retain(|(h, _)| entries.iter().any(|e| e.hwnd == *h));
    lock_tabs().retain(|h| entries.iter().any(|e| e.hwnd == *h));
    *lock_hidden() = entries;
}

/// Show a window only if it has the recorded owner process (HWND reuse). A PID of 0 is never valid.
fn same_window(e: &HiddenEntry) -> bool {
    e.pid != 0 && alive(e.hwnd) && pid_of(hw(e.hwnd)) == e.pid
}

thread_local! {
    /// Windows that we showed a short time ago. A show can be asynchronous, so the
    /// visible state can lag for a short time.
    static RECENT_SHOWN: RefCell<HashMap<Hwnd, Instant>> = RefCell::new(HashMap::new());
}
const SHOW_GRACE: Duration = Duration::from_millis(750);

fn recently_shown(h: Hwnd) -> bool {
    RECENT_SHOWN
        .try_with(|r| r.borrow().get(&h).is_some_and(|t| t.elapsed() < SHOW_GRACE))
        .unwrap_or(false)
}

/// True if the window shows on screen: visible and not cloaked.
fn is_visible(h: Hwnd) -> bool {
    let shown = unsafe { IsWindowVisible(hw(h)).as_bool() } && hide::cloaked_state(hw(h)) == 0;
    shown || recently_shown(h)
}

/// True if a window that we hid still shows. A cloaked window stays "visible" to
/// `IsWindowVisible`, so the check depends on the method.
fn shown_despite_hide(h: Hwnd) -> bool {
    match method_of(h) {
        Some(Method::Cloak) => hide::cloaked_state(hw(h)) == 0,
        _ => unsafe { IsWindowVisible(hw(h)).as_bool() },
    }
}

fn swp(h: Hwnd, visible: bool) {
    let flag = if visible { SWP_SHOWWINDOW } else { SWP_HIDEWINDOW };
    // SetWindowPos keeps the minimized and maximized state of the window.
    // SWP_ASYNCWINDOWPOS: a hung app must not block this thread or the exit path.
    let r = unsafe {
        SetWindowPos(
            hw(h),
            None,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS | flag,
        )
    };
    if let Err(e) = r {
        log::warn!("cannot {} window {h:#x}: {e}", if visible { "show" } else { "hide" });
    }
}

/// Undo a hide that used `method`. It is Ok if the window is not cloaked after the call and the
/// taskbar button is back (or queued). A cloaked window is always uncloaked, also when `method` is
/// Hide: a cloak call that reported a failure can still have cloaked the window.
/// It does not log: the caller decides (the retry must not fill the log).
fn show_with(h: Hwnd, method: Method, src: Src, tab: bool) -> Result<(), String> {
    if !alive(h) {
        return Ok(());
    }
    let w = hw(h);
    let mut problem = None;
    if method == Method::Cloak || hide::still_cloaked(w) {
        // The call goes to the shell, not to the app. A hung app does not block it.
        let (ok, err) = hide::uncloak_and_verify(w, || match src {
            Src::Shared => cloak_call(h, false),
            Src::Fresh(Some(b), _) => b.set_cloak(w, false),
            Src::Fresh(None, _) => Err(CloakError::Connect("no backend".to_string())),
        });
        if !ok {
            problem = Some(format!("still cloaked: {}", err.map_or_else(|| "no error".to_string(), |e| e.to_string())));
        }
    }
    // Only a window that was hidden with SWP gets an SWP show. A window with method Cloak that is
    // not visible (for example closed to the tray) must stay as it is: an entry that is processed
    // twice (after an exit that did not finish) must not show it. A cloak that fell back to SWP
    // has the method Hide in the record.
    if method == Method::Hide {
        swp(h, true);
    }
    let _ = RECENT_SHOWN.try_with(|m| {
        let mut m = m.borrow_mut();
        m.retain(|_, t| t.elapsed() < SHOW_GRACE);
        m.insert(h, Instant::now());
    });
    // Give the taskbar button back. This is done on every path, also if the cloak failed:
    // a window must not stay without a button. In normal operation the shell thread does it
    // (a failure makes the window pending). The exit paths wait for it on their helper thread.
    if tab {
        match src {
            Src::Shared => tab_call(h, true),
            Src::Fresh(_, Some(l)) => {
                if unsafe { l.AddTab(w) }.is_err() {
                    problem.get_or_insert_with(|| "cannot add the taskbar button".to_string());
                }
            }
            Src::Fresh(_, None) => {
                problem.get_or_insert_with(|| "no taskbar list".to_string());
            }
        }
    }
    // A cloak call of this window can still be running (a late one can land after this show).
    // Then the show is not complete: the window stays pending, with its record.
    if problem.is_none() {
        problem = util::show_problem(hide::still_cloaked(w), shell::in_flight(h)).map(str::to_string);
    }
    match problem {
        None => Ok(()),
        Some(p) => Err(p),
    }
}
/// Hide a window, then remove its taskbar button.
fn hide_window(h: Hwnd) {
    hide_window_inner(h);
    if alive(h) && has_tab(h) {
        tab_call(h, false);
    }
}

/// Write method Hide into the record of a window (mirror and hidden.json).
fn persist_hide_method(h: Hwnd) {
    let mut m = lock_hidden();
    if util::set_entry_method(&mut m, h, Method::Hide, pid_of(hw(h)), has_tab(h)) {
        util::save_hidden(&m);
    }
}

fn hide_window_inner(h: Hwnd) {
    if !alive(h) {
        return;
    }
    remove_pending(h);
    if method_of(h) == Some(Method::Cloak) {
        // The shell worked again after a busy period: the old failures do not count.
        if shell::take_recovered_for_cloak() {
            CLOAK_FAILS.store(0, Ordering::SeqCst);
        }
        match cloak_call(h, true) {
            Ok(()) => {
                CLOAK_FAILS.store(0, Ordering::SeqCst);
                let _ = RECENT_SHOWN.try_with(|m| m.borrow_mut().remove(&h));
                return;
            }
            Err(e) => {
                log::warn!("cannot cloak window {h:#x}, use hide: {e}");
                set_method(h, Method::Hide);
                // The record must say Hide BEFORE the window is hidden with SWP. A panic or a kill
                // after this point still leaves a record that makes the restore show the window.
                persist_hide_method(h);
                // Only connection failures count. A failure for one window does not turn cloak off.
                if matches!(e, CloakError::Connect(_)) && CLOAK_FAILS.fetch_add(1, Ordering::SeqCst) + 1 >= MAX_CLOAK_FAILS {
                    log::error!("cloak connection failed {MAX_CLOAK_FAILS} times: use hide for all windows");
                    CLOAK_ENABLED.store(false, Ordering::SeqCst);
                }
            }
        }
    }
    swp(h, false);
    let _ = RECENT_SHOWN.try_with(|m| m.borrow_mut().remove(&h));
}

/// Show a window that the model no longer hides. If this is not possible now, the window
/// becomes pending: it stays in hidden.json, and a timer tries again.
fn show_window(h: Hwnd) {
    if !alive(h) {
        remove_pending(h);
        return;
    }
    let method = method_of(h).unwrap_or(Method::Hide);
    if !on_current_desktop(h) {
        // Another native desktop. Do not uncloak now. Do it when the window is on the current desktop.
        log::info!("window {h:#x} is on another native desktop: uncloak later");
        add_pending(h);
        arm_retry();
    } else if let Err(e) = show_with(h, method, Src::Shared, has_tab(h)) {
        log::error!("window {h:#x} is not shown completely: {e}");
        add_pending(h);
        arm_retry();
    } else {
        remove_pending(h);
    }
}
/// Undo the hides of these entries (the exit paths and the crash recovery use it).
/// Phase 1 needs no COM: every window gets an SWP show. A hung explorer cannot stop this.
/// Phase 2 does the uncloak and the AddTab on a helper thread with its own COM objects. It gets
/// `budget` in total. An entry that failed or did not finish in time is returned: the caller
/// keeps it in hidden.json. A COM object is made only if an entry needs it.
fn restore_entries(entries: Vec<HiddenEntry>, tab_only: Vec<Hwnd>, budget: Duration) -> Vec<HiddenEntry> {
    // Only the windows that were hidden with SWP (see `show_with`). Cloaked windows need COM.
    for e in entries.iter().filter(|e| util::restore_uses_swp(e.method)) {
        if alive(e.hwnd) {
            swp(e.hwnd, true);
        }
    }
    // A cloak or a taskbar call that has started can still end after this function: unfinished.
    let unfinished: Vec<HiddenEntry> = entries.iter().copied().filter(|e| shell::unfinished(e.hwnd)).collect();
    let need: Vec<HiddenEntry> = entries
        .into_iter()
        .filter(|e| alive(e.hwnd) && (e.method == Method::Cloak || e.tab_removed || hide::still_cloaked(hw(e.hwnd))))
        .collect();
    // Windows that only wait for an AddTab (their record is already gone: the shell thread had queued it).
    let tab_only: Vec<Hwnd> = tab_only.into_iter().filter(|&h| alive(h) && !need.iter().any(|e| e.hwnd == h)).collect();
    if need.is_empty() && tab_only.is_empty() {
        return unfinished;
    }
    let results: std::sync::Arc<Mutex<Vec<Hwnd>>> = std::sync::Arc::new(Mutex::new(Vec::new()));
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let (list, only, done) = (need.clone(), tab_only.clone(), results.clone());
    let spawned = std::thread::Builder::new().name("indigo-restore".to_string()).spawn(move || {
        let mut backend: Option<Backend> = None;
        let mut backend_tried = false;
        let mut tabs: Option<ITaskbarList> = None;
        let mut tabs_tried = false;
        for e in list {
            if (e.method == Method::Cloak || hide::still_cloaked(hw(e.hwnd))) && !backend_tried {
                backend_tried = true;
                backend = Backend::new().ok();
            }
            if e.tab_removed && !tabs_tried {
                tabs_tried = true;
                tabs = hide::new_taskbar_list().ok();
            }
            if show_with(e.hwnd, e.method, Src::Fresh(backend.as_ref(), tabs.as_ref()), e.tab_removed).is_ok() {
                done.lock().unwrap_or_else(|x| x.into_inner()).push(e.hwnd);
            }
            let _ = tx.send(());
        }
        for h in only {
            if !tabs_tried {
                tabs_tried = true;
                tabs = hide::new_taskbar_list().ok();
            }
            if tabs.as_ref().is_some_and(|l| unsafe { l.AddTab(hw(h)) }.is_ok()) {
                done.lock().unwrap_or_else(|x| x.into_inner()).push(h);
            }
            let _ = tx.send(());
        }
    });
    if spawned.is_ok() {
        let deadline = Instant::now() + budget;
        while results.lock().unwrap_or_else(|x| x.into_inner()).len() < need.len() + tab_only.len() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() || rx.recv_timeout(left).is_err() {
                break;
            }
        }
    }
    let ok = results.lock().unwrap_or_else(|x| x.into_inner()).clone();
    let mut failed: Vec<HiddenEntry> = need.into_iter().filter(|e| !ok.contains(&e.hwnd)).collect();
    // A window that waits for an AddTab and did not get it stays recorded (the next start adds the button).
    for h in tab_only.into_iter().filter(|h| !ok.contains(h)) {
        failed.push(HiddenEntry { hwnd: h, pid: pid_of(hw(h)), method: Method::Cloak, tab_removed: true });
    }
    // A call in flight is unfinished, also if the helper reported success.
    for e in unfinished {
        if !failed.iter().any(|f| f.hwnd == e.hwnd) {
            failed.push(e);
        }
    }
    for e in failed.iter_mut() {
        // A taskbar call that is still running (or an AddTab that never ran) leaves the button wrong.
        if shell::tab_pending(e.hwnd) {
            e.tab_removed = true;
        }
    }
    failed
}

/// Time that the exit paths give to the uncloak and the AddTab calls.
const RESTORE_BUDGET: Duration = Duration::from_secs(2);

/// Show every window that the app hid. This needs no app state. It never uses the objects of
/// the main thread (it can be inside a COM call), and it never waits longer than `RESTORE_BUDGET`.
/// Windows that stay cloaked, or without a taskbar button, remain in hidden.json.
pub fn restore_all_hidden() {
    // The shell thread starts no new job from now (a late DeleteTab must not follow our AddTab).
    shell::close();
    // First remove every animation overlay. A overlay must never cover the restored windows.
    anim::destroy_all();
    let list = std::mem::take(&mut *lock_hidden());
    let entries: Vec<HiddenEntry> = list.into_iter().filter(same_window).collect();
    // AddTab calls that the shell thread did not run (the queue is closed): run them here.
    let queued: Vec<Hwnd> = shell::queued_add_tabs().into_iter().filter(|h| !entries.iter().any(|e| e.hwnd == *h)).collect();
    let failed = restore_entries(entries, queued, RESTORE_BUDGET);
    lock_methods().clear();
    lock_tabs().clear();
    lock_pending().clear();
    util::save_hidden(&failed);
    *lock_hidden() = failed;
}

/// Crash recovery. Show windows that a dead instance left hidden. A window that stays cloaked
/// stays in the file and becomes pending.
fn recover_from_file() {
    let entries: Vec<HiddenEntry> = util::load_hidden().into_iter().filter(same_window).collect();
    for e in &entries {
        log::info!("recover window {:#x} ({:?}, tab removed: {})", e.hwnd, e.method, e.tab_removed);
    }
    let failed = restore_entries(entries, Vec::new(), RESTORE_BUDGET);
    util::save_hidden(&failed);
    if !failed.is_empty() {
        log::error!("{} window(s) could not be restored completely: retry later", failed.len());
        lock_pending().extend(failed.iter().map(|e| e.hwnd));
        *lock_hidden() = failed;
        arm_retry();
    }
}
/// Start the one-shot timer that removes the animation overlays if the worker did not.
fn arm_anim_backstop() {
    let main = MAIN_HWND.load(Ordering::SeqCst);
    if main != 0 {
        unsafe { SetTimer(Some(hw(main)), TIMER_ANIM, ANIM_BACKSTOP_MS, None) };
    }
}

/// Start the one-shot timer that retries the pending uncloaks (in `ms` milliseconds).
fn arm_retry_in(ms: u32) {
    let main = MAIN_HWND.load(Ordering::SeqCst);
    if main != 0 {
        unsafe { SetTimer(Some(hw(main)), TIMER_RETRY, ms, None) };
    }
}

fn arm_retry() {
    arm_retry_in(RETRY_MS);
}
pub fn remove_tray() {
    let h = MAIN_HWND.load(Ordering::SeqCst);
    if h != 0 {
        let nid = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hw(h),
            uID: TRAY_ID,
            ..Default::default()
        };
        unsafe {
            let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
        }
    }
}

// ---- Monitors ----

fn monitor_info(hm: HMONITOR) -> Option<MONITORINFOEXW> {
    let mut mi = MONITORINFOEXW::default();
    mi.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    unsafe { GetMonitorInfoW(hm, &mut mi as *mut MONITORINFOEXW as *mut MONITORINFO) }
        .as_bool()
        .then_some(mi)
}

fn monitor_name(hm: HMONITOR) -> Option<String> {
    let mi = monitor_info(hm)?;
    let len = mi.szDevice.iter().position(|&c| c == 0).unwrap_or(mi.szDevice.len());
    Some(String::from_utf16_lossy(&mi.szDevice[..len]))
}

fn enum_monitors() -> Vec<HMONITOR> {
    unsafe extern "system" fn cb(hm: HMONITOR, _: HDC, _: *mut RECT, lp: LPARAM) -> BOOL {
        let v = unsafe { &mut *(lp.0 as *mut Vec<HMONITOR>) };
        v.push(hm);
        TRUE
    }
    let mut v: Vec<HMONITOR> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(cb), LPARAM(&mut v as *mut _ as isize));
    }
    v
}

/// Place of a monitor and of its work area (the area without the taskbar), in physical pixels.
fn monitor_geo(name: &str) -> Option<Geo> {
    enum_monitors().into_iter().find_map(|hm| {
        let mi = monitor_info(hm)?;
        (monitor_name(hm).as_deref() == Some(name))
            .then_some(Geo { monitor: hm.0 as isize, mon_rect: mi.monitorInfo.rcMonitor, work: mi.monitorInfo.rcWork })
    })
}

fn find_monitor(name: &str) -> Option<(HMONITOR, RECT)> {
    enum_monitors().into_iter().find_map(|hm| {
        let mi = monitor_info(hm)?;
        (monitor_name(hm).as_deref() == Some(name)).then_some((hm, mi.monitorInfo.rcMonitor))
    })
}

/// Monitor of a window. A minimized window uses its restored position.
fn monitor_of_window(h: HWND) -> Option<String> {
    unsafe {
        let hm = if IsIconic(h).as_bool() {
            let mut wp = WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
            GetWindowPlacement(h, &mut wp).ok()?;
            MonitorFromRect(&wp.rcNormalPosition, MONITOR_DEFAULTTONEAREST)
        } else {
            MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST)
        };
        monitor_name(hm)
    }
}

// ---- Window filter ----

fn is_manageable(h: HWND) -> bool {
    unsafe {
        if !IsWindow(Some(h)).as_bool() || !IsWindowVisible(h).as_bool() {
            return false;
        }
        if GetAncestor(h, GA_ROOT) != h {
            return false;
        }
        if GetWindow(h, GW_OWNER).is_ok_and(|o| !o.0.is_null()) {
            return false;
        }
        let style = GetWindowLongW(h, GWL_STYLE) as u32;
        let ex = GetWindowLongW(h, GWL_EXSTYLE) as u32;
        if style & WS_CHILD.0 != 0 {
            return false;
        }
        if ex & WS_EX_TOOLWINDOW.0 != 0 && ex & WS_EX_APPWINDOW.0 == 0 {
            return false;
        }
        // Skip windows that others cloaked (other native virtual desktops, suspended UWP apps).
        // A window that we cloaked and showed a moment ago can still look cloaked.
        if hide::cloaked_state(h) != 0 && !recently_shown(id_of(h)) {
            return false;
        }
        if GetWindowTextLengthW(h) == 0 {
            return false;
        }
        if pid_of(h) == GetCurrentProcessId() {
            return false;
        }
        let mut class = [0u16; 64];
        let n = GetClassNameW(h, &mut class).max(0) as usize;
        let class = String::from_utf16_lossy(&class[..n]);
        !matches!(
            class.as_str(),
            "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
        )
    }
}

// ---- App logic ----

impl App {
    /// Change the model with `f`, then run the actions that it returns.
    /// Before the actions run, the saved list holds the old and the new hidden windows.
    /// A hang or a crash during the actions then cannot lose a window.
    fn apply(&mut self, f: impl FnOnce(&mut Model) -> Vec<Action>) {
        let before = self.model.hidden_windows();
        let actions = f(&mut self.model);
        // Removed workspaces: forget their snapshots.
        for (mon, ws) in self.model.take_removed() {
            if let Some(an) = self.anim.as_mut() {
                an.invalidate(&mon, Some(ws));
            }
        }
        let after = self.model.hidden_windows();
        if actions.is_empty() {
            if before != after {
                sync_hidden(&after);
            }
            return;
        }
        // Record the method before the first save, so the file says how to undo each hide.
        for a in &actions {
            if let Action::Hide(h) = a {
                if method_of(*h).is_none() {
                    set_method(*h, preferred_method());
                }
                // The list says that the taskbar button may be gone, before it is removed.
                set_tab(*h);
            }
        }
        let mut both = before;
        both.extend(after.iter().copied());
        both.sort_unstable();
        both.dedup();
        sync_hidden(&both);
        let mut hid = false;
        let mut shown = false;
        for a in actions {
            match a {
                Action::Hide(h) => {
                    hid = true;
                    self.last_hide.insert(h, Instant::now());
                    hide_window(h)
                }
                Action::Show(h) => {
                    shown = true;
                    show_window(h)
                }
                // The model names a window to focus, but the focus is decided after the whole user
                // action (`focus_after_user_action`). A background change must never take the focus.
                Action::Focus(_) => {}
            }
        }
        // Save again: a cloak can have fallen back to hide, and some windows are shown now.
        if both != after || hid || shown {
            sync_hidden(&after);
        }
        if hid {
            // Check later that the hide worked. Hides are asynchronous.
            arm_verify();
        }
    }

    /// Hide a window again that an app showed, or that did not hide.
    /// After `MAX_REHIDE` tries in a short time, give up and keep the window visible.
    fn rehide(&mut self, id: Hwnd) {
        let now = Instant::now();
        let e = self.rehide.entry(id).or_insert((now, 0));
        if e.0.elapsed() > Duration::from_secs(5) {
            *e = (now, 0);
        }
        e.1 += 1;
        if e.1 > MAX_REHIDE {
            if e.1 == MAX_REHIDE + 1 {
                log::warn!("window {id:#x} does not stay hidden (elevated or self-showing): give up");
            }
            // Hides are asynchronous and some can still wait in the queue of the app.
            // Post a show first. The queue is FIFO, so the window ends visible.
            show_window(id);
            self.apply(|m| {
                m.unmark_hidden(id);
                Vec::new()
            });
            return;
        }
        self.apply(|_| vec![Action::Hide(id)]);
    }

    /// Timer: try again to uncloak the pending windows (failed uncloak, other native desktop,
    /// missing taskbar button). Each window has its own back-off (1 s, 2 s, 4 s ... 60 s). A
    /// failure is logged the first time and then at most once a minute. hidden.json is written only
    /// when the list changes.
    fn retry_pending(&mut self) {
        // The shell works again after a busy period: try everything at once, from a delay of 1 s.
        if shell::take_recovered() {
            self.backoff.clear();
        }
        let list: Vec<Hwnd> = lock_pending().clone();
        let now = Instant::now();
        let mut changed = false;
        if !list.is_empty() {
            let mirror = lock_hidden().clone();
            for &h in &list {
                let entry = mirror.iter().find(|e| e.hwnd == h);
                if !alive(h) || entry.is_none_or(|e| !same_window(e)) || self.model.is_hidden(h) {
                    // Dead, a reused HWND, or hidden again by the model: not pending any more.
                    remove_pending(h);
                    self.backoff.remove(&h);
                    changed = true;
                    continue;
                }
                let b = self.backoff.entry(h).or_insert(Backoff { next: now, delay: Duration::from_secs(1), last_log: None, touched: now });
                if now < b.next {
                    continue;
                }
                b.touched = now;
                if !on_current_desktop(h) {
                    b.next = now + b.delay; // wait for the native desktop switch
                    continue;
                }
                let method = entry.map_or(Method::Cloak, |e| e.method);
                match show_with(h, method, Src::Shared, entry.is_some_and(|e| e.tab_removed)) {
                    Ok(()) => {
                        log::info!("window {h:#x} restored on retry");
                        remove_pending(h);
                        changed = true;
                        // The delay starts again at 1 s. The entry stays for a while: a late AddTab
                        // failure makes the window pending again, and the next try waits 1 s.
                        b.delay = Duration::from_secs(1);
                        b.next = now + b.delay;
                    }
                    Err(e) => {
                        if b.last_log.is_none_or(|t| t.elapsed() >= Duration::from_secs(60)) {
                            log::error!("window {h:#x} still not restored (next try in {:?}): {e}", b.delay * 2);
                            b.last_log = Some(now);
                        }
                        b.delay = (b.delay * 2).min(Duration::from_secs(60));
                        b.next = now + b.delay;
                    }
                }
            }
        }
        let pending = lock_pending().clone();
        self.backoff.retain(|h, b| pending.contains(h) || b.touched.elapsed() < Duration::from_secs(120));
        if changed {
            sync_hidden(&self.model.hidden_windows());
        }
        // The next try: the earliest due time of a pending window.
        let next = pending.iter().filter_map(|h| self.backoff.get(h).map(|b| b.next)).min();
        if let Some(n) = next {
            let ms = n.saturating_duration_since(Instant::now()).as_millis().clamp(250, 60_000) as u32;
            arm_retry_in(ms);
        } else if !pending.is_empty() {
            arm_retry();
        }
    }

    /// The shell thread says that AddTab failed for a window. The window is pending, with a record.
    fn handle_tab_failed(&mut self, h: Hwnd) {
        if !alive(h) {
            return;
        }
        set_tab(h);
        add_pending(h);
        ensure_record(h);
        self.backoff.remove(&h);
        arm_retry();
    }

    /// A shell call ended after its caller gave up. See `util::late_action`.
    fn handle_late_call(&mut self, h: Hwnd, pid: u32, cloak: bool) {
        // The handle can belong to another window now (HWND reuse): compare the process.
        let same = alive(h) && pid_of(hw(h)) == pid;
        match util::late_action(same, self.model.is_hidden(h), cloak) {
            util::LateAction::Nothing => {}
            util::LateAction::KeepHidden => log::info!("window {h:#x}: a late cloak landed, the window is hidden"),
            util::LateAction::MakePending => {
                log::warn!("window {h:#x}: a late cloak landed, but the window must show: pending");
                add_pending(h);
                ensure_record(h);
                self.backoff.remove(&h);
                arm_retry();
            }
            util::LateAction::Verify => arm_verify(),
        }
    }

    /// The shell came back: try the pending windows at once.
    fn reset_backoff(&mut self) {
        self.backoff.clear();
    }

    /// After a restart of the shell: remove the taskbar buttons of the hidden windows again.
    fn delete_tabs_again(&mut self) {
        for h in self.model.hidden_windows() {
            if alive(h) && has_tab(h) {
                tab_call(h, false);
            }
        }
    }
    /// Timer: find windows that the model calls hidden but that are visible.
    fn verify_hidden(&mut self) {
        for id in self.model.hidden_windows() {
            if alive(id) && shown_despite_hide(id) {
                self.rehide(id);
            }
        }
    }
    fn refresh_monitors(&mut self) {
        // The old overview shows the old geometry. Close it also if the monitor list is empty.
        self.close_overview(false);
        let names: Vec<String> = enum_monitors().into_iter().filter_map(monitor_name).collect();
        if names.is_empty() {
            return;
        }
        self.apply(|m| m.set_monitors(&names));
        self.scan();
        // New geometry: drop the old animation workers and snapshots, then prepare the new ones.
        if self.anim.is_some() {
            self.anim = Some(Animator::new_after_reset(self.anim.take()));
            self.warm_anim();
        }
    }

    /// Prepare the animation of all monitors (device, capture, overlay), so the first switch is fast.
    fn warm_anim(&mut self) {
        let Some(an) = self.anim.as_mut() else { return };
        for name in self.model.monitor_ids() {
            if let Some(geo) = monitor_geo(&name) {
                an.warm(&name, geo);
            }
        }
    }

    /// Find manageable windows that the model does not know.
    fn scan(&mut self) {
        unsafe extern "system" fn cb(h: HWND, lp: LPARAM) -> BOOL {
            let v = unsafe { &mut *(lp.0 as *mut Vec<HWND>) };
            v.push(h);
            TRUE
        }
        let mut all: Vec<HWND> = Vec::new();
        unsafe {
            let _ = EnumWindows(Some(cb), LPARAM(&mut all as *mut _ as isize));
        }
        // EnumWindows lists the top window first. Add the oldest first.
        for h in all.into_iter().rev() {
            if !self.model.is_tracked(id_of(h)) {
                self.on_window_seen(h);
            }
        }
    }

    /// Monitor and workspace of a tracked window.
    fn window_loc(&self, id: Hwnd) -> Option<(String, usize)> {
        Some((self.model.monitor_of(id)?.to_string(), self.model.workspace_id_of(id)?))
    }

    /// A window opened, closed or moved to another place: the snapshots of the old and the new
    /// workspace are not right any more.
    fn invalidate_changed(&mut self, before: Option<(String, usize)>, after: Option<(String, usize)>) {
        if before == after {
            return;
        }
        if let Some(an) = self.anim.as_mut() {
            for (mon, ws) in before.into_iter().chain(after) {
                an.invalidate(&mon, Some(ws));
            }
        }
    }

    fn on_window_seen(&mut self, h: HWND) {
        let id = id_of(h);
        if self.model.is_hidden(id) {
            // An app showed a window that we hid. Hide it again.
            // Count only the timer checks. An event can be older than our hide.
            let fresh = self.last_hide.get(&id).is_some_and(|t| t.elapsed() < Duration::from_millis(VERIFY_MS as u64));
            if !fresh && shown_despite_hide(id) {
                arm_verify();
            }
            return;
        }
        if self.model.is_tracked(id) {
            if unsafe { !IsWindowVisible(h).as_bool() || IsIconic(h).as_bool() } {
                return;
            }
        } else if !is_manageable(h) {
            return;
        }
        if let Some(name) = monitor_of_window(h) {
            let before = self.window_loc(id);
            self.apply(|m| m.assign(id, &name));
            self.invalidate_changed(before, self.window_loc(id));
        }
    }

    /// Monitor of the foreground window. If there is none, the monitor under the cursor.
    fn current_monitor(&mut self) -> Option<String> {
        let fg = unsafe { GetForegroundWindow() };
        if !fg.0.is_null() {
            self.on_window_seen(fg);
            if let Some(m) = self.model.monitor_of(id_of(fg)) {
                return Some(m.to_string());
            }
        }
        let mut pt = POINT::default();
        unsafe {
            GetCursorPos(&mut pt).ok()?;
            monitor_name(MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST))
        }
    }

    /// Show the number box when there is no slide.
    fn show_indicator(&mut self, monitor: &str) {
        if let (Some(n), Some((hm, area))) = (self.model.active(monitor), find_monitor(monitor)) {
            self.overlay.show(hm, area, n, self.model.workspace_count(monitor));
        }
    }

    /// Decide and set the focus after a switch or a move that the USER started on `monitor`.
    /// Background changes (retry, verify, late call, display change, new windows) never call this.
    /// The foreground window of another monitor, and a window that covers its monitor, keep the
    /// focus (the taskbar would show over a fullscreen window otherwise). See `util::focus_target`.
    fn focus_after_user_action(&mut self, monitor: &str) {
        self.last_switch = Some(Instant::now());
        let fgw = unsafe { GetForegroundWindow() };
        let (mon, hidden, fullscreen, shell) = if fgw.0.is_null() {
            (None, false, false, false)
        } else {
            let id = id_of(fgw);
            let mon = self.model.monitor_of(id).map(str::to_string).or_else(|| monitor_of_window(fgw));
            (mon, self.model.is_hidden(id), is_fullscreen(fgw), is_shell_window(fgw))
        };
        let info = (!fgw.0.is_null()).then_some(util::FgInfo { monitor: mon.as_deref(), hidden, fullscreen, shell });
        let candidate = self
            .model
            .active_candidates(monitor)
            .into_iter()
            .find(|&w| is_visible(w) && unsafe { !IsIconic(hw(w)).as_bool() });
        match util::focus_target(info, monitor, candidate) {
            util::FocusTarget::Window(w) => focus(w),
            util::FocusTarget::Shell => unsafe {
                let _ = SetForegroundWindow(GetShellWindow());
            },
            util::FocusTarget::Nothing => {}
        }
    }
    /// Forget the windows that died. A workspace can disappear with them, so call this
    /// before any read of the numbers.
    fn prune_dead(&mut self) {
        for h in self.model.prune(alive) {
            log::info!("window {h:#x} died");
        }
        for (mon, ws) in self.model.take_removed() {
            if let Some(an) = self.anim.as_mut() {
                an.invalidate(&mon, Some(ws));
            }
        }
    }

    fn switch(&mut self, monitor: &str, ws: usize) {
        self.prune_dead();
        let before = self.model.active(monitor);
        let count = self.model.workspace_count(monitor);
        // Slide animation: the overlay must cover the screen BEFORE any window changes.
        let mut animating = false;
        if let (Some(an), Some(from), Some(geo), Some(from_id), Some(to_id)) = (
            self.anim.as_mut(),
            before,
            monitor_geo(monitor),
            self.model.active_id(monitor),
            self.model.workspace_id(monitor, ws),
        ) && from != ws
            && (1..=count).contains(&ws)
            && self.model.window_count(monitor, from) + self.model.window_count(monitor, ws) > 0
        {
            animating = an.begin(monitor, geo, from_id, to_id, anim::spring::direction(from, ws));
            // Also when begin gave up: a late worker can still show the overlay.
            arm_anim_backstop();
        }
        self.apply(|m| m.switch(monitor, ws, &is_visible));
        let changed = animating || before != self.model.active(monitor);
        if changed {
            self.focus_after_user_action(monitor);
        }
        if animating {
            // The windows are in place. The slide can start. The overlay hides the repaint.
            if let Some(an) = self.anim.as_mut() {
                an.switch_done(monitor);
            }
        } else if changed {
            self.show_indicator(monitor);
        }
    }

    /// Move the foreground window to the previous or next workspace of its monitor. A new
    /// workspace is made at the end. The view follows the window, with a slide.
    fn move_to_neighbor(&mut self, delta: i32) {
        let fg = unsafe { GetForegroundWindow() };
        if fg.0.is_null() {
            return;
        }
        self.prune_dead();
        self.on_window_seen(fg);
        let id = id_of(fg);
        let Some(plan) = self.model.neighbor_plan(id, delta) else { return };
        let before = self.window_loc(id);
        let mut animating = false;
        if let (Some(an), Some(geo)) = (self.anim.as_mut(), monitor_geo(&plan.monitor))
            && plan.dir != 0
        {
            animating = an.begin(&plan.monitor, geo, plan.from, plan.to, plan.dir);
            arm_anim_backstop();
        }
        self.apply(|m| m.move_to_neighbor(id, delta, &is_visible));
        self.focus_after_user_action(&plan.monitor);
        // The windows of the two workspaces changed, so their snapshots are not right.
        self.invalidate_changed(before, self.window_loc(id));
        if let Some(an) = self.anim.as_mut() {
            if let Some(to) = self.model.workspace_id_of(id) {
                an.invalidate(&plan.monitor, Some(to));
            }
            if animating {
                an.switch_done(&plan.monitor);
            }
        }
        if !animating {
            self.show_indicator(&plan.monitor);
        }
    }

    /// Open the overview on the monitor that has the cursor.
    fn open_overview(&mut self) {
        self.prune_dead();
        let mut pt = POINT::default();
        if unsafe { GetCursorPos(&mut pt) }.is_err() {
            return;
        }
        let hm = unsafe { MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST) };
        let (Some(mon), Some(mi)) = (monitor_name(hm), monitor_info(hm)) else { return };
        let (Some(active), Some(active_id)) = (self.model.active(&mon), self.model.active_id(&mon)) else { return };
        let count = self.model.workspace_count(&mon);
        let area = mi.monitorInfo.rcWork;
        let (mut dx, mut dy) = (96u32, 96u32);
        let _ = unsafe { GetDpiForMonitor(hm, MDT_EFFECTIVE_DPI, &mut dx, &mut dy) };
        // The pictures come first: the overview must not be on the screen when the worker reads it.
        let ids: Vec<usize> = (1..=count).filter_map(|n| self.model.workspace_id(&mon, n)).collect();
        let (tw, th) = overview::thumb_size(count, area, dx);
        let mut thumbs = match self.anim.as_mut() {
            Some(an) => an.thumbs(&mon, &ids, active_id, tw, th),
            None => Vec::new(),
        };
        let cards: Vec<CardData> = (1..=count)
            .map(|n| {
                let thumb = ids.get(n - 1).and_then(|id| thumbs.iter().position(|(t, _)| t == id)).map(|p| thumbs.swap_remove(p).1);
                let windows = self
                    .model
                    .workspace_windows(&mon, n)
                    .into_iter()
                    .filter(|&h| alive(h))
                    .map(|h| WinRow { hwnd: h, title: overview::title_of(hw(h)), icon: overview::icon_of(hw(h)) })
                    .collect();
                let trailing = n == count && self.model.window_count(&mon, n) == 0;
                CardData { number: n, id: ids.get(n - 1).copied().unwrap_or(0), active: n == active, trailing, thumb, windows }
            })
            .collect();
        let fg = unsafe { GetForegroundWindow() };
        let prev_fg = (!fg.0.is_null() && !overview::is_window(fg)).then(|| id_of(fg));
        let main = hw(MAIN_HWND.load(Ordering::SeqCst));
        if let Some(seq) = overview::show(overview::Open { main, area, dpi: dx, cards, selected: active - 1 }) {
            self.overview = Some(OverviewState { monitor: mon, prev_fg, seq });
        }
    }

    /// Close the overview. If `restore`, the window that had the focus before gets it back.
    fn close_overview(&mut self, restore: bool) {
        overview::close();
        let Some(st) = self.overview.take() else { return };
        if restore && let Some(p) = st.prev_fg {
            focus(p);
        }
    }

    /// The user chose a workspace in the overview. `target` is a window to focus, or 0. The switch
    /// uses the same path as the hotkey: `switch` (model, `apply`, slide, focus after user action).
    /// `seq` is the number of the overview that sent the pick. `id` is the stable workspace id:
    /// the numbers can change while the overview is open.
    fn overview_pick(&mut self, seq: u32, id: usize, target: Hwnd) {
        if self.overview.as_ref().is_none_or(|s| s.seq != seq) {
            return; // a stale message of an older overview
        }
        overview::close();
        let Some(st) = self.overview.take() else { return };
        self.prune_dead();
        // The overview hid itself, so Windows chose a foreground window. Give the focus back to the
        // old window first, as the hotkey path has it. Then `focus_after_user_action` decides for the
        // picked workspace. `last_switch` stops `on_hidden_activated` from a second switch.
        self.last_switch = Some(Instant::now());
        if let Some(p) = st.prev_fg
            && alive(p)
            && !self.model.is_hidden(p)
        {
            focus(p);
        }
        let target = (target != 0 && alive(target) && self.model.monitor_of(target) == Some(st.monitor.as_str())).then_some(target);
        let ids: Vec<usize> = (1..=self.model.workspace_count(&st.monitor)).filter_map(|n| self.model.workspace_id(&st.monitor, n)).collect();
        // A window row: its workspace now. A card: the number of the id now. If the workspace is
        // gone, this is a close, and the old window already has the focus.
        let ws = target.and_then(|t| self.model.workspace_of(t)).or_else(|| ovlayout::number_of(&ids, id));
        let Some(ws) = ws else { return };
        self.switch(&st.monitor, ws);
        if let Some(t) = target
            && is_visible(t)
        {
            focus(t);
        }
    }

    /// The overview with number `seq` closed (a message). A stale message does nothing.
    fn overview_closed(&mut self, seq: u32, restore: bool) {
        if self.overview.as_ref().is_some_and(|s| s.seq == seq) {
            self.close_overview(restore);
        }
    }

    fn on_hotkey(&mut self, id: i32) {
        match id {
            ID_OVERVIEW if self.overview.is_some() => return self.close_overview(true),
            ID_OVERVIEW => return self.open_overview(),
            ID_OVERVIEW_CLOSE => return self.close_overview(true),
            // Any other hotkey closes the overview first. Then the old window is the foreground window.
            _ => self.close_overview(true),
        }
        // The move to a neighbor uses the foreground window and its own monitor.
        if id == ID_MOVE_PREV || id == ID_MOVE_NEXT {
            self.move_to_neighbor(if id == ID_MOVE_PREV { -1 } else { 1 });
            return;
        }
        // First drop the dead windows: the number of workspaces can change with them.
        self.prune_dead();
        let Some(mon) = self.current_monitor() else { return };
        let active = self.model.active(&mon).unwrap_or(1);
        let count = self.model.workspace_count(&mon);
        match id {
            i if (ID_SWITCH + 1..=ID_SWITCH + NUMBER_KEYS).contains(&i) => self.switch(&mon, (i - ID_SWITCH) as usize),
            i if (ID_MOVE + 1..=ID_MOVE + NUMBER_KEYS).contains(&i) => {
                let fg = unsafe { GetForegroundWindow() };
                let target = (i - ID_MOVE) as usize;
                let before = self.window_loc(id_of(fg));
                self.apply(|m| m.move_window(id_of(fg), target, &is_visible));
                // The snapshots of the two workspaces are not right any more.
                self.invalidate_changed(before, self.window_loc(id_of(fg)));
                // The moved window can be hidden now and have had the focus.
                self.focus_after_user_action(&mon);
            }
            // No wrap: at the first or the last workspace nothing happens (no bounce).
            ID_PREV | ID_NEXT => {
                let delta = if id == ID_PREV { -1 } else { 1 };
                if let Some(n) = model::neighbor_number(active, count, delta) {
                    self.switch(&mon, n);
                }
            }
            _ => {}
        }
    }
    /// A window that we hid became the foreground window. If the user did this (taskbar
    /// click, Alt+Tab), switch to its workspace. If an app did this, keep the window hidden
    /// and move the focus to a visible window. The focus must never stay on an invisible window.
    fn on_hidden_activated(&mut self, id: Hwnd) {
        let Some(mon) = self.model.monitor_of(id).map(str::to_string) else { return };
        let Some(ws) = self.model.workspace_of(id) else { return };
        let since_switch = self.last_switch.map(|t| t.elapsed());
        let since_auto = self.last_auto.get(&mon).map(|t| t.elapsed());
        if util::auto_switch_allowed(recent_user_input(), since_switch, since_auto) {
            self.last_auto.insert(mon.clone(), Instant::now());
            self.model.touch(id);
            self.switch(&mon, ws);
        } else {
            if shown_despite_hide(id) {
                arm_verify();
            }
            // The focus is on a hidden window: move it to a visible window of that monitor.
            self.focus_after_user_action(&mon);
        }
    }

    fn on_event(&mut self, event: u32, h: HWND) {
        let id = id_of(h);
        match event {
            EVENT_OBJECT_DESTROY => {
                let before = self.window_loc(id);
                self.apply(|m| {
                    m.remove(id);
                    Vec::new()
                });
                self.invalidate_changed(before, None);
                self.rehide.remove(&id);
                self.last_hide.remove(&id);
            }
            EVENT_SYSTEM_FOREGROUND => {
                if self.model.is_hidden(id) {
                    self.on_hidden_activated(id);
                    return;
                }
                self.on_window_seen(h);
                self.model.touch(id);
            }
            _ => self.on_window_seen(h),
        }
    }
}

/// Rectangle of a window without the invisible frame.
fn window_bounds(h: HWND) -> Option<(i32, i32, i32, i32)> {
    let mut r = RECT::default();
    let ok = unsafe {
        DwmGetWindowAttribute(h, DWMWA_EXTENDED_FRAME_BOUNDS, &mut r as *mut RECT as *mut c_void, size_of::<RECT>() as u32).is_ok()
    };
    if !ok {
        unsafe { GetWindowRect(h, &mut r).ok()? };
    }
    Some((r.left, r.top, r.right, r.bottom))
}

/// True if the window covers its whole monitor (fullscreen, also a borderless one).
fn is_fullscreen(h: HWND) -> bool {
    let Some(b) = window_bounds(h) else { return false };
    let hm = unsafe { MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST) };
    let Some(mi) = monitor_info(hm) else { return false };
    let m = mi.monitorInfo.rcMonitor;
    util::covers(b, (m.left, m.top, m.right, m.bottom))
}

/// True for the desktop and the taskbars.
fn is_shell_window(h: HWND) -> bool {
    unsafe {
        if h == GetShellWindow() {
            return true;
        }
        let mut class = [0u16; 64];
        let n = GetClassNameW(h, &mut class).max(0) as usize;
        matches!(
            String::from_utf16_lossy(&class[..n]).as_str(),
            "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
        )
    }
}

/// True if the user gave input in the last 500 ms.
fn recent_user_input() -> bool {
    let mut li = LASTINPUTINFO { cbSize: size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    unsafe { GetLastInputInfo(&mut li).as_bool() && GetTickCount().wrapping_sub(li.dwTime) < 500 }
}

fn focus(h: Hwnd) {
    unsafe {
        let w = hw(h);
        if alive(h) && IsWindowVisible(w).as_bool() && !IsIconic(w).as_bool() && !SetForegroundWindow(w).as_bool() {
            log::info!("cannot focus window {h:#x}");
        }
    }
}

/// Run `f` on the app. Returns false if the app state is in use (nested message).
fn with_app(f: impl FnOnce(&mut App)) -> bool {
    APP.try_with(|a| {
        if let Ok(mut a) = a.try_borrow_mut()
            && let Some(app) = a.as_mut()
        {
            f(app);
            return true;
        }
        false
    })
    .unwrap_or(false)
}

/// Start the one-shot timer that checks that hidden windows are hidden.
fn arm_verify() {
    let main = MAIN_HWND.load(Ordering::SeqCst);
    if main != 0 {
        unsafe { SetTimer(Some(hw(main)), TIMER_VERIFY, VERIFY_MS, None) };
    }
}

/// Post the work to the main window again, to run it after the current message.
fn repost(msg: u32, wp: usize, lp: isize) {
    let main = MAIN_HWND.load(Ordering::SeqCst);
    if main != 0 {
        unsafe {
            let _ = PostMessageW(Some(hw(main)), msg, WPARAM(wp), LPARAM(lp));
        }
    }
}

// ---- Callbacks ----

unsafe extern "system" fn win_event(
    _hook: HWINEVENTHOOK,
    event: u32,
    h: HWND,
    object: i32,
    child: i32,
    _thread: u32,
    _time: u32,
) {
    if h.0.is_null() || object != OBJID_WINDOW.0 || child != 0 {
        return;
    }
    if !with_app(|app| app.on_event(event, h)) {
        repost(WM_APP_EVENT, event as usize, id_of(h));
    }
}

unsafe extern "system" fn ctrl_handler(_ty: u32) -> BOOL {
    log::info!("console control event: restore windows");
    restore_all_hidden();
    remove_tray();
    std::process::exit(0);
}

unsafe extern "system" fn main_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_HOTKEY => {
                if !with_app(|app| app.on_hotkey(wp.0 as i32)) {
                    repost(WM_HOTKEY, wp.0, lp.0);
                }
                LRESULT(0)
            }
            WM_APP_EVENT => {
                with_app(|app| app.on_event(wp.0 as u32, hw(lp.0)));
                LRESULT(0)
            }
            WM_OV_PICK => {
                let (seq, id) = ovlayout::unpack(wp.0);
                if !with_app(|app| app.overview_pick(seq, id as usize, lp.0)) {
                    repost(WM_OV_PICK, wp.0, lp.0);
                }
                LRESULT(0)
            }
            WM_OV_CLOSE => {
                let (seq, restore) = ovlayout::unpack(wp.0);
                if !with_app(|app| app.overview_closed(seq, restore != 0)) {
                    repost(WM_OV_CLOSE, wp.0, lp.0);
                }
                LRESULT(0)
            }
            WM_TIMER if wp.0 == TIMER_ANIM => {
                // Backstop: no overlay may stay on the screen.
                let _ = KillTimer(Some(hwnd), TIMER_ANIM);
                anim::hide_all();
                LRESULT(0)
            }
            WM_TIMER if wp.0 == TIMER_RETRY => {
                let _ = KillTimer(Some(hwnd), TIMER_RETRY);
                if !with_app(|app| app.retry_pending()) {
                    arm_retry();
                }
                LRESULT(0)
            }
            WM_TIMER if wp.0 == TIMER_VERIFY => {
                let _ = KillTimer(Some(hwnd), TIMER_VERIFY);
                if !with_app(|app| app.verify_hidden()) {
                    arm_verify();
                }
                LRESULT(0)
            }
            WM_DISPLAYCHANGE => {
                if !with_app(|app| app.refresh_monitors()) {
                    repost(WM_DISPLAYCHANGE, wp.0, lp.0);
                }
                DefWindowProcW(hwnd, msg, wp, lp)
            }
            WM_TRAY => {
                let ev = (lp.0 as u32) & 0xFFFF;
                if ev == WM_RBUTTONUP || ev == WM_CONTEXTMENU {
                    show_menu(hwnd);
                }
                LRESULT(0)
            }
            WM_ENDSESSION => {
                if wp.0 != 0 {
                    restore_all_hidden();
                    remove_tray();
                }
                DefWindowProcW(hwnd, msg, wp, lp)
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            WM_TAB_FAILED => {
                if !with_app(|app| app.handle_tab_failed(wp.0 as Hwnd)) {
                    repost(msg, wp.0, lp.0);
                }
                LRESULT(0)
            }
            WM_LATE_CALL => {
                if !with_app(|app| app.handle_late_call(wp.0 as Hwnd, (lp.0 >> 1) as u32, lp.0 & 1 != 0)) {
                    repost(msg, wp.0, lp.0);
                }
                LRESULT(0)
            }
            m if m == TASKBAR_CREATED.get() && m != 0 => {
                // The shell restarted: new objects on the shell thread, and the pending windows at once.
                shell::reset();
                // The taskbar forgot its buttons: remove them again for the windows that are hidden.
                if with_app(|app| {
                    app.reset_backoff();
                    app.delete_tabs_again();
                }) {
                    add_tray(hwnd);
                } else {
                    repost(m, wp.0, lp.0); // the app state is in use: do it after the current message
                }
                arm_retry();
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

// ---- Tray ----

fn add_tray(hwnd: HWND) {
    let mut nid = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ID,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
        uCallbackMessage: WM_TRAY,
        ..Default::default()
    };
    unsafe {
        nid.hIcon = LoadIconW(None, IDI_APPLICATION).unwrap_or_default();
    }
    for (i, c) in "indigo".encode_utf16().enumerate() {
        nid.szTip[i] = c;
    }
    unsafe {
        if !Shell_NotifyIconW(NIM_ADD, &nid).as_bool() {
            log::error!("cannot add tray icon");
        }
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn show_menu(hwnd: HWND) {
    let mut lines: Vec<String> = Vec::new();
    with_app(|app| {
        for m in app.model.monitor_ids() {
            let n = app.model.active(&m).unwrap_or(1);
            lines.push(format!("{}: workspace {n} / {}", m.trim_start_matches(r"\\.\"), app.model.workspace_count(&m)));
        }
    });
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        for l in &lines {
            let _ = AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, PCWSTR(wide(l).as_ptr()));
        }
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, MENU_EXIT, w!("Exit"));
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        // The menu closes on a click outside only if the owner is the foreground window.
        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(menu, TPM_RIGHTBUTTON | TPM_RETURNCMD, pt.x, pt.y, Some(0), hwnd, None);
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        if cmd.0 as usize == MENU_EXIT {
            let _ = DestroyWindow(hwnd);
        }
    }
}

// ---- Entry ----

pub fn run() -> windows::core::Result<()> {
    unsafe {
        let hinst: HINSTANCE = GetModuleHandleW(None)?.into();
        let class = w!("indigo_main");
        let wc = WNDCLASSW { lpfnWndProc: Some(main_proc), hInstance: hinst, lpszClassName: class, ..Default::default() };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            w!("indigo"),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinst),
            None,
        )?;
        MAIN_HWND.store(id_of(hwnd), Ordering::SeqCst);
        TASKBAR_CREATED.set(RegisterWindowMessageW(w!("TaskbarCreated")));

        recover_from_file();
        init_cloak();

        let overlay = Overlay::new()?;
        APP.with(|a| *a.borrow_mut() = Some(App { model: Model::new(), overlay, rehide: HashMap::new(), last_hide: HashMap::new(), last_switch: None, last_auto: HashMap::new(), anim: None, backoff: HashMap::new(), overview: None }));
        if std::env::var_os("INDIGO_NO_ANIM").is_some() {
            log::info!("animation: off (INDIGO_NO_ANIM is set)");
        } else {
            with_app(|app| app.anim = Some(Animator::new()));
        }
        with_app(|app| app.refresh_monitors());
        with_app(|app| app.warm_anim());

        register_hotkeys(hwnd);
        install_hooks();
        add_tray(hwnd);
        log::info!("started");

        let mut msg = MSG::default();
        // GetMessageW returns 0 for WM_QUIT and -1 for an error. Stop in both cases.
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    shutdown();
    Ok(())
}

/// Choose the hide method at startup. Cloak if the shell backend works, else SWP_HIDEWINDOW.
fn init_cloak() {
    if std::env::var_os("INDIGO_NO_CLOAK").is_some() {
        log::info!("hide method: hide (INDIGO_NO_CLOAK is set)");
        return;
    }
    match shell::probe() {
        Ok(()) => {
            CLOAK_ENABLED.store(true, Ordering::SeqCst);
            log::info!("hide method: cloak");
        }
        Err(e) => log::warn!("hide method: hide (cloak backend failed: {e})"),
    }
}

fn register_hotkeys(hwnd: HWND) {
    let reg = |id: i32, mods: HOT_KEY_MODIFIERS, vk: u32, name: &str| unsafe {
        if let Err(e) = RegisterHotKey(Some(hwnd), id, mods, vk) {
            log::error!("cannot register hotkey {name}: {e}");
        }
    };
    for n in 1..=NUMBER_KEYS as u32 {
        let vk = 0x30 + n; // '1'..'9'
        reg(ID_SWITCH + n as i32, BASE_MODS, vk, &format!("switch {n}"));
        reg(ID_MOVE + n as i32, MOVE_MODS, vk, &format!("move {n}"));
    }
    reg(ID_MOVE_PREV, NAV_MOVE_MODS, VK_LEFT.0 as u32, "move to previous");
    reg(ID_MOVE_NEXT, NAV_MOVE_MODS, VK_RIGHT.0 as u32, "move to next");
    reg(ID_PREV, NAV_MODS, VK_LEFT.0 as u32, "previous");
    reg(ID_NEXT, NAV_MODS, VK_RIGHT.0 as u32, "next");
    reg(ID_OVERVIEW, NAV_MODS, VK_UP.0 as u32, "overview");
    reg(ID_OVERVIEW_CLOSE, NAV_MODS, VK_DOWN.0 as u32, "close overview");
}

fn install_hooks() {
    let events = [
        EVENT_OBJECT_SHOW,
        EVENT_OBJECT_DESTROY,
        EVENT_SYSTEM_MOVESIZEEND,
        EVENT_SYSTEM_FOREGROUND,
        EVENT_OBJECT_LOCATIONCHANGE,
        // A window that we cloaked can be uncloaked by the shell (for example on a native desktop switch).
        EVENT_OBJECT_UNCLOAKED,
    ];
    for e in events {
        let h = unsafe { SetWinEventHook(e, e, None, Some(win_event), 0, 0, WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS) };
        if h.0.is_null() {
            log::error!("cannot install event hook {e:#x}");
        } else {
            HOOKS.with(|v| v.borrow_mut().push(h));
        }
    }
}

/// Normal exit path: remove hooks and the tray icon. Then show all hidden windows.
fn shutdown() {
    HOOKS.with(|v| {
        for h in v.borrow_mut().drain(..) {
            unsafe {
                let _ = UnhookWinEvent(h);
            }
        }
    });
    remove_tray();
    restore_all_hidden();
    log::info!("stopped");
}

pub fn install_console_handler() {
    use windows::Win32::System::Console::SetConsoleCtrlHandler;
    unsafe {
        let _ = SetConsoleCtrlHandler(Some(ctrl_handler), true);
    }
}










