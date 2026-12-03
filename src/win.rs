//! Win32 layer: monitors, window events, hotkeys, tray icon, and action execution.

use std::cell::RefCell;
use std::collections::HashMap;
use std::time::{Duration, Instant};
use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicIsize, Ordering};

use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, PCWSTR, w};

use crate::model::{Action, Hwnd, Model, WORKSPACE_COUNT};
use crate::overlay::Overlay;
use crate::util::{self, HiddenEntry};

// ---- Hotkey configuration (all hotkeys are defined here) ----
const BASE_MODS: HOT_KEY_MODIFIERS = HOT_KEY_MODIFIERS(MOD_WIN.0 | MOD_CONTROL.0 | MOD_ALT.0 | MOD_NOREPEAT.0);
// No MOD_WIN: the shell uses Win+arrow for window snapping and wins.
const NAV_MODS: HOT_KEY_MODIFIERS = HOT_KEY_MODIFIERS(MOD_CONTROL.0 | MOD_ALT.0 | MOD_NOREPEAT.0);
const MOVE_MODS: HOT_KEY_MODIFIERS = HOT_KEY_MODIFIERS(BASE_MODS.0 | MOD_SHIFT.0);
const ID_SWITCH: i32 = 100; // + workspace number
const ID_MOVE: i32 = 200; // + workspace number
const ID_PREV: i32 = 300;
const ID_NEXT: i32 = 301;

const WM_TRAY: u32 = WM_APP + 1;
const WM_APP_EVENT: u32 = WM_APP + 2;
const MENU_EXIT: usize = 1;
const TIMER_VERIFY: usize = 1;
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

struct App {
    model: Model,
    overlay: Overlay,
    /// Per window: start of the try window and number of re-hides.
    rehide: HashMap<Hwnd, (Instant, u32)>,
    /// Per window: time of the last hide that we posted.
    last_hide: HashMap<Hwnd, Instant>,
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

fn lock_hidden() -> std::sync::MutexGuard<'static, Vec<HiddenEntry>> {
    HIDDEN.lock().unwrap_or_else(|e| e.into_inner())
}

/// Write the list of hidden windows (with PIDs) to the mirror and to hidden.json.
fn sync_hidden(list: &[Hwnd]) {
    // Keep the PID that we recorded when we first hid the window (HWND reuse).
    let old = lock_hidden().clone();
    let entries: Vec<HiddenEntry> = list
        .iter()
        .map(|&h| match old.iter().find(|e| e.hwnd == h) {
            Some(e) => *e,
            None => HiddenEntry { hwnd: h, pid: pid_of(hw(h)) },
        })
        .collect();
    util::save_hidden(&entries);
    *lock_hidden() = entries;
}

/// Show a window only if it has the recorded owner process (HWND reuse). A PID of 0 is never valid.
fn same_window(e: &HiddenEntry) -> bool {
    e.pid != 0 && alive(e.hwnd) && pid_of(hw(e.hwnd)) == e.pid
}

thread_local! {
    /// Windows that we showed a short time ago. A show is asynchronous, so
    /// `IsWindowVisible` can still be false for a short time.
    static RECENT_SHOWN: RefCell<HashMap<Hwnd, Instant>> = RefCell::new(HashMap::new());
}
const SHOW_GRACE: Duration = Duration::from_millis(750);

fn is_visible(h: Hwnd) -> bool {
    let shown = unsafe { IsWindowVisible(hw(h)).as_bool() };
    shown
        || RECENT_SHOWN
            .try_with(|r| r.borrow().get(&h).is_some_and(|t| t.elapsed() < SHOW_GRACE))
            .unwrap_or(false)
}

fn set_visible(h: Hwnd, visible: bool) {
    if !alive(h) {
        return;
    }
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
    let _ = RECENT_SHOWN.try_with(|m| {
        if visible {
            let mut m = m.borrow_mut();
            m.retain(|_, t| t.elapsed() < SHOW_GRACE);
            m.insert(h, Instant::now());
        } else {
            m.borrow_mut().remove(&h);
        }
    });
}

/// Show every window that the app hid. This needs no app state.
pub fn restore_all_hidden() {
    let list = std::mem::take(&mut *lock_hidden());
    for e in list.iter().filter(|e| same_window(e)) {
        set_visible(e.hwnd, true);
    }
    util::save_hidden(&[]);
}

