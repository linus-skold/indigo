//! Workspace overview: a topmost window with one card for each workspace of a monitor.
//!
//! This module only shows the cards and reports what the user chose. It never switches a
//! workspace. It posts `WM_OV_PICK` or `WM_OV_CLOSE` to the main window, and the main window
//! runs the normal switch path (model, `App::apply`, slide, focus).
//!
//! The window is excluded from screen capture, so the snapshots of the slide never show it.
//! It is a tool window: it is not on the taskbar and not in Alt+Tab.

use std::cell::{Cell, RefCell};

use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::w;

use crate::anim::Thumb;
use crate::ovlayout::{self as lay, Grid, Key, KeyAction, Rect as R};

/// To the main window: the user chose a workspace. wParam: `lay::pack(seq, id)` with the stable
/// workspace id. lParam: a window to focus, or 0.
pub const WM_OV_PICK: u32 = WM_APP + 8;
/// To the main window: the overview closed. wParam: `lay::pack(seq, restore)`, restore = 1 means
/// give the focus back to the old window.
pub const WM_OV_CLOSE: u32 = WM_APP + 9;

/// Number of the last overview that opened. A message of an older overview is stale.
static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

const ALPHA: u8 = 240;
const BG: u32 = 0x0018_1818;
const CARD: u32 = 0x0032_2F2D;
const CARD_EDGE: u32 = 0x0050_4C4A;
const ACCENT: u32 = 0x00FF_965A;
const TEXT: u32 = 0x00F0_F0F0;
const MUTED: u32 = 0x00A0_A0A0;
const PLACEHOLDER: u32 = 0x0040_3C3A;
/// Longest title that a row shows. The row also cuts a title that is too wide for it.
const TITLE_CHARS: usize = 80;

pub struct WinRow {
    pub hwnd: isize,
    pub title: String,
    /// An icon handle. The window owns it. It is only used while the overview is open.
    pub icon: isize,
}

pub struct CardData {
    /// Workspace number (from 1) when the overview opened. Only for the display.
    pub number: usize,
    /// Stable workspace id. A pick uses this, because the numbers can change while the overview is open.
    pub id: usize,
    pub active: bool,
    /// The empty workspace at the end. The card shows "+ New workspace".
    pub trailing: bool,
    pub thumb: Option<Thumb>,
    pub windows: Vec<WinRow>,
}

/// What the main window gives to `show`.
pub struct Open {
    pub main: HWND,
    pub area: RECT,
    pub dpi: u32,
    pub cards: Vec<CardData>,
    /// Marked card (index from 0).
    pub selected: usize,
}

struct View {
    seq: u32,
    main: HWND,
    dpi: u32,
    aspect: f64,
    cards: Vec<CardData>,
    grid: Grid,
    selected: usize,
}

thread_local! {
    static VIEW: RefCell<Option<View>> = const { RefCell::new(None) };
    static WND: Cell<isize> = const { Cell::new(0) };
}

fn hwnd() -> Option<HWND> {
    let h = WND.get();
    (h != 0).then_some(HWND(h as *mut std::ffi::c_void))
}

pub fn is_open() -> bool {
    VIEW.with(|v| v.borrow().is_some())
}

/// True if `h` is the overview window.
pub fn is_window(h: HWND) -> bool {
    WND.get() == h.0 as isize
}

