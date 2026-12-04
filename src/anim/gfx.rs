//! GPU side of the animation: D3D11 device, desktop duplication (capture), the overlay window
//! and its flip-model swap chain. One `Gfx` belongs to one monitor and to one thread.
//! The layers are copied with CopySubresourceRegion, so no shader is needed.

use std::ffi::c_void;

use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{Interface, w};

use super::spring::{BACKGROUND, clip_layer};

/// A small picture in memory: B, G, R, A bytes, top row first.
pub struct Thumb {
    pub w: i32,
    pub h: i32,
    pub bgra: Vec<u8>,
}

pub struct Gfx {
    device: ID3D11Device,
    ctx: ID3D11DeviceContext,
    output: IDXGIOutput1,
    dup: Option<IDXGIOutputDuplication>,
    swap: IDXGISwapChain1,
    pub hwnd: HWND,
    /// Destroys the overlay window when the Gfx goes away.
    _overlay: OverlayGuard,
    pub w: i32,
    pub h: i32,
    /// Position of the work area inside the output.
    ox: i32,
    oy: i32,
    /// Screen where the overlay sits.
    pos: (i32, i32),
    /// Last picture of the desktop (work area only). Never contains the overlay.
    latest: ID3D11Texture2D,
    have_latest: bool,
    pub old: ID3D11Texture2D,
    pub new: ID3D11Texture2D,
    scratch: ID3D11Texture2D,
    /// CPU-readable texture that the overview reads. One for all reads.
    staging: ID3D11Texture2D,
}

fn err<E: std::fmt::Display>(what: &'static str) -> impl FnOnce(E) -> String {
    move |e| format!("{what}: {e}")
}

fn make_tex(device: &ID3D11Device, w: i32, h: i32) -> Result<ID3D11Texture2D, String> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w as u32,
        Height: h as u32,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut t: Option<ID3D11Texture2D> = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut t)) }.map_err(err("CreateTexture2D"))?;
    t.ok_or_else(|| "CreateTexture2D: no texture".to_string())
}

fn make_staging(device: &ID3D11Device, w: i32, h: i32) -> Result<ID3D11Texture2D, String> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w as u32,
        Height: h as u32,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    };
    let mut t: Option<ID3D11Texture2D> = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut t)) }.map_err(err("staging"))?;
    t.ok_or_else(|| "no staging texture".to_string())
}

impl Gfx {
    /// `monitor` is the monitor handle, `mon_rect` its rectangle and `work` the work area
    /// (all in physical pixels). The overlay covers `work`.
    pub fn new(monitor: HMONITOR, mon_rect: RECT, work: RECT) -> Result<Gfx, String> {
        unsafe {
            let (w, h) = (work.right - work.left, work.bottom - work.top);
            if w <= 0 || h <= 0 {
                return Err("empty work area".to_string());
            }
            // Find the adapter and the output of this monitor.
            let factory: IDXGIFactory1 = CreateDXGIFactory1().map_err(err("CreateDXGIFactory1"))?;
            let mut found: Option<(IDXGIAdapter1, IDXGIOutput)> = None;
            let mut i = 0;
            'outer: while let Ok(adapter) = factory.EnumAdapters1(i) {
                let mut j = 0;
                while let Ok(out) = adapter.EnumOutputs(j) {
                    let desc = out.GetDesc().map_err(err("GetDesc"))?;
                    if desc.Monitor == monitor {
                        if desc.Rotation != DXGI_MODE_ROTATION_IDENTITY && desc.Rotation != DXGI_MODE_ROTATION_UNSPECIFIED {
                            return Err("rotated output".to_string());
                        }
                        found = Some((adapter.clone(), out));
                        break 'outer;
                    }
                    j += 1;
                }
                i += 1;
            }
            let (adapter, output) = found.ok_or("output of the monitor not found")?;
            let output: IDXGIOutput1 = output.cast().map_err(err("IDXGIOutput1"))?;

            let mut device: Option<ID3D11Device> = None;
            let mut ctx: Option<ID3D11DeviceContext> = None;
            let adapter0: IDXGIAdapter = adapter.cast().map_err(err("IDXGIAdapter"))?;
            D3D11CreateDevice(
                &adapter0,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut ctx),
            )
            .map_err(err("D3D11CreateDevice"))?;
            let device = device.ok_or("no device")?;
            // One frame in the queue: Present(1) then follows the vsync of the monitor.
            if let Ok(d) = device.cast::<IDXGIDevice1>() {
                let _ = d.SetMaximumFrameLatency(1);
            }
            let ctx = ctx.ok_or("no context")?;

