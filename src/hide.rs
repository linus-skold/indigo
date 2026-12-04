//! Cloak backend. It uses the undocumented shell COM interface (the same path as komorebi):
//! ImmersiveShell -> IServiceProvider -> IApplicationViewCollection -> GetViewForHwnd
//! -> IApplicationView::SetCloak(1, 2) to cloak and SetCloak(1, 0) to uncloak.
//!
//! The vtable slots and the IIDs below are the layout of Windows 11 (checked on build 26300).
//! Every call can fail. The caller then uses the SWP_HIDEWINDOW path for that window.

use std::ffi::c_void;
use std::ptr::null_mut;

use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::System::Com::{CLSCTX_LOCAL_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx};
use windows::Win32::System::Com::CLSCTX_INPROC_SERVER;
use windows::Win32::UI::Shell::{ITaskbarList, TaskbarList};
use windows::core::{GUID, IUnknown, Interface};

/// CLSID_ImmersiveShell.
const CLSID_IMMERSIVE_SHELL: GUID = GUID::from_u128(0xC2F03A33_21F5_47FA_B4BB_156362A2F239);
/// IServiceProvider.
const IID_SERVICE_PROVIDER: GUID = GUID::from_u128(0x6D5140C1_7436_11CE_8034_00AA006009FA);
/// IApplicationViewCollection: the service id is the same GUID. Candidates, in order.
const COLLECTION_IIDS: [GUID; 1] = [GUID::from_u128(0x1841C6D7_4F9D_42C0_AF41_8747538F10E5)];
/// IApplicationView. Candidates, in order.
const VIEW_IIDS: [GUID; 1] = [GUID::from_u128(0x372E1D3B_38D3_42E4_A15B_8AB2B178F513)];

/// IServiceProvider::QueryService is slot 3.
const SLOT_QUERY_SERVICE: usize = 3;
/// IApplicationViewCollection::GetViewForHwnd is slot 6 (IUnknown 0-2, GetViews 3,
/// GetViewsByZOrder 4, GetViewsByAppUserModelId 5).
const SLOT_GET_VIEW_FOR_HWND: usize = 6;
/// IApplicationView::SetCloak is slot 12 (IInspectable 0-5, SetFocus 6, SwitchTo 7,
/// TryInvokeBack 8, GetThumbnailWindow 9, GetMonitor 10, GetVisibility 11).
const SLOT_SET_CLOAK: usize = 12;

const CLOAK_TYPE: u32 = 1;
const CLOAK_FLAGS_ON: i32 = 2;
const CLOAK_FLAGS_OFF: i32 = 0;

unsafe fn slot(p: *mut c_void, idx: usize) -> *const c_void {
    unsafe { *(*(p as *const *const *const c_void)).add(idx) }
}

/// Why a cloak call failed. `Connect` is a problem with the link to the shell.
/// `Window` is a problem with one window. `Busy` means that the shell did not answer a short
/// time ago and the call was not even tried (it does not count as a failure of the backend).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloakError {
    Connect(String),
    Window(String),
    Busy(String),
}

impl std::fmt::Display for CloakError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CloakError::Connect(s) => write!(f, "connect: {s}"),
            CloakError::Window(s) => write!(f, "window: {s}"),
            CloakError::Busy(s) => write!(f, "busy: {s}"),
        }
    }
}

/// The DWMWA_CLOAKED flag that the shell cloak sets (DWM_CLOAKED_SHELL).
pub const CLOAKED_SHELL: u32 = 2;

/// True if the shell cloak is still on the window.
pub fn still_cloaked(h: HWND) -> bool {
    cloaked_state(h) & CLOAKED_SHELL != 0
}

/// Run an uncloak call, then check the real state of the window. A call that
/// reports success is not enough, and a failed call can still have worked.
pub fn uncloak_and_verify(h: HWND, call: impl FnOnce() -> Result<(), CloakError>) -> (bool, Option<CloakError>) {
    let err = call().err();
    (!still_cloaked(h), err)
}

pub struct Backend {
    collection: IUnknown,
}

impl Backend {
    /// Connect to the shell. Call this on the thread that uses the backend (COM apartment).
    pub fn new() -> Result<Backend, CloakError> {
        unsafe {
            // S_FALSE or RPC_E_CHANGED_MODE only mean that COM is already set up on this thread.
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let shell: IUnknown = CoCreateInstance(&CLSID_IMMERSIVE_SHELL, None::<&IUnknown>, CLSCTX_LOCAL_SERVER)
                .map_err(|e| CloakError::Connect(format!("CoCreateInstance(ImmersiveShell): {e}")))?;
            let mut sp: *mut c_void = null_mut();
            shell
                .query(&IID_SERVICE_PROVIDER, &mut sp)
                .ok()
                .map_err(|e| CloakError::Connect(format!("QueryInterface(IServiceProvider): {e}")))?;
            let sp = IUnknown::from_raw(sp);
            type QueryService = unsafe extern "system" fn(*mut c_void, *const GUID, *const GUID, *mut *mut c_void) -> i32;
            let query: QueryService = std::mem::transmute(slot(sp.as_raw(), SLOT_QUERY_SERVICE));
            let mut last = String::from("no candidate");
            for iid in &COLLECTION_IIDS {
                let mut out: *mut c_void = null_mut();
                let hr = query(sp.as_raw(), iid, iid, &mut out);
                if hr >= 0 && !out.is_null() {
                    return Ok(Backend { collection: IUnknown::from_raw(out) });
                }
                last = format!("QueryService({iid:?}) = {hr:#x}");
            }
            Err(CloakError::Connect(last))
        }
    }