fn create() -> Result<HWND, String> {
    unsafe {
        let hinst: HINSTANCE = GetModuleHandleW(None).map_err(|e| format!("GetModuleHandleW: {e}"))?.into();
        let class = w!("indigo_overview");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(proc),
            hInstance: hinst,
            lpszClassName: class,
            hCursor: LoadCursorW(None, IDC_ARROW).map_err(|e| format!("LoadCursorW: {e}"))?,
            ..Default::default()
        };
        RegisterClassW(&wc); // fails if the class exists: that is fine
        let h = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
            class,
            w!("indigo overview"),
            WS_POPUP,
            0,
            0,
            10,
            10,
            None,
            None,
            Some(hinst),
            None,
        )
        .map_err(|e| format!("CreateWindowExW: {e}"))?;
        // The snapshot code must never capture this window. If the call fails, do not use it.
        let r = SetWindowDisplayAffinity(h, WDA_EXCLUDEFROMCAPTURE)
            .map_err(|e| format!("SetWindowDisplayAffinity: {e}"))
            .and_then(|()| SetLayeredWindowAttributes(h, COLORREF(0), ALPHA, LWA_ALPHA).map_err(|e| format!("SetLayeredWindowAttributes: {e}")));
        if let Err(e) = r {
            let _ = DestroyWindow(h);
            return Err(e);
        }
        Ok(h)
    }
}

/// The size in pixels that a picture of a card needs, for `count` cards in `area`.
pub fn thumb_size(count: usize, area: RECT, dpi: u32) -> (i32, i32) {
    let (w, h) = (area.right - area.left, area.bottom - area.top);
    if count == 0 || w <= 0 || h <= 0 {
        return (0, 0);
    }
    let aspect = h as f64 / w as f64;
    let g = lay::card_grid(count, w, h, dpi, aspect);
    let t = lay::inner(g.cards[0], dpi, aspect).thumb;
    (t.w, t.h)
}

/// Show the overview over `open.area` and take the foreground. Returns the number of this
/// overview, or None if it cannot open (also if it cannot take the foreground).
pub fn show(open: Open) -> Option<u32> {
    let h = match hwnd() {
        Some(h) => h,
        None => match create() {
            Ok(h) => {
                WND.set(h.0 as isize);
                h
            }
            Err(e) => {
                log::error!("cannot make the overview window: {e}");
                return None;
            }
        },
    };
    let (w, hgt) = (open.area.right - open.area.left, open.area.bottom - open.area.top);
    if w <= 0 || hgt <= 0 || open.cards.is_empty() {
        return None;
    }
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst).wrapping_add(1);
    let aspect = hgt as f64 / w as f64;
    let grid = lay::card_grid(open.cards.len(), w, hgt, open.dpi, aspect);
    let selected = open.selected.min(open.cards.len() - 1);
    VIEW.with(|v| *v.borrow_mut() = Some(View { seq, main: open.main, dpi: open.dpi, aspect, cards: open.cards, grid, selected }));
    unsafe {
        let _ = SetWindowPos(h, Some(HWND_TOPMOST), open.area.left, open.area.top, w, hgt, SWP_SHOWWINDOW);
        let _ = InvalidateRect(Some(h), None, false);
        // The hotkey that opened the overview lets this call take the foreground.
        if !SetForegroundWindow(h).as_bool() {
            // Without the foreground, the keys do not work. Do not leave a dead window on the screen.
            log::warn!("the overview cannot take the foreground: close it");
            close();
            return None;
        }
        let _ = SetFocus(Some(h));
    }
    Some(seq)
}

/// Hide the overview and forget its data. It posts nothing.
pub fn close() {
    VIEW.with(|v| *v.borrow_mut() = None);
    if let Some(h) = hwnd() {
        unsafe {
            let _ = ShowWindow(h, SW_HIDE);
        }
    }
}

/// Close the overview and tell the main window. `val` is the id (pick) or the restore flag (close).
fn finish(msg: u32, val: usize, lp: isize) {
    let info = VIEW.with(|v| v.borrow().as_ref().map(|v| (v.main, v.seq)));
    close();
    if let Some((m, seq)) = info {
        unsafe {
            let _ = PostMessageW(Some(m), msg, WPARAM(lay::pack(seq, val as u32)), LPARAM(lp));
        }
    }
}

// ---- Window data of other apps ----

/// The title of a window.
pub fn title_of(h: HWND) -> String {
    let mut buf = [0u16; 256];
    let n = unsafe { GetWindowTextW(h, &mut buf) }.max(0) as usize;
    lay::shorten(&String::from_utf16_lossy(&buf[..n]), TITLE_CHARS)
}