            // The guard destroys the overlay on every error path below.
            let guard = OverlayGuard(owner_create(work)?);
            let hwnd = guard.0;
            let swap = create_swap(&adapter, &device, hwnd, w, h)?;
            let dup = output.DuplicateOutput(&device).map_err(err("DuplicateOutput"))?;
            Ok(Gfx {
                latest: make_tex(&device, w, h)?,
                old: make_tex(&device, w, h)?,
                new: make_tex(&device, w, h)?,
                scratch: make_tex(&device, w, h)?,
                staging: make_staging(&device, w, h)?,
                device,
                ctx,
                output,
                dup: Some(dup),
                swap,
                hwnd,
                _overlay: guard,
                w,
                h,
                ox: work.left - mon_rect.left,
                oy: work.top - mon_rect.top,
                pos: (work.left, work.top),
                have_latest: false,
            })
        }
    }

    /// Read the newest desktop picture into `latest`. Returns true if a new picture came.
    /// A timeout means that the desktop did not change, so `latest` is still right.
    pub fn grab(&mut self, timeout_ms: u32) -> Result<bool, String> {
        unsafe {
            let dup = self.dup.as_ref().ok_or("no duplication")?;
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut res: Option<IDXGIResource> = None;
            match dup.AcquireNextFrame(timeout_ms, &mut info, &mut res) {
                Ok(()) => {
                    // No early return here: ReleaseFrame must run on every path.
                    let tex: Option<ID3D11Texture2D> = res.and_then(|r| r.cast().ok());
                    let mut got = false;
                    if let Some(tex) = tex
                        && (info.LastPresentTime != 0 || !self.have_latest)
                    {
                        let b = D3D11_BOX {
                            left: self.ox as u32,
                            top: self.oy as u32,
                            front: 0,
                            right: (self.ox + self.w) as u32,
                            bottom: (self.oy + self.h) as u32,
                            back: 1,
                        };
                        self.ctx.CopySubresourceRegion(&self.latest, 0, 0, 0, 0, &tex, 0, Some(&b));
                        self.have_latest = true;
                        got = true;
                    }
                    let _ = dup.ReleaseFrame();
                    Ok(got)
                }
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => Ok(false),
                Err(e) => {
                    // Access lost (lock screen, UAC, Ctrl+Alt+Del, mode change). Drop the old duplication
                    // first. If a new one fails, `has_dup` is false and the caller builds a new Gfx.
                    self.dup = None;
                    self.have_latest = false;
                    self.dup = self.output.DuplicateOutput(&self.device).ok();
                    Err(format!("AcquireNextFrame: {e}"))
                }
            }
        }
    }

    /// False if the duplication was lost and could not be made again.
    pub fn has_dup(&self) -> bool {
        self.dup.is_some()
    }
    pub fn has_latest(&self) -> bool {
        self.have_latest
    }

    /// A new texture with a copy of `latest` (a snapshot).
    pub fn snapshot_latest(&self) -> Result<ID3D11Texture2D, String> {
        self.snapshot(&self.latest)
    }

    pub fn snapshot(&self, src: &ID3D11Texture2D) -> Result<ID3D11Texture2D, String> {
        let t = make_tex(&self.device, self.w, self.h)?;
        unsafe { self.ctx.CopyResource(&t, src) };
        Ok(t)
    }

    pub fn copy_latest_to_old(&self) {
        unsafe { self.ctx.CopyResource(&self.old, &self.latest) };
    }

    pub fn copy_latest_to_new(&self) {
        unsafe { self.ctx.CopyResource(&self.new, &self.latest) };
    }

    pub fn copy_to_new(&self, src: &ID3D11Texture2D) {
        unsafe { self.ctx.CopyResource(&self.new, src) };
    }

    pub fn clear_new(&self) {
        self.clear(&self.new);
    }

    /// Make the composite of the two layers the new `old` layer (for a retarget).
    pub fn flatten_into_old(&mut self, old_off: i32, new_off: i32) {
        self.draw_to(&self.scratch.clone(), old_off, new_off);
        std::mem::swap(&mut self.old, &mut self.scratch);
    }

    fn clear(&self, tex: &ID3D11Texture2D) {
        unsafe {
            let mut rtv: Option<ID3D11RenderTargetView> = None;
            if self.device.CreateRenderTargetView(tex, None, Some(&mut rtv)).is_ok()
                && let Some(rtv) = rtv
            {
                self.ctx.ClearRenderTargetView(&rtv, &BACKGROUND);
            }
        }
    }

    fn blit(&self, dst: &ID3D11Texture2D, src: &ID3D11Texture2D, offset: i32) {
        if let Some((sx, dx, len)) = clip_layer(self.w, offset) {
            let b = D3D11_BOX { left: sx as u32, top: 0, front: 0, right: (sx + len) as u32, bottom: self.h as u32, back: 1 };
            unsafe { self.ctx.CopySubresourceRegion(dst, 0, dx as u32, 0, 0, src, 0, Some(&b)) };
        }
    }

    fn draw_to(&self, dst: &ID3D11Texture2D, old_off: i32, new_off: i32) {
        self.clear(dst);
        self.blit(dst, &self.old, old_off);
        self.blit(dst, &self.new, new_off);
    }

    /// Draw one frame to the swap chain and present it. This waits for the next vsync.
    pub fn present(&self, old_off: i32, new_off: i32) -> Result<(), String> {
        unsafe {
            let back: ID3D11Texture2D = self.swap.GetBuffer(0).map_err(err("GetBuffer"))?;
            self.draw_to(&back, old_off, new_off);
            self.swap.Present(1, DXGI_PRESENT(0)).ok().map_err(err("Present"))
        }
    }

    /// Draw one solid color to the swap chain and present it (self-test).
    pub fn present_solid(&self, color: [f32; 4]) -> Result<(), String> {
        unsafe {
            let back: ID3D11Texture2D = self.swap.GetBuffer(0).map_err(err("GetBuffer"))?;
            let mut rtv: Option<ID3D11RenderTargetView> = None;
            self.device.CreateRenderTargetView(&back, None, Some(&mut rtv)).map_err(err("CreateRenderTargetView"))?;
            self.ctx.ClearRenderTargetView(&rtv.ok_or("no rtv")?, &color);
            self.swap.Present(1, DXGI_PRESENT(0)).ok().map_err(err("Present"))
        }
    }

    pub fn show(&self) {
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                self.pos.0,
                self.pos.1,
                self.w,
                self.h,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
        }
    }

    pub fn hide(&self) {
        hide_overlay(self.hwnd.0 as isize);
    }

    pub fn set_capture_excluded(&self, excluded: bool) {
        unsafe {
            let _ = SetWindowDisplayAffinity(self.hwnd, if excluded { WDA_EXCLUDEFROMCAPTURE } else { WDA_NONE });
        }
    }

    /// The newest desktop picture as a small CPU picture (for the overview).
    pub fn latest_thumb(&self, max_w: i32, max_h: i32) -> Result<Thumb, String> {
        self.read_thumb(&self.latest, max_w, max_h)
    }

    /// Copy a texture to the CPU and scale it down (box filter) to fit in `max_w` x `max_h`.
    pub fn read_thumb(&self, src: &ID3D11Texture2D, max_w: i32, max_h: i32) -> Result<Thumb, String> {
        if max_w <= 0 || max_h <= 0 {
            return Err("empty thumbnail size".to_string());
        }
        // The same size ratio as the texture. Never larger than the texture.
        let scale = (max_w as f64 / self.w as f64).min(max_h as f64 / self.h as f64).min(1.0);
        let (tw, th) = (((self.w as f64 * scale) as i32).max(1), ((self.h as f64 * scale) as i32).max(1));
        unsafe {
            let st = &self.staging;
            self.ctx.CopyResource(st, src);
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx.Map(st, 0, D3D11_MAP_READ, 0, Some(&mut m)).map_err(err("Map"))?;
            let mut out = vec![0u8; (tw * th * 4) as usize];
            // Up to 4 x 4 samples for each target pixel.
            let (fx, fy) = (self.w as f64 / tw as f64, self.h as f64 / th as f64);
            let (nx, ny) = ((fx.ceil() as i32).clamp(1, 4), (fy.ceil() as i32).clamp(1, 4));
            for ty in 0..th {
                for tx in 0..tw {
                    let mut acc = [0u32; 3];
                    for sy in 0..ny {
                        for sx in 0..nx {
                            let x = (((tx as f64 + (sx as f64 + 0.5) / nx as f64) * fx) as i32).min(self.w - 1);
                            let y = (((ty as f64 + (sy as f64 + 0.5) / ny as f64) * fy) as i32).min(self.h - 1);
                            let p = (m.pData as *const u8).add(y as usize * m.RowPitch as usize + x as usize * 4);
                            for (c, a) in acc.iter_mut().enumerate() {
                                *a += *p.add(c) as u32;
                            }
                        }
                    }
                    let o = ((ty * tw + tx) * 4) as usize;
                    let n = (nx * ny) as u32;
                    out[o] = (acc[0] / n) as u8;
                    out[o + 1] = (acc[1] / n) as u8;
                    out[o + 2] = (acc[2] / n) as u8;
                    out[o + 3] = 255;
                }
            }
            self.ctx.Unmap(st, 0);
            Ok(Thumb { w: tw, h: th, bgra: out })
        }
    }

    /// Read one pixel (B, G, R, A) of the latest desktop picture (self-test).
    pub fn latest_pixel(&self, x: i32, y: i32) -> Result<[u8; 4], String> {
        unsafe {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: self.w as u32,
                Height: self.h as u32,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut st: Option<ID3D11Texture2D> = None;
            self.device.CreateTexture2D(&desc, None, Some(&mut st)).map_err(err("staging"))?;
            let st = st.ok_or("no staging texture")?;
            self.ctx.CopyResource(&st, &self.latest);
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx.Map(&st, 0, D3D11_MAP_READ, 0, Some(&mut m)).map_err(err("Map"))?;
            let p = (m.pData as *const u8).add(y as usize * m.RowPitch as usize + x as usize * 4);
            let px = [*p, *p.add(1), *p.add(2), *p.add(3)];
            self.ctx.Unmap(&st, 0);
            Ok(px)
        }
    }
}

