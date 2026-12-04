//! On-screen indicator: a small, click-through, non-activating, topmost window.

use std::cell::Cell;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::w;


const SHOW_MS: u32 = 800;
const FADE_MS: u32 = 30;
const START_ALPHA: u8 = 230;
const FADE_STEP: u8 = 25;
const TIMER_HOLD: usize = 1;
const TIMER_FADE: usize = 2;

thread_local! {
    static STATE: Cell<(usize, usize, u8, u32)> = const { Cell::new((1, 1, 0, 96)) };
}

pub struct Overlay {
    hwnd: HWND,
}

impl Overlay {
    pub fn new() -> windows::core::Result<Self> {
        unsafe {
            let hinst: HINSTANCE = GetModuleHandleW(None)?.into();
            let class = w!("indigo_overlay");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(proc),
                hInstance: hinst,
                lpszClassName: class,
                hCursor: LoadCursorW(None, IDC_ARROW)?,
                ..Default::default()
            };
            RegisterClassW(&wc);
            let hwnd = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST,
                class,
                w!("indigo"),
                WS_POPUP,
                0,
                0,
                10,
                10,
                None,
                None,
                Some(hinst),
                None,
            )?;
            SetLayeredWindowAttributes(hwnd, COLORREF(0), START_ALPHA, LWA_ALPHA)?;
            Ok(Overlay { hwnd })
        }
    }

    /// Show the indicator centered on a monitor.
    pub fn show(&self, monitor: HMONITOR, area: RECT, workspace: usize, count: usize) {
        unsafe {
            let (mut dx, mut dy) = (96u32, 96u32);
            let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
            let w = 150 * dx as i32 / 96;
            let h = 76 * dx as i32 / 96;
            let x = area.left + (area.right - area.left - w) / 2;
            let y = area.top + (area.bottom - area.top - h) / 2;
            STATE.set((workspace, count, START_ALPHA, dx));
            let _ = KillTimer(Some(self.hwnd), TIMER_FADE);
            let _ = SetLayeredWindowAttributes(self.hwnd, COLORREF(0), START_ALPHA, LWA_ALPHA);
            let r = 18 * dx as i32 / 96;
            let rgn = CreateRoundRectRgn(0, 0, w + 1, h + 1, r, r);
            SetWindowRgn(self.hwnd, Some(rgn), true);
            let _ = SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                x,
                y,
                w,
                h,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            let _ = InvalidateRect(Some(self.hwnd), None, true);
            SetTimer(Some(self.hwnd), TIMER_HOLD, SHOW_MS, None);
        }
    }
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_ERASEBKGND => LRESULT(1),
            WM_PAINT => {
                paint(hwnd);
                LRESULT(0)
            }
            WM_TIMER => {
                if wp.0 == TIMER_HOLD {
                    let _ = KillTimer(Some(hwnd), TIMER_HOLD);
                    SetTimer(Some(hwnd), TIMER_FADE, FADE_MS, None);
                } else if wp.0 == TIMER_FADE {
                    let (ws, count, alpha, dpi) = STATE.get();
                    if alpha <= FADE_STEP {
                        let _ = KillTimer(Some(hwnd), TIMER_FADE);
                        let _ = ShowWindow(hwnd, SW_HIDE);
                    } else {
                        let a = alpha - FADE_STEP;
                        STATE.set((ws, count, a, dpi));
                        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), a, LWA_ALPHA);
                    }
                }
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

unsafe fn paint(hwnd: HWND) {
    unsafe {
        let (ws, count, _, dpi) = STATE.get();
        let mut ps = PAINTSTRUCT::default();
        let hdc = BeginPaint(hwnd, &mut ps);
        let mut rc = RECT::default();
        let _ = GetClientRect(hwnd, &mut rc);
        let brush = CreateSolidBrush(COLORREF(0x0020_2020));
        FillRect(hdc, &rc, brush);
        let _ = DeleteObject(brush.into());
        let font = CreateFontW(
            -(34 * dpi as i32 / 96),
            0,
            0,
            0,
            600,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            0,
            w!("Segoe UI"),
        );
        let old = SelectObject(hdc, font.into());
        SetBkMode(hdc, TRANSPARENT);
        SetTextColor(hdc, COLORREF(0x00FF_FFFF));
        let mut text: Vec<u16> = format!("{ws} / {count}").encode_utf16().collect();
        DrawTextW(hdc, &mut text, &mut rc, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        SelectObject(hdc, old);
        let _ = DeleteObject(font.into());
        let _ = EndPaint(hwnd, &ps);
    }
}

