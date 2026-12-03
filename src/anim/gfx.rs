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

pub struct Gfx {
    device: ID3D11Device,
    ctx: ID3D11DeviceContext,
    output: IDXGIOutput1,
    dup: Option<IDXGIOutputDuplication>,
    swap: IDXGISwapChain1,
    pub hwnd: HWND,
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
            // One frame in the queue: Present(1) then follows the vsync of the monitor.
            if let Ok(d) = device.cast::<IDXGIDevice1>() {
                let _ = d.SetMaximumFrameLatency(1);
            }
            let ctx = ctx.ok_or("no context")?;

            let hwnd = create_overlay(work)?;
            let swap = match create_swap(&adapter, &device, hwnd, w, h) {
                Ok(s) => s,
                Err(e) => {
                    let _ = DestroyWindow(hwnd);
                    return Err(e);
                }
            };
            let dup = output.DuplicateOutput(&device).map_err(err("DuplicateOutput"))?;
            Ok(Gfx {
                latest: make_tex(&device, w, h)?,
                old: make_tex(&device, w, h)?,
                new: make_tex(&device, w, h)?,
                scratch: make_tex(&device, w, h)?,
                device,
                ctx,
                output,
                dup: Some(dup),
                swap,
                hwnd,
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
                    let tex: Result<ID3D11Texture2D, _> = res.ok_or("no frame resource")?.cast();
                    let mut got = false;
                    if let Ok(tex) = tex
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
                    // Access lost (for example a secure desktop): make a new duplication.
                    self.dup = self.output.DuplicateOutput(&self.device).ok();
                    self.have_latest = false;
                    Err(format!("AcquireNextFrame: {e}"))
                }
            }
        }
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
            let _ = SetLayeredWindowAttributes(self.hwnd, windows::Win32::Foundation::COLORREF(0), 255, LWA_ALPHA);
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

impl Drop for Gfx {
    fn drop(&mut self) {
        unregister_overlay(self.hwnd.0 as isize);
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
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

/// Hide an overlay. This works from any thread and does not wait for the owner thread of the window:
/// the alpha goes to zero and the hide is asynchronous.
pub fn hide_overlay(h: isize) {
    unsafe {
        let w = HWND(h as *mut c_void);
        let _ = SetLayeredWindowAttributes(w, windows::Win32::Foundation::COLORREF(0), 0, LWA_ALPHA);
        let _ = SetWindowPos(
            w,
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

unsafe extern "system" fn overlay_proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(h, m, w, l) }
}

unsafe fn create_overlay(work: RECT) -> Result<HWND, String> {
    unsafe {
        let hinst: HINSTANCE = GetModuleHandleW(None).map_err(err("GetModuleHandleW"))?.into();
        let class = w!("indi_anim_overlay");
        let wc = WNDCLASSW { lpfnWndProc: Some(overlay_proc), hInstance: hinst, lpszClassName: class, ..Default::default() };
        RegisterClassW(&wc); // fails if the class exists: that is fine
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TRANSPARENT,
            class,
            w!("indi animation"),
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