/// The icon of a window: WM_GETICON, then the class icon, then the default icon.
pub fn icon_of(h: HWND) -> isize {
    unsafe {
        for kind in [ICON_SMALL2, ICON_SMALL, ICON_BIG] {
            let mut res = 0usize;
            // A hung app must not block us: the call has a time limit.
            let r = SendMessageTimeoutW(h, WM_GETICON, WPARAM(kind as usize), LPARAM(0), SMTO_ABORTIFHUNG | SMTO_BLOCK, 50, Some(&mut res));
            if r.0 != 0 && res != 0 {
                return res as isize;
            }
        }
        for idx in [GCLP_HICONSM, GCLP_HICON] {
            let i = GetClassLongPtrW(h, idx);
            if i != 0 {
                return i as isize;
            }
        }
        LoadIconW(None, IDI_APPLICATION).map_or(0, |i| i.0 as isize)
    }
}

// ---- Window procedure ----

fn key_of(vk: u16) -> Option<Key> {
    Some(match vk {
        v if v == VK_ESCAPE.0 => Key::Esc,
        v if v == VK_LEFT.0 => Key::Left,
        v if v == VK_RIGHT.0 => Key::Right,
        v if v == VK_UP.0 => Key::Up,
        v if v == VK_DOWN.0 => Key::Down,
        v if v == VK_RETURN.0 => Key::Enter,
        0x31..=0x39 => Key::Digit((vk - 0x30) as u8),
        0x61..=0x69 => Key::Digit((vk - 0x60) as u8),
        _ => return None,
    })
}

fn point(lp: LPARAM) -> (i32, i32) {
    ((lp.0 & 0xFFFF) as i16 as i32, ((lp.0 >> 16) & 0xFFFF) as i16 as i32)
}

unsafe extern "system" fn proc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_ERASEBKGND => LRESULT(1),
            WM_PAINT => {
                paint(h);
                LRESULT(0)
            }
            WM_KEYDOWN => {
                let Some(key) = key_of(wp.0 as u16) else { return LRESULT(0) };
                let act = VIEW.with(|v| v.borrow().as_ref().map(|v| lay::key_action(v.selected, v.cards.len(), v.grid.cols, key)));
                match act {
                    Some(KeyAction::Select(i)) => select(h, i),
                    Some(KeyAction::Switch(i)) => {
                        let n = VIEW.with(|v| v.borrow().as_ref().and_then(|v| v.cards.get(i).map(|c| c.id)));
                        if let Some(n) = n {
                            finish(WM_OV_PICK, n, 0);
                        }
                    }
                    Some(KeyAction::Close) => finish(WM_OV_CLOSE, 1, 0),
                    _ => {}
                }
                LRESULT(0)
            }
            WM_LBUTTONDOWN => {
                let (x, y) = point(lp);
                match hit(x, y) {
                    Some((number, target)) => finish(WM_OV_PICK, number, target),
                    None if is_open() => finish(WM_OV_CLOSE, 1, 0),
                    None => {}
                }
                LRESULT(0)
            }
            WM_MOUSEMOVE => {
                let (x, y) = point(lp);
                let i = VIEW.with(|v| v.borrow().as_ref().and_then(|v| lay::hit_card(&card_rects(v), x, y)));
                if let Some(i) = i {
                    select(h, i);
                }
                LRESULT(0)
            }
            WM_ACTIVATE => {
                // The user went to another window: close, and do not take the focus back.
                if (wp.0 & 0xFFFF) as u32 == WA_INACTIVE && is_open() {
                    finish(WM_OV_CLOSE, 0, 0);
                }
                LRESULT(0)
            }
            _ => DefWindowProcW(h, msg, wp, lp),
        }
    }
}

fn card_rects(v: &View) -> Vec<R> {
    v.grid.cards.clone()
}

fn select(h: HWND, i: usize) {
    let changed = VIEW.with(|v| {
        let mut v = v.borrow_mut();
        match v.as_mut() {
            Some(v) if v.selected != i && i < v.cards.len() => {
                v.selected = i;
                true
            }
            _ => false,
        }
    });
    if changed {
        unsafe {
            let _ = InvalidateRect(Some(h), None, false);
        }
    }
}