/// Crash recovery. Show windows that a dead instance left hidden.
fn recover_from_file() {
    for e in util::load_hidden() {
        if same_window(&e) {
            log::info!("recover window {:#x}", e.hwnd);
            set_visible(e.hwnd, true);
        }
    }
    util::save_hidden(&[]);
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
        let mut cloaked = 0u32;
        let r = DwmGetWindowAttribute(h, DWMWA_CLOAKED, &mut cloaked as *mut u32 as *mut c_void, 4);
        if r.is_ok() && cloaked != 0 {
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
        let after = self.model.hidden_windows();
        if actions.is_empty() {
            if before != after {
                sync_hidden(&after);
            }
            return;
        }
        let mut both = before;
        both.extend(after.iter().copied());
        both.sort_unstable();
        both.dedup();
        sync_hidden(&both);
        let mut hid = false;
        for a in actions {
            match a {
                Action::Hide(h) => {
                    hid = true;
                    self.last_hide.insert(h, Instant::now());
                    set_visible(h, false)
                }
                Action::Show(h) => set_visible(h, true),
                Action::Focus(h) => focus(h),
            }
        }
        if both != after {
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
            set_visible(id, true);
            self.apply(|m| {
                m.unmark_hidden(id);
                Vec::new()
            });
            return;
        }
        self.apply(|_| vec![Action::Hide(id)]);
    }

    /// Timer: find windows that the model calls hidden but that are visible.
    fn verify_hidden(&mut self) {
        for id in self.model.hidden_windows() {
            if alive(id) && unsafe { IsWindowVisible(hw(id)).as_bool() } {
                self.rehide(id);
            }
        }
    }
    fn refresh_monitors(&mut self) {
        let names: Vec<String> = enum_monitors().into_iter().filter_map(monitor_name).collect();
        if names.is_empty() {
            return;
        }
        self.apply(|m| m.set_monitors(&names));
        self.scan();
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

    fn on_window_seen(&mut self, h: HWND) {
        let id = id_of(h);
        if self.model.is_hidden(id) {
            // An app showed a window that we hid. Hide it again.
            // Count only the timer checks. An event can be older than our hide.
            let fresh = self.last_hide.get(&id).is_some_and(|t| t.elapsed() < Duration::from_millis(VERIFY_MS as u64));
            if !fresh && unsafe { IsWindowVisible(h).as_bool() } {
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
            self.apply(|m| m.assign(id, &name));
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

    fn switch(&mut self, monitor: &str, ws: usize) {
        for h in self.model.prune(alive) {
            log::info!("window {h:#x} died");
        }
        let before = self.model.active(monitor);
        self.apply(|m| m.switch(monitor, ws, &is_visible));
        if self.model.active(monitor) == before {
            return;
        }
        if let Some((hm, area)) = find_monitor(monitor) {
            self.overlay.show(hm, area, ws);
        }
    }

    fn on_hotkey(&mut self, id: i32) {
        let Some(mon) = self.current_monitor() else { return };
        let active = self.model.active(&mon).unwrap_or(1);
        let n = WORKSPACE_COUNT as i32;
        match id {
            i if (ID_SWITCH + 1..=ID_SWITCH + n).contains(&i) => self.switch(&mon, (i - ID_SWITCH) as usize),
            i if (ID_MOVE + 1..=ID_MOVE + n).contains(&i) => {
                let fg = unsafe { GetForegroundWindow() };
                self.apply(|m| m.move_window(id_of(fg), (i - ID_MOVE) as usize, &is_visible));
            }
            ID_PREV => self.switch(&mon, (active + WORKSPACE_COUNT - 2) % WORKSPACE_COUNT + 1),
            ID_NEXT => self.switch(&mon, active % WORKSPACE_COUNT + 1),
            _ => {}
        }
    }

    fn on_event(&mut self, event: u32, h: HWND) {
        let id = id_of(h);
        match event {
            EVENT_OBJECT_DESTROY => {
                self.apply(|m| {
                    m.remove(id);
                    Vec::new()
                });
                self.rehide.remove(&id);
                self.last_hide.remove(&id);
            }
            EVENT_SYSTEM_FOREGROUND => {
                self.on_window_seen(h);
                self.model.touch(id);
            }
            _ => self.on_window_seen(h),
        }
    }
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
            m if m == TASKBAR_CREATED.get() && m != 0 => {
                add_tray(hwnd);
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
    for (i, c) in "indi".encode_utf16().enumerate() {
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
            lines.push(format!("{}: workspace {n} / {WORKSPACE_COUNT}", m.trim_start_matches(r"\\.\")));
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
        let class = w!("indi_main");
        let wc = WNDCLASSW { lpfnWndProc: Some(main_proc), hInstance: hinst, lpszClassName: class, ..Default::default() };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            w!("indi"),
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

        let overlay = Overlay::new()?;
        APP.with(|a| *a.borrow_mut() = Some(App { model: Model::new(), overlay, rehide: HashMap::new(), last_hide: HashMap::new() }));
        with_app(|app| app.refresh_monitors());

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

fn register_hotkeys(hwnd: HWND) {
    let reg = |id: i32, mods: HOT_KEY_MODIFIERS, vk: u32, name: &str| unsafe {
        if let Err(e) = RegisterHotKey(Some(hwnd), id, mods, vk) {
            log::error!("cannot register hotkey {name}: {e}");
        }
    };
    for n in 1..=WORKSPACE_COUNT as u32 {
        let vk = 0x30 + n; // '1'..'9'
        reg(ID_SWITCH + n as i32, BASE_MODS, vk, &format!("switch {n}"));
        reg(ID_MOVE + n as i32, MOVE_MODS, vk, &format!("move {n}"));
    }
    reg(ID_PREV, NAV_MODS, VK_LEFT.0 as u32, "previous");
    reg(ID_NEXT, NAV_MODS, VK_RIGHT.0 as u32, "next");
}

fn install_hooks() {
    let events = [
        EVENT_OBJECT_SHOW,
        EVENT_OBJECT_DESTROY,
        EVENT_SYSTEM_MOVESIZEEND,
        EVENT_SYSTEM_FOREGROUND,
        EVENT_OBJECT_LOCATIONCHANGE,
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
