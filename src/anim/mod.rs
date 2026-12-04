//! Workspace switch animation (step 2). See docs/swipe-animation.md.
//!
//! One worker thread for each monitor owns the GPU state, the overlay window and the
//! snapshots. The main thread only sends commands. The slide runs on the worker thread with
//! a vsync-paced `Present`, so a busy main thread cannot make it stutter.
//!
//! Safety rules:
//! - The overlay covers the screen before the main thread switches the windows (`begin` waits).
//! - The worker removes the overlay at most `WATCHDOG_MS` after the start, whatever happens.
//! - `destroy_all` hides every overlay. It needs no state, so exit paths and the panic hook can call it.
//! - If a step fails, `begin` returns false and the caller does the instant switch.

pub mod gfx;
pub mod snapcache;
pub mod spring;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError, channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::UI::WindowsAndMessaging::{DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage};

pub use gfx::Thumb;
use gfx::Gfx;

/// The main thread waits this long for the pictures of the overview.
const THUMB_TIMEOUT_MS: u64 = 400;
use snapcache::{SnapCache, SnapKey};
use spring::*;

/// Set by `destroy_all`. Workers then stop and never show an overlay again.
static ABORT_ALL: AtomicBool = AtomicBool::new(false);
/// Frame timing of the last finished animation.
static LAST_STATS: Mutex<Option<FrameStats>> = Mutex::new(None);

pub fn last_stats() -> Option<FrameStats> {
    LAST_STATS.lock().unwrap_or_else(|e| e.into_inner()).take()
}

/// Hide all overlays at once. Safe to call from any thread, also from a panic hook.
pub fn destroy_all() {
    ABORT_ALL.store(true, Ordering::SeqCst);
    gfx::hide_all_overlays();
}

/// Hide all overlays, but allow new animations (the main thread watchdog uses this).
pub fn hide_all() {
    gfx::hide_all_overlays();
}

pub fn any_overlay_visible() -> bool {
    use windows::Win32::UI::WindowsAndMessaging::IsWindowVisible;
    gfx::overlay_handles()
        .into_iter()
        .any(|h| unsafe { IsWindowVisible(windows::Win32::Foundation::HWND(h as *mut std::ffi::c_void)).as_bool() })
}

/// Place of one monitor in physical pixels.
#[derive(Clone, Copy)]
pub struct Geo {
    pub monitor: isize,
    pub mon_rect: RECT,
    pub work: RECT,
}

struct BeginArgs {
    geo: Geo,
    /// Stable workspace ids (the keys of the snapshots).
    from: usize,
    to: usize,
    /// +1: the new workspace is to the right (the content moves left), -1: to the left.
    dir: i32,
    watchdog: Duration,
    cancel: Arc<AtomicBool>,
    ack: Sender<bool>,
}

enum Cmd {
    Warm(Geo),
    Begin(Box<BeginArgs>),
    SwitchDone,
    /// The windows of one workspace (or all, None) changed: the snapshots are not right.
    Invalidate(Option<usize>),
    /// Small CPU pictures of workspaces, for the overview.
    Thumbs(Box<ThumbArgs>),
}

struct ThumbArgs {
    /// Stable workspace ids.
    ids: Vec<usize>,
    /// The workspace that shows now: its picture is the live desktop.
    active: usize,
    max_w: i32,
    max_h: i32,
    /// One message for each finished picture. The worker drops the sender at the end.
    reply: Sender<(usize, Thumb)>,
}

struct Worker {
    tx: Sender<Cmd>,
    cancel: Arc<AtomicBool>,
    _join: JoinHandle<()>,
}

/// The animation front end. It belongs to the main thread.
pub struct Animator {
    workers: HashMap<String, Worker>,
    enabled: bool,
    logged: bool,
}

impl Animator {
    pub fn new() -> Self {
        ABORT_ALL.store(false, Ordering::SeqCst);
        Animator { workers: HashMap::new(), enabled: true, logged: false }
    }

    /// A new animator after a display change. The old workers stop and their overlays go away.
    pub fn new_after_reset(old: Option<Animator>) -> Animator {
        if let Some(mut o) = old {
            o.reset();
        }
        Animator::new()
    }