/// The card and the window row at a point: (workspace id, window or 0).
fn hit(x: i32, y: i32) -> Option<(usize, isize)> {
    VIEW.with(|v| {
        let v = v.borrow();
        let v = v.as_ref()?;
        let i = lay::hit_card(&v.grid.cards, x, y)?;
        let card = &v.cards[i];
        let inner = lay::inner(v.grid.cards[i], v.dpi, v.aspect);
        let (shown, _) = lay::rows_plan(card.windows.len());
        let target = lay::hit_row(inner.list, shown, v.dpi, x, y).map_or(0, |r| card.windows[r].hwnd);
        Some((card.id, target))
    })
}

// ---- Paint ----

fn rc(r: R) -> RECT {
    RECT { left: r.x, top: r.y, right: r.right(), bottom: r.bottom() }
}

unsafe fn fill(hdc: HDC, r: R, color: u32) {
    unsafe {
        let b = CreateSolidBrush(COLORREF(color));
        FillRect(hdc, &rc(r), b);
        let _ = DeleteObject(b.into());
    }
}

unsafe fn text(hdc: HDC, s: &str, r: R, color: u32, flags: DRAW_TEXT_FORMAT) {
    unsafe {
        let mut t: Vec<u16> = s.encode_utf16().collect();
        let mut rr = rc(r);
        SetTextColor(hdc, COLORREF(color));
        DrawTextW(hdc, &mut t, &mut rr, flags | DT_NOPREFIX);
    }
}

unsafe fn font(size: i32, weight: i32, dpi: u32) -> HFONT {
    unsafe {
        CreateFontW(
            -lay::scaled(size, dpi),
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            0,
            w!("Segoe UI"),
        )
    }
}

unsafe fn paint(h: HWND) {
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let hdc = BeginPaint(h, &mut ps);
        let mut client = RECT::default();
        let _ = GetClientRect(h, &mut client);
        let (cw, ch) = (client.right - client.left, client.bottom - client.top);
        // Draw to a bitmap first: no flicker.
        let mem = CreateCompatibleDC(Some(hdc));
        let bmp = CreateCompatibleBitmap(hdc, cw.max(1), ch.max(1));
        let old_bmp = SelectObject(mem, bmp.into());
        fill(mem, R { x: 0, y: 0, w: cw, h: ch }, BG);
        VIEW.with(|v| {
            if let Some(v) = v.borrow().as_ref() {
                draw_cards(mem, v);
            }
        });
        let _ = BitBlt(hdc, 0, 0, cw, ch, Some(mem), 0, 0, SRCCOPY);
        SelectObject(mem, old_bmp);
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(mem);
        let _ = EndPaint(h, &ps);
    }
}