/// Owns an overlay window. The drop removes it from the registry and destroys it.
struct OverlayGuard(HWND);

impl Drop for OverlayGuard {
    fn drop(&mut self) {
        owner_destroy(self.0.0 as isize);
    }
}

// ---- Overlay window registry. Exit paths use it to hide every overlay without any other state.

static OVERLAYS: std::sync::Mutex<Vec<isize>> = std::sync::Mutex::new(Vec::new());

fn lock_overlays() -> std::sync::MutexGuard<'static, Vec<isize>> {
    OVERLAYS.lock().unwrap_or_else(|e| e.into_inner())
}

fn unregister_overlay(h: isize) {
    lock_overlays().retain(|&w| w != h);
}

pub fn overlay_handles() -> Vec<isize> {
    lock_overlays().clone()
}

/// True if the handle is an overlay window of this process.
fn is_our_overlay(h: isize) -> bool {
    unsafe {
        let w = HWND(h as *mut c_void);
        if !IsWindow(Some(w)).as_bool() {
            return false;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(w, Some(&mut pid));
        if pid != windows::Win32::System::Threading::GetCurrentProcessId() {
            return false;
        }
        let mut class = [0u16; 32];
        let n = GetClassNameW(w, &mut class).max(0) as usize;
        String::from_utf16_lossy(&class[..n]) == OVERLAY_CLASS
    }
}

/// Hide an overlay from any thread. The overlay belongs to the overlay owner thread, which does
/// nothing else, so the (asynchronous) request is handled even if a render thread hangs.
/// It acts only on an overlay window of this process.
pub fn hide_overlay(h: isize) {
    if !is_our_overlay(h) {
        return;
    }
    unsafe {
        let _ = SetWindowPos(
            HWND(h as *mut c_void),
            None,
            0,
            0,
            0,
            0,
            SWP_HIDEWINDOW | SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_ASYNCWINDOWPOS,
        );
    }
}

pub fn hide_all_overlays() {
    for h in overlay_handles() {
        hide_overlay(h);
    }
}

// ---- Overlay owner thread ----
//
// All overlay windows belong to one small thread that only pumps messages. The render threads
// draw into the swap chains, but they own no window. A hung render thread can then not stop a
// hide request: the owner thread handles it.

const OVERLAY_CLASS: &str = "indigo_anim_overlay";
const WM_OWNER: u32 = WM_APP + 7;

enum OwnerCmd {
    Create(RECT, std::sync::mpsc::Sender<Result<isize, String>>),
    Destroy(isize),
}

struct Owner {
    tid: u32,
    tx: std::sync::mpsc::Sender<OwnerCmd>,
}

static OWNER: std::sync::Mutex<Option<Owner>> = std::sync::Mutex::new(None);

fn owner_send(cmd: OwnerCmd) -> Result<(), String> {
    let mut g = OWNER.lock().unwrap_or_else(|e| e.into_inner());
    if g.is_none() {
        let (tx, rx) = std::sync::mpsc::channel();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<u32>();
        std::thread::Builder::new()
            .name("indigo-anim-overlay-owner".to_string())
            .spawn(move || owner_main(rx, ready_tx))
            .map_err(err("spawn overlay owner"))?;
        let tid = ready_rx.recv_timeout(std::time::Duration::from_secs(2)).map_err(err("overlay owner start"))?;
        *g = Some(Owner { tid, tx });
    }
    let o = g.as_ref().ok_or("no overlay owner")?;
    o.tx.send(cmd).map_err(err("overlay owner send"))?;
    unsafe { PostThreadMessageW(o.tid, WM_OWNER, WPARAM(0), LPARAM(0)) }.map_err(err("overlay owner post"))
}

fn owner_main(rx: std::sync::mpsc::Receiver<OwnerCmd>, ready: std::sync::mpsc::Sender<u32>) {
    unsafe {
        let mut msg = MSG::default();
        // Make the message queue before the start is reported.
        let _ = PeekMessageW(&mut msg, None, WM_USER, WM_USER, PM_NOREMOVE);
        let _ = ready.send(windows::Win32::System::Threading::GetCurrentThreadId());
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            if msg.hwnd.0.is_null() && msg.message == WM_OWNER {
                while let Ok(cmd) = rx.try_recv() {
                    match cmd {
                        OwnerCmd::Create(work, reply) => {
                            let _ = reply.send(create_overlay(work).map(|h| h.0 as isize));
                        }
                        OwnerCmd::Destroy(h) => {
                            unregister_overlay(h);
                            let _ = DestroyWindow(HWND(h as *mut c_void));
                        }
                    }
                }
                continue;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// Make an overlay window (hidden) on the owner thread.
pub fn owner_create(work: RECT) -> Result<HWND, String> {
    let (tx, rx) = std::sync::mpsc::channel();
    owner_send(OwnerCmd::Create(work, tx))?;
    let h = rx.recv_timeout(std::time::Duration::from_secs(2)).map_err(err("overlay create"))??;
    Ok(HWND(h as *mut c_void))
}

fn owner_destroy(h: isize) {
    unregister_overlay(h);
    let _ = owner_send(OwnerCmd::Destroy(h));
}
unsafe extern "system" fn overlay_proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(h, m, w, l) }
}

fn create_overlay(work: RECT) -> Result<HWND, String> {
    unsafe {
        let hinst: HINSTANCE = GetModuleHandleW(None).map_err(err("GetModuleHandleW"))?.into();
        let class = w!("indigo_anim_overlay"); // same text as OVERLAY_CLASS
        let wc = WNDCLASSW { lpfnWndProc: Some(overlay_proc), hInstance: hinst, lpszClassName: class, ..Default::default() };
        RegisterClassW(&wc); // fails if the class exists: that is fine
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TRANSPARENT,
            class,
            w!("indigo animation"),
            WS_POPUP,
            work.left,
            work.top,
            work.right - work.left,
            work.bottom - work.top,
            None,
            None,
            Some(hinst),
            None,
        )
        .map_err(err("CreateWindowExW"))?;
        let r = SetLayeredWindowAttributes(hwnd, windows::Win32::Foundation::COLORREF(0), 255, LWA_ALPHA)
            .map_err(err("SetLayeredWindowAttributes"))
            .and_then(|()| SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE).map_err(err("SetWindowDisplayAffinity")));
        if let Err(e) = r {
            let _ = DestroyWindow(hwnd);
            return Err(e);
        }
        lock_overlays().push(hwnd.0 as isize);
        Ok(hwnd)
    }
}