    fn worker(&mut self, name: &str) -> &mut Worker {
        self.workers.entry(name.to_string()).or_insert_with(|| {
            let (tx, rx) = channel();
            let join = std::thread::Builder::new()
                .name(format!("indigo-anim {name}"))
                .spawn(move || worker_main(rx))
                .expect("spawn animation thread");
            Worker { tx, cancel: Arc::new(AtomicBool::new(false)), _join: join }
        })
    }

    /// Prepare a monitor (device, capture, overlay) so the first switch is fast.
    pub fn warm(&mut self, name: &str, geo: Geo) {
        if self.enabled {
            let _ = self.worker(name).tx.send(Cmd::Warm(geo));
        }
    }

    /// Cover the work area of a monitor with the old picture. It returns when the overlay is on
    /// screen. Only then may the caller switch the windows. Returns false if the caller must do
    /// the instant switch.
    pub fn begin(&mut self, name: &str, geo: Geo, from: usize, to: usize, dir: i32) -> bool {
        self.begin_ex(name, geo, from, to, dir, Duration::from_millis(WATCHDOG_MS))
    }

    pub fn begin_ex(&mut self, name: &str, geo: Geo, from: usize, to: usize, dir: i32, watchdog: Duration) -> bool {
        if !self.enabled || ABORT_ALL.load(Ordering::SeqCst) {
            return false;
        }
        let (ack, ack_rx) = channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let w = self.worker(name);
        // The cancel flag of an older begin is not touched: a running slide holds it, and a
        // retarget must not hide the overlay. A begin that timed out has set its own flag.
        w.cancel = cancel.clone();
        let args = BeginArgs { geo, from, to, dir, watchdog, cancel: cancel.clone(), ack };
        if w.tx.send(Cmd::Begin(Box::new(args))).is_err() {
            return false;
        }
        match ack_rx.recv_timeout(Duration::from_millis(COVER_TIMEOUT_MS)) {
            Ok(true) => true,
            other => {
                cancel.store(true, Ordering::SeqCst);
                if !self.logged {
                    self.logged = true;
                    log::warn!("animation not available ({other:?}): instant switch");
                }
                false
            }
        }
    }

    /// The caller switched the windows. The worker can read the live picture now.
    pub fn switch_done(&mut self, name: &str) {
        if let Some(w) = self.workers.get(name) {
            let _ = w.tx.send(Cmd::SwitchDone);
        }
    }

    /// Small pictures of the cached snapshots of a monitor, for the overview. A workspace without
    /// a snapshot is not in the result. The picture of `active` is the live desktop. Waits a short
    /// time for the worker.
    pub fn thumbs(&mut self, name: &str, ids: &[usize], active: usize, max_w: i32, max_h: i32) -> Vec<(usize, Thumb)> {
        if !self.enabled || ABORT_ALL.load(Ordering::SeqCst) {
            return Vec::new();
        }
        let Some(w) = self.workers.get(name) else { return Vec::new() };
        let (reply, rx) = channel();
        let args = ThumbArgs { ids: ids.to_vec(), active, max_w, max_h, reply };
        if w.tx.send(Cmd::Thumbs(Box::new(args))).is_err() {
            return Vec::new();
        }
        // Take the pictures that come in time. A late picture is lost, the others stay.
        let deadline = Instant::now() + Duration::from_millis(THUMB_TIMEOUT_MS);
        let mut out = Vec::new();
        while let Ok(t) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            out.push(t);
        }
        out
    }

    pub fn invalidate(&mut self, name: &str, ws: Option<usize>) {
        if let Some(w) = self.workers.get(name) {
            let _ = w.tx.send(Cmd::Invalidate(ws));
        }
    }

    /// Stop all workers (display change). Overlays go away. New workers start on demand.
    pub fn reset(&mut self) {
        gfx::hide_all_overlays();
        for (_, w) in self.workers.drain() {
            w.cancel.store(true, Ordering::SeqCst);
            // The worker ends when the channel closes.
        }
    }
}

// ---- Worker thread ----

struct Active {
    spring: Spring,
    dir: i32,
    to: usize,
    start: Instant,
    deadline: Instant,
    switch_done: Option<Instant>,
    live: bool,
    /// False until the real switch is done. The slide then starts.
    moving: bool,
    cancel: Arc<AtomicBool>,
    last_present: Option<Instant>,
    stats: FrameStats,
}