    /// Cloak (true) or uncloak (false) a window.
    pub fn set_cloak(&self, hwnd: HWND, cloak: bool) -> Result<(), CloakError> {
        unsafe {
            type GetView = unsafe extern "system" fn(*mut c_void, HWND, *mut *mut c_void) -> i32;
            let get: GetView = std::mem::transmute(slot(self.collection.as_raw(), SLOT_GET_VIEW_FOR_HWND));
            let mut raw: *mut c_void = null_mut();
            let hr = get(self.collection.as_raw(), hwnd, &mut raw);
            if hr < 0 || raw.is_null() {
                return Err(CloakError::Window(format!("GetViewForHwnd = {hr:#x}")));
            }
            let view = IUnknown::from_raw(raw);
            for iid in &VIEW_IIDS {
                let mut p: *mut c_void = null_mut();
                if view.query(iid, &mut p).is_ok() && !p.is_null() {
                    let v = IUnknown::from_raw(p);
                    type SetCloak = unsafe extern "system" fn(*mut c_void, u32, i32) -> i32;
                    let set: SetCloak = std::mem::transmute(slot(v.as_raw(), SLOT_SET_CLOAK));
                    let flags = if cloak { CLOAK_FLAGS_ON } else { CLOAK_FLAGS_OFF };
                    let hr = set(v.as_raw(), CLOAK_TYPE, flags);
                    return if hr >= 0 { Ok(()) } else { Err(CloakError::Window(format!("SetCloak = {hr:#x}"))) };
                }
            }
            Err(CloakError::Window("no IApplicationView IID matches".to_string()))
        }
    }
}

/// A new ITaskbarList (documented COM). Make it on the thread that uses it.
pub fn new_taskbar_list() -> Result<ITaskbarList, String> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let list: ITaskbarList = CoCreateInstance(&TaskbarList, None::<&IUnknown>, CLSCTX_INPROC_SERVER)
            .map_err(|e| format!("CoCreateInstance(TaskbarList): {e}"))?;
        list.HrInit().map_err(|e| format!("ITaskbarList::HrInit: {e}"))?;
        Ok(list)
    }
}

/// DWMWA_CLOAKED value of a window (0 = not cloaked).
pub fn cloaked_state(h: HWND) -> u32 {
    let mut v = 0u32;
    let r = unsafe { DwmGetWindowAttribute(h, DWMWA_CLOAKED, &mut v as *mut u32 as *mut c_void, 4) };
    if r.is_ok() { v } else { 0 }
}