unsafe fn create_swap(adapter: &IDXGIAdapter1, device: &ID3D11Device, hwnd: HWND, w: i32, h: i32) -> Result<IDXGISwapChain1, String> {
    unsafe {
        let factory: IDXGIFactory2 = adapter.GetParent().map_err(err("GetParent(IDXGIFactory2)"))?;
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: w as u32,
            Height: h as u32,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            Stereo: false.into(),
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            Scaling: DXGI_SCALING_NONE,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            AlphaMode: DXGI_ALPHA_MODE_IGNORE,
            Flags: 0,
        };
        factory.CreateSwapChainForHwnd(device, hwnd, &desc, None, None).map_err(err("CreateSwapChainForHwnd"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The overlay belongs to the owner thread, so a hide request works while a render thread
    /// is blocked. The test window is 1x1 pixel and far outside every monitor: it is not seen.
    #[test]
    fn hide_works_while_a_render_thread_hangs() {
        let off = RECT { left: -32000, top: -32000, right: -31999, bottom: -31999 };
        let h = owner_create(off).expect("overlay");
        assert!(overlay_handles().contains(&(h.0 as isize)));
        assert!(is_our_overlay(h.0 as isize));
        unsafe {
            let _ = SetWindowPos(h, Some(HWND_TOPMOST), -32000, -32000, 1, 1, SWP_NOACTIVATE | SWP_SHOWWINDOW);
            assert!(IsWindowVisible(h).as_bool());
        }
        // A "render thread" that is blocked and never reads messages. It owns no window.
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let hung = std::thread::spawn(move || {
            let _ = release_rx.recv();
        });
        let t = std::time::Instant::now();
        hide_all_overlays();
        while unsafe { IsWindowVisible(h).as_bool() } && t.elapsed() < std::time::Duration::from_secs(2) {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(unsafe { !IsWindowVisible(h).as_bool() }, "overlay still visible");
        let _ = release_tx.send(());
        let _ = hung.join();
        // The guard removes the window and the registry entry.
        drop(OverlayGuard(h));
        let t = std::time::Instant::now();
        while is_our_overlay(h.0 as isize) && t.elapsed() < std::time::Duration::from_secs(2) {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(!is_our_overlay(h.0 as isize));
        assert!(!overlay_handles().contains(&(h.0 as isize)));
    }

    #[test]
    fn hide_ignores_windows_that_are_not_overlays() {
        // The desktop window is not an overlay: it must be left alone.
        let desktop = unsafe { GetDesktopWindow() };
        assert!(!is_our_overlay(desktop.0 as isize));
        assert!(!is_our_overlay(0));
    }
}