unsafe fn draw_cards(hdc: HDC, v: &View) {
    unsafe {
        let dpi = v.dpi;
        let s = |n: i32| lay::scaled(n, dpi);
        let f_head = font(20, 600, dpi);
        let f_row = font(14, 400, dpi);
        SetBkMode(hdc, TRANSPARENT);
        SetStretchBltMode(hdc, HALFTONE);
        let old_font = SelectObject(hdc, f_row.into());
        for (i, (card, &rect)) in v.cards.iter().zip(&v.grid.cards).enumerate() {
            let selected = i == v.selected;
            // Card background and edge.
            let pen = CreatePen(PS_SOLID, if selected { s(3) } else { 1 }, COLORREF(if selected { ACCENT } else { CARD_EDGE }));
            let brush = CreateSolidBrush(COLORREF(CARD));
            let (op, ob) = (SelectObject(hdc, pen.into()), SelectObject(hdc, brush.into()));
            let _ = RoundRect(hdc, rect.x, rect.y, rect.right(), rect.bottom(), s(12), s(12));
            SelectObject(hdc, op);
            SelectObject(hdc, ob);
            let _ = DeleteObject(pen.into());
            let _ = DeleteObject(brush.into());

            let inner = lay::inner(rect, dpi, v.aspect);
            // Header: a mark for the active workspace, then the number.
            let mut tx = inner.header.x;
            if card.active {
                let d = s(10);
                let ab = CreateSolidBrush(COLORREF(ACCENT));
                let ap = CreatePen(PS_SOLID, 1, COLORREF(ACCENT));
                let (op, ob) = (SelectObject(hdc, ap.into()), SelectObject(hdc, ab.into()));
                let cy = inner.header.y + inner.header.h / 2;
                let _ = Ellipse(hdc, tx, cy - d / 2, tx + d, cy + d / 2);
                SelectObject(hdc, op);
                SelectObject(hdc, ob);
                let _ = DeleteObject(ap.into());
                let _ = DeleteObject(ab.into());
            }
            tx += s(18);
            SelectObject(hdc, f_head.into());
            let head = R { x: tx, y: inner.header.y, w: inner.header.right() - tx, h: inner.header.h };
            text(hdc, &card.number.to_string(), head, TEXT, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
            SelectObject(hdc, f_row.into());

            // Snapshot, or a plain placeholder.
            match card.thumb.as_ref().filter(|t| t.w > 0 && t.h > 0 && t.bgra.len() >= (t.w * t.h * 4) as usize) {
                Some(t) => {
                    let d = lay::thumb_fit(t.w, t.h, inner.thumb);
                    let bmi = BITMAPINFO {
                        bmiHeader: BITMAPINFOHEADER {
                            biSize: size_of::<BITMAPINFOHEADER>() as u32,
                            biWidth: t.w,
                            biHeight: -t.h, // top-down
                            biPlanes: 1,
                            biBitCount: 32,
                            biCompression: BI_RGB.0,
                            ..Default::default()
                        },
                        ..Default::default()
                    };
                    StretchDIBits(hdc, d.x, d.y, d.w, d.h, 0, 0, t.w, t.h, Some(t.bgra.as_ptr() as *const _), &bmi, DIB_RGB_COLORS, SRCCOPY);
                    if card.trailing && card.windows.is_empty() {
                        // The label goes over the picture, on a band that keeps it readable.
                        let bh = s(36).min(inner.thumb.h);
                        let band = R { x: inner.thumb.x, y: inner.thumb.y + (inner.thumb.h - bh) / 2, w: inner.thumb.w, h: bh };
                        fill(hdc, band, PLACEHOLDER);
                        text(hdc, "+  New workspace", band, TEXT, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                    }
                }
                None => {
                    fill(hdc, inner.thumb, PLACEHOLDER);
                    let label = match (card.windows.is_empty(), card.trailing) {
                        (true, true) => "+  New workspace",
                        (true, false) => "empty",
                        _ => "no preview",
                    };
                    text(hdc, label, inner.thumb, MUTED, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                }
            }

            // Window rows: icon and title.
            let (shown, more) = lay::rows_plan(card.windows.len());
            for (ri, row) in card.windows.iter().take(shown).enumerate() {
                let rr = lay::row_rect(inner.list, ri, dpi);
                let isz = s(16);
                if row.icon != 0 {
                    let _ = DrawIconEx(hdc, rr.x, rr.y + (rr.h - isz) / 2, HICON(row.icon as *mut std::ffi::c_void), isz, isz, 0, None, DI_NORMAL);
                }
                let tr = R { x: rr.x + isz + s(6), y: rr.y, w: rr.w - isz - s(6), h: rr.h };
                text(hdc, &row.title, tr, TEXT, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
            }
            if more > 0 {
                let rr = lay::row_rect(inner.list, shown, dpi);
                text(hdc, &format!("+{more} more"), R { x: rr.x + s(22), ..rr }, MUTED, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
            }
        }
        SelectObject(hdc, old_font);
        let _ = DeleteObject(f_head.into());
        let _ = DeleteObject(f_row.into());
    }
}