struct State {
    gfx: Option<Gfx>,
    geo: Option<Geo>,
    cache: SnapCache<ID3D11Texture2D>,
    active: Option<Active>,
}

fn same_geo(a: &Geo, b: &Geo) -> bool {
    let r = |x: &RECT, y: &RECT| (x.left, x.top, x.right, x.bottom) == (y.left, y.top, y.right, y.bottom);
    a.monitor == b.monitor && r(&a.work, &b.work) && r(&a.mon_rect, &b.mon_rect)
}

fn pump_messages() {
    unsafe {
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

fn worker_main(rx: Receiver<Cmd>) {
    let mut st = State { gfx: None, geo: None, cache: SnapCache::new(SNAPSHOT_CAPACITY), active: None };
    loop {
        pump_messages();
        if ABORT_ALL.load(Ordering::SeqCst) {
            break;
        }
        let cmd = if st.active.is_some() {
            match rx.try_recv() {
                Ok(c) => Some(c),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => break,
            }
        } else {
            match rx.recv_timeout(Duration::from_millis(40)) {
                Ok(c) => Some(c),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        };
        if let Some(c) = cmd {
            match c {
                Cmd::Warm(geo) => {
                    if let Err(e) = st.ensure(geo) {
                        log::warn!("animation warm-up failed: {e}");
                    }
                }
                Cmd::Begin(a) => {
                    let ack = a.ack.clone();
                    match st.begin(&a) {
                        Ok(()) => {
                            let _ = ack.send(true);
                        }
                        Err(e) => {
                            // A begin that was cancelled before it changed anything must not
                            // touch a slide that runs.
                            if e != CANCELLED {
                                log::warn!("animation begin failed: {e}");
                                st.finish();
                            }
                            let _ = ack.send(false);
                        }
                    }
                }
                Cmd::SwitchDone => {
                    if let Some(a) = st.active.as_mut() {
                        a.switch_done = Some(Instant::now());
                    }
                }
                Cmd::Invalidate(ws) => {
                    // The old textures are dropped with the returned values.
                    let _ = match ws {
                        Some(w) => st.cache.invalidate_ws(w),
                        None => st.cache.invalidate_all(),
                    };
                }
                Cmd::Thumbs(a) => {
                    st.thumbs(&a);
                }
            }
        }
        if st.active.is_some()
            && let Err(e) = st.frame()
        {
            log::warn!("animation frame failed: {e}");
            st.finish();
        }
    }
    st.finish();
}

/// Error text of a begin that was cancelled before it changed anything.
const CANCELLED: &str = "cancelled";

impl State {
    fn key(&self, ws: usize) -> SnapKey {
        let g = self.gfx.as_ref();
        SnapKey { ws, width: g.map_or(0, |g| g.w), height: g.map_or(0, |g| g.h) }
    }

    /// Small pictures for the overview. It never changes the cache order that matters for a slide
    /// (a read only makes an entry the most recent one).
    fn thumbs(&mut self, a: &ThumbArgs) {
        // While a slide runs, the worker must not stall: no pictures (the cards show placeholders).
        // The caller sees the closed channel at once.
        if self.active.is_some() {
            return;
        }
        let Some(g) = self.gfx.as_mut() else { return };
        let _ = g.grab(if g.has_latest() { 0 } else { 100 });
        for &id in &a.ids {
            let key = SnapKey { ws: id, width: g.w, height: g.h };
            let t = if id == a.active && g.has_latest() {
                g.latest_thumb(a.max_w, a.max_h).ok()
            } else {
                self.cache.get(key).and_then(|tex| g.read_thumb(tex, a.max_w, a.max_h).ok())
            };
            // Send each picture at once: a late reader still gets the first ones.
            if let Some(t) = t
                && a.reply.send((id, t)).is_err()
            {
                return;
            }
        }
    }

    fn ensure(&mut self, geo: Geo) -> Result<(), String> {
        // A Gfx that lost its duplication (lock screen, UAC) is built again.
        if self.gfx.as_ref().is_some_and(|g| g.has_dup()) && self.geo.as_ref().is_some_and(|g| same_geo(g, &geo)) {
            return Ok(());
        }
        self.finish();
        self.gfx = None;
        let _ = self.cache.invalidate_all();
        self.geo = None;
        let g = Gfx::new(HMONITOR(geo.monitor as *mut std::ffi::c_void), geo.mon_rect, geo.work)?;
        self.gfx = Some(g);
        self.geo = Some(geo);
        Ok(())
    }

    /// Hide the overlay and stop the animation. The live picture becomes the snapshot of the new workspace.
    fn finish(&mut self) {
        let act = self.active.take();
        // Store the statistics first: a reader that sees the overlay gone must find them.
        if let Some(a) = act.as_ref()
            && a.stats.frames > 0
        {
            *LAST_STATS.lock().unwrap_or_else(|e| e.into_inner()) = Some(a.stats);
        }
        if let Some(g) = self.gfx.as_ref() {
            g.hide();
        }
        if let Some(a) = act
            && a.live
            && let Some(g) = self.gfx.as_ref()
            && let Ok(snap) = g.snapshot_latest()
        {
            let _ = self.cache.put(SnapKey { ws: a.to, width: g.w, height: g.h }, snap);
        }
    }
    fn begin(&mut self, a: &BeginArgs) -> Result<(), String> {
        if a.cancel.load(Ordering::SeqCst) || ABORT_ALL.load(Ordering::SeqCst) {
            return Err(CANCELLED.to_string());
        }
        // A retarget keeps the overlay, so keep the old animation while we check the geometry.
        if self.active.is_some() && !self.geo.as_ref().is_some_and(|g| same_geo(g, &a.geo)) {
            self.finish();
        }
        self.ensure(a.geo)?;
        let key_to = self.key(a.to);
        let key_from = self.key(a.from);
        let g = self.gfx.as_mut().ok_or("no gfx")?;
        // Update the newest picture. The first time, wait a little for the first frame.
        let _ = g.grab(if g.has_latest() { 0 } else { 100 });
        if !g.has_latest() {
            return Err("no desktop picture".to_string());
        }
        let now = Instant::now();
        let dir = a.dir;
        if dir == 0 {
            return Err("same workspace".to_string());
        }
        let fresh;
        let spring;
        let mut evicted = Vec::new();
        if let Some(act) = self.active.as_mut() {
            // Retarget: the composite of the running slide is the new old picture.
            fresh = false;
            let t = act.start.elapsed().as_secs_f64();
            let (x, v) = (act.spring.pos(t), act.spring.vel(t));
            let (o, n) = layer_offsets(g.w, act.dir, x);
            if act.live {
                let snap = g.snapshot(&g.new)?;
                evicted.extend(self.cache.put(SnapKey { ws: act.to, ..key_to }, snap));
            }
            g.flatten_into_old(o, n);
            spring = Spring::new(0.0, retarget_velocity(v, act.dir, dir), 1.0);
        } else {
            fresh = true;
            g.copy_latest_to_old();
            let snap = g.snapshot_latest()?;
            evicted.extend(self.cache.put(key_from, snap));
            spring = Spring::new(0.0, START_VELOCITY, 1.0);
        }
        drop(evicted);
        match self.cache.get(key_to) {
            Some(t) => g.copy_to_new(t),
            None => g.clear_new(),
        }
        let (o, n) = layer_offsets(g.w, dir, 0.0);
        g.present(o, n)?;
        if a.cancel.load(Ordering::SeqCst) || ABORT_ALL.load(Ordering::SeqCst) {
            // A fresh begin has not shown the overlay yet. A retarget already changed the layers.
            return Err(if fresh { CANCELLED } else { "aborted" }.to_string());
        }
        if fresh {
            g.show();
            // The caller can have given up while we drew. Then remove the overlay at once.
            if a.cancel.load(Ordering::SeqCst) || ABORT_ALL.load(Ordering::SeqCst) {
                g.hide();
                return Err(CANCELLED.to_string());
            }
            // Wait for the next composition: after this the old picture is on screen.
            unsafe {
                let _ = DwmFlush();
            }
        }
        let first_start = self.active.as_ref().map_or(now, |x| x.deadline - a.watchdog);
        self.active = Some(Active {
            spring,
            dir,
            to: a.to,
            start: Instant::now(),
            deadline: first_start + a.watchdog,
            switch_done: None,
            live: false,
            moving: false,
            cancel: a.cancel.clone(),
            last_present: None,
            stats: FrameStats::default(),
        });
        Ok(())
    }

    fn frame(&mut self) -> Result<(), String> {
        let g = self.gfx.as_mut().ok_or("no gfx")?;
        let a = self.active.as_mut().ok_or("no animation")?;
        if a.cancel.load(Ordering::SeqCst) || ABORT_ALL.load(Ordering::SeqCst) || Instant::now() >= a.deadline {
            self.finish();
            return Ok(());
        }
        // The overlay shows the old picture. The slide starts when the real switch is done:
        // the switch loads the compositor, and a stall in a running slide is visible.
        if !a.moving {
            if a.switch_done.is_none() {
                std::thread::sleep(Duration::from_millis(1));
                return Ok(());
            }
            // The first presents after the switch can stall for tens of ms (the compositor handles
            // the cloaks). Present the static first frame until a present is quick again, then
            // start the clock. The stall does not eat the beginning of the slide.
            let (o, n) = layer_offsets(g.w, a.dir, 0.0);
            for _ in 0..PRIME_TRIES {
                let t = Instant::now();
                g.present(o, n)?;
                if t.elapsed() < Duration::from_millis(PRIME_STALL_MS) {
                    break;
                }
            }
            a.moving = true;
            a.start = Instant::now();
        }
        // The real switch is done and the windows had time to paint: take the live picture.
        if let Some(sd) = a.switch_done
            && !a.live
            && sd.elapsed() >= Duration::from_millis(LIVE_SETTLE_MS)
            && g.grab(0)?
        {
            g.copy_latest_to_new();
            a.live = true; // finish() stores the snapshot: no allocation inside a frame
        }
        let t = a.start.elapsed().as_secs_f64();
        let (o, n) = layer_offsets(g.w, a.dir, a.spring.pos(t));
        g.present(o, n)?;
        let now = Instant::now();
        if let Some(prev) = a.last_present.replace(now) {
            a.stats.add(now.duration_since(prev).as_secs_f64() * 1000.0);
            if now.duration_since(prev) > Duration::from_millis(15) {
                log::warn!("animation: slow frame, interval {:?} at t={:.0}ms frame {} live={}", now.duration_since(prev), t * 1000.0, a.stats.frames, a.live);
            }
        }
        if a.spring.settled(t) {
            let waited = a.switch_done.is_some_and(|sd| sd.elapsed() >= Duration::from_millis(LIVE_SETTLE_MS + LIVE_WAIT_MS));
            if a.live || waited {
                self.finish();
            }
        }
        Ok(())
    }
}

// ---- Self-test (used by `indigo.exe --selftest`). It uses only windows that indigo creates. ----

pub fn selftest(say: &mut dyn FnMut(String)) -> bool {
    use windows::Win32::Graphics::Gdi::*;
    use windows::Win32::UI::WindowsAndMessaging::*;
    let mut ok = true;
    unsafe {
        let hmon = MonitorFromPoint(windows::Win32::Foundation::POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        if !GetMonitorInfoW(hmon, &mut mi).as_bool() {
            say("FAIL: GetMonitorInfoW".to_string());
            return false;
        }
        let geo = Geo { monitor: hmon.0 as isize, mon_rect: mi.rcMonitor, work: mi.rcWork };
        say(format!(
            "anim: primary work area {}x{} at ({},{})",
            geo.work.right - geo.work.left,
            geo.work.bottom - geo.work.top,
            geo.work.left,
            geo.work.top
        ));

        // A. Premise tests: the overlay shows content, and capture does not see it.
        match Gfx::new(hmon, geo.mon_rect, geo.work) {
            Err(e) => {
                say(format!("FAIL: Gfx::new: {e}"));
                return false;
            }
            Ok(mut g) => {
                let (cx, cy) = (g.w / 2, g.h / 2);
                let red = [0.10f32, 0.20, 0.40, 1.0]; // R G B A: a calm dark blue
                let near_red = |p: [u8; 4]| p[2].abs_diff(26) < 14 && p[1].abs_diff(51) < 14 && p[0].abs_diff(102) < 14; // B G R
                let settle = |g: &mut Gfx| {
                    for _ in 0..3 {
                        let _ = g.present_solid(red);
                        let _ = DwmFlush();
                        let _ = g.grab(120);
                    }
                };
                g.set_capture_excluded(false);
                g.show();
                settle(&mut g);
                let seen = g.latest_pixel(cx, cy).unwrap_or([0; 4]);
                say(format!("overlay not excluded: capture pixel {seen:?} (expect the test color: the overlay draws)"));
                let draws = near_red(seen);
                g.set_capture_excluded(true);
                settle(&mut g);
                let seen2 = g.latest_pixel(cx, cy).unwrap_or([0; 4]);
                say(format!("overlay excluded:     capture pixel {seen2:?} (expect not the test color: capture skips it)"));
                let excluded = !near_red(seen2);
                let under = WindowFromPoint(windows::Win32::Foundation::POINT { x: geo.work.left + g.w / 2, y: geo.work.top + g.h / 2 });
                let click_through = under != g.hwnd;
                say(format!("click-through: window under the point is the overlay = {}", !click_through));
                g.hide();
                say(format!("A: overlay draws={draws} excluded_from_capture={excluded} click_through={click_through}"));
                ok &= draws && excluded && click_through;
            }
        }

        // B. One animation, with an own test window as the "switch".
        let test = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            windows::core::w!("STATIC"),
            windows::core::w!("indigo anim test window"),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            geo.work.left + 80,
            geo.work.top + 80,
            400,
            300,
            None,
            None,
            None,
            None,
        );
        let mut an = Animator::new();
        let t0 = Instant::now();
        an.warm("selftest", geo);
        std::thread::sleep(Duration::from_millis(800)); // the warm-up makes the device and the capture
        let began = an.begin("selftest", geo, 1, 2, 1);
        let cover = t0.elapsed();
        say(format!("B: begin={began} (includes the first warm-up) in {cover:?}"));
        ok &= began;
        if began {
            let t1 = Instant::now();
            if let Ok(h) = test {
                // The real switch cloaks windows: do the same (no DWM hide animation).
                match crate::hide::Backend::new() {
                    Ok(b) => {
                        let _ = b.set_cloak(h, true);
                    }
                    Err(e) => say(format!("note: no cloak backend ({e}); the test window stays")),
                }
            }
            an.switch_done("selftest");
            let mut visible_at_start = any_overlay_visible();
            let end = Instant::now() + Duration::from_millis(2500);
            while any_overlay_visible() && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(5));
            }
            let total = t1.elapsed();
            visible_at_start &= total > Duration::from_millis(100);
            let gone = !any_overlay_visible();
            match last_stats() {
                Some(s) => {
                    say(format!(
                        "B: slide done in {total:?}; frames={} interval min/avg/max = {:.2}/{:.2}/{:.2} ms",
                        s.frames,
                        s.min_ms,
                        s.avg_ms(),
                        s.max_ms
                    ));
                    ok &= s.frames >= 10;
                }
                None => {
                    say("FAIL: B: no frame statistics".to_string());
                    ok = false;
                }
            }
            say(format!("B: overlay shown during the slide={visible_at_start} removed after={gone}"));
            ok &= gone && visible_at_start;
        }
        if let Ok(h) = test
            && let Ok(b) = crate::hide::Backend::new()
        {
            let _ = b.set_cloak(h, false);
        }

        // C. Watchdog: no switch_done, so the slide waits. The watchdog (400 ms here) must remove the overlay.
        let t2 = Instant::now();
        let began = an.begin_ex("selftest", geo, 2, 3, 1, Duration::from_millis(400));
        ok &= began;
        if began {
            let end = Instant::now() + Duration::from_millis(1500);
            while any_overlay_visible() && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(5));
            }
            let took = t2.elapsed();
            let gone = !any_overlay_visible();
            say(format!("C: watchdog (400 ms) removed the overlay={gone} after {took:?}"));
            ok &= gone && took < Duration::from_millis(900);
        }
        let _ = last_stats();

        // D. Hide from outside (exit paths and the main thread backstop).
        let began = an.begin_ex("selftest", geo, 3, 4, 1, Duration::from_millis(1500));
        ok &= began;
        if began {
            let shown = any_overlay_visible();
            destroy_all();
            std::thread::sleep(Duration::from_millis(100));
            let gone = !any_overlay_visible();
            say(format!("D: destroy_all: shown before={shown} hidden after={gone}"));
            ok &= shown && gone;
        }
        an.reset();
        if let Ok(h) = test {
            let _ = DestroyWindow(h);
        }
    }
    ok
}