/// Self-test: cloak and uncloak a window that this process creates. It writes a report
/// to the returned string. It does not touch any other window.
pub fn selftest() -> (bool, String) {
    use std::time::{Duration, Instant};
    use windows::Win32::UI::WindowsAndMessaging::*;
    use windows::core::w;

    let mut out = String::new();
    let mut say = |s: String| {
        out.push_str(&s);
        out.push('\n');
    };
    let pump = |ms: u64| unsafe {
        let end = Instant::now() + Duration::from_millis(ms);
        let mut msg = MSG::default();
        while Instant::now() < end {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    unsafe {
        let hwnd = match CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("STATIC"),
            w!("indigo selftest window"),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            100,
            100,
            300,
            200,
            None,
            None,
            None,
            None,
        ) {
            Ok(h) => h,
            Err(e) => {
                say(format!("FAIL: cannot create test window: {e}"));
                return (false, out);
            }
        };
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        pump(500);
        let mut ok = true;
        let before = cloaked_state(hwnd);
        say(format!("visible={} cloaked_before={before}", IsWindowVisible(hwnd).as_bool()));
        ok &= before == 0;
        match Backend::new() {
            Err(e) => {
                say(format!("FAIL: backend: {e}"));
                ok = false;
            }
            Ok(b) => {
                let t = Instant::now();
                match b.set_cloak(hwnd, true) {
                    Ok(()) => say(format!("cloak call ok in {:?}", t.elapsed())),
                    Err(e) => {
                        say(format!("FAIL: cloak call: {e}"));
                        ok = false;
                    }
                }
                pump(300);
                let during = cloaked_state(hwnd);
                say(format!("cloaked_after_cloak={during} visible={}", IsWindowVisible(hwnd).as_bool()));
                ok &= during != 0;
                match b.set_cloak(hwnd, false) {
                    Ok(()) => say("uncloak call ok".to_string()),
                    Err(e) => {
                        say(format!("FAIL: uncloak call: {e}"));
                        ok = false;
                    }
                }
                pump(300);
                let after = cloaked_state(hwnd);
                say(format!("cloaked_after_uncloak={after}"));
                ok &= after == 0;

                // Uncloak with a fresh backend (the exit path does this).
                let _ = b.set_cloak(hwnd, true);
                match Backend::new() {
                    Ok(fresh) => {
                        let t = Instant::now();
                        let (done, err) = uncloak_and_verify(hwnd, || fresh.set_cloak(hwnd, false));
                        say(format!("fresh backend uncloak: verified={done} err={err:?} state read {:?} after the call", t.elapsed()));
                        ok &= done;
                    }
                    Err(e) => {
                        say(format!("FAIL: fresh backend: {e}"));
                        ok = false;
                    }
                }

                // A failed uncloak must report failure when the window stays cloaked.
                let _ = b.set_cloak(hwnd, true);
                let (done, err) = uncloak_and_verify(hwnd, || Err(CloakError::Connect("simulated".to_string())));
                say(format!("simulated failed uncloak: verified={done} err={err:?} (expect false)"));
                ok &= !done && err.is_some();
                let (done, _) = uncloak_and_verify(hwnd, || b.set_cloak(hwnd, false));
                say(format!("real uncloak after the failure: verified={done}"));
                ok &= done;
            }
        }
        let _ = DestroyWindow(hwnd);

        // Second test: a window of a hung thread (it does not read its messages).
        // The cloak and uncloak calls go to the shell, so they must not wait for the hung thread.
        let (tx, rx) = std::sync::mpsc::channel::<isize>();
        let th = std::thread::spawn(move || {
            let h = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("indigo selftest hung window"),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                150,
                150,
                300,
                200,
                None,
                None,
                None,
                None,
            );
            match h {
                Ok(h) => {
                    let _ = tx.send(h.0 as isize);
                    std::thread::sleep(Duration::from_millis(3000)); // no message loop: hung
                    let _ = DestroyWindow(h);
                }
                Err(_) => {
                    let _ = tx.send(0);
                }
            }
        });
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(raw) if raw != 0 => {
                let hung = HWND(raw as *mut c_void);
                std::thread::sleep(Duration::from_millis(300));
                match Backend::new() {
                    Ok(b) => {
                        let t = Instant::now();
                        let r1 = b.set_cloak(hung, true);
                        let d1 = t.elapsed();
                        let state = cloaked_state(hung);
                        let t = Instant::now();
                        let r2 = b.set_cloak(hung, false);
                        let d2 = t.elapsed();
                        say(format!("hung window: cloak {r1:?} in {d1:?} (state {state}), uncloak {r2:?} in {d2:?}"));
                        ok &= r1.is_ok() && r2.is_ok() && d1 < Duration::from_millis(1000) && d2 < Duration::from_millis(1000);
                    }
                    Err(e) => {
                        say(format!("FAIL: backend (hung test): {e}"));
                        ok = false;
                    }
                }
            }
            _ => {
                say("FAIL: cannot create the hung test window".to_string());
                ok = false;
            }
        }
        let _ = th.join();

        // Taskbar button: DeleteTab and AddTab on a window that indigo created. The result can only be
        // checked by the HRESULT. ITaskbarList has no call that reads the state of a button.
        match CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("STATIC"),
            w!("indigo selftest tab window"),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            120,
            120,
            200,
            100,
            None,
            None,
            None,
            None,
        ) {
            Ok(tw) => {
                for (label, list) in [("shared", new_taskbar_list()), ("fresh", new_taskbar_list())] {
                    match list {
                        Ok(l) => {
                            let d = l.DeleteTab(tw);
                            let a = l.AddTab(tw);
                            say(format!("taskbar ({label}): DeleteTab={d:?} AddTab={a:?} (state not readable)"));
                            ok &= d.is_ok() && a.is_ok();
                        }
                        Err(e) => {
                            say(format!("FAIL: taskbar list ({label}): {e}"));
                            ok = false;
                        }
                    }
                }
                let _ = DestroyWindow(tw);
            }
            Err(e) => {
                say(format!("FAIL: cannot create the taskbar test window: {e}"));
                ok = false;
            }
        }
        say(format!("selftest {}", if ok { "PASS" } else { "FAIL" }));
        (ok, out)
    }
}

/// Visual self-test of the slide animation (`--selftest-visual`). It shows overlays on the
/// primary monitor for about 2 seconds in total. It never runs without this flag.
pub fn selftest_visual() -> (bool, String) {
    let mut out = String::new();
    let mut say = |s: String| {
        out.push_str(&s);
        out.push('\n');
    };
    let ok = crate::anim::selftest(&mut say);
    say(format!("selftest-visual {}", if ok { "PASS" } else { "FAIL" }));
    (ok, out)
}
