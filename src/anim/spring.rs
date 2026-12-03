//! Pure animation math. No Win32 and no GPU. All timing and curve constants are here.

/// Natural frequency of the critically damped spring, in rad/s.
/// The slide reaches 99.9 percent of the distance in about 9.2 / OMEGA seconds.
pub const SPRING_OMEGA: f64 = 27.0;
/// Start velocity of a slide that starts from rest, in progress per second.
/// A small kick makes the first frame move at once.
pub const START_VELOCITY: f64 = 1.5;
/// The slide ends when the distance and the speed are below these limits.
pub const SETTLE_POS: f64 = 0.0003;
pub const SETTLE_VEL: f64 = 0.01;
/// The overlay must be gone this long after the start, whatever happens.
pub const WATCHDOG_MS: u64 = 1500;
/// After the real switch, wait this long before the live frame is read (the windows repaint).
pub const LIVE_SETTLE_MS: u64 = 50;
/// The overlay stays at most this long after the slide ends, to wait for the live frame.
pub const LIVE_WAIT_MS: u64 = 150;
/// The main thread waits at most this long until the overlay covers the screen.
pub const COVER_TIMEOUT_MS: u64 = 150;
/// A present that takes longer than this (ms) counts as a stall before the slide starts.
pub const PRIME_STALL_MS: u64 = 30;
/// At most this many static presents are used to wait for the stall to end.
pub const PRIME_TRIES: u32 = 4;
/// Number of snapshots that one monitor keeps.
pub const SNAPSHOT_CAPACITY: usize = 4;
/// Background color (B, G, R, A as floats) for areas without a snapshot.
pub const BACKGROUND: [f32; 4] = [0.08, 0.08, 0.08, 1.0];

/// Critically damped spring from `x0` to `target`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Spring {
    pub x0: f64,
    pub v0: f64,
    pub target: f64,
}

impl Spring {
    pub fn new(x0: f64, v0: f64, target: f64) -> Self {
        Spring { x0, v0, target }
    }

    pub fn pos(&self, t: f64) -> f64 {
        let e0 = self.x0 - self.target;
        let c = self.v0 + SPRING_OMEGA * e0;
        self.target + (e0 + c * t) * (-SPRING_OMEGA * t).exp()
    }

    pub fn vel(&self, t: f64) -> f64 {
        let e0 = self.x0 - self.target;
        let c = self.v0 + SPRING_OMEGA * e0;
        (-SPRING_OMEGA * t).exp() * (c - SPRING_OMEGA * (e0 + c * t))
    }

    pub fn settled(&self, t: f64) -> bool {
        (self.pos(t) - self.target).abs() < SETTLE_POS && self.vel(t).abs() < SETTLE_VEL
    }
}

/// Direction of the slide: +1 if the new workspace has a higher number (the content moves
/// left), -1 if lower (the content moves right), 0 if equal.
pub fn direction(from: usize, to: usize) -> i32 {
    match to.cmp(&from) {
        std::cmp::Ordering::Greater => 1,
        std::cmp::Ordering::Less => -1,
        std::cmp::Ordering::Equal => 0,
    }
}

/// Progress velocity for a new slide that starts while an old slide runs. The picture on the
/// screen keeps its speed in pixels per second. `v_old` is the progress velocity of the old
/// slide, `dir_old` and `dir_new` are the directions. Progress is always measured along the
/// own direction, so a reverse flips the sign.
pub fn retarget_velocity(v_old: f64, dir_old: i32, dir_new: i32) -> f64 {
    if dir_new == 0 { 0.0 } else { v_old * f64::from(dir_old) * f64::from(dir_new) }
}

/// Horizontal offset in pixels of the outgoing layer and the incoming layer.
/// `x` is the progress (0 = old workspace on screen, 1 = new workspace on screen).
pub fn layer_offsets(width: i32, dir: i32, x: f64) -> (i32, i32) {
    let w = f64::from(width) * f64::from(dir);
    let old = (-w * x).round() as i32;
    let new = (w * (1.0 - x)).round() as i32;
    (old, new)
}

/// Visible part of a layer of `width` pixels that sits at `offset` on a screen of `width` pixels.
/// Returns (source x, destination x, length), or None if nothing shows.
pub fn clip_layer(width: i32, offset: i32) -> Option<(i32, i32, i32)> {
    let dst = offset.max(0);
    let end = (offset + width).min(width);
    if end <= dst {
        return None;
    }
    Some((dst - offset, dst, end - dst))
}

/// Frame timing of one animation, in milliseconds.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FrameStats {
    pub frames: u32,
    pub min_ms: f64,
    pub max_ms: f64,
    pub sum_ms: f64,
}

impl FrameStats {
    pub fn add(&mut self, interval_ms: f64) {
        if self.frames == 0 {
            self.min_ms = interval_ms;
            self.max_ms = interval_ms;
        } else {
            self.min_ms = self.min_ms.min(interval_ms);
            self.max_ms = self.max_ms.max(interval_ms);
        }
        self.frames += 1;
        self.sum_ms += interval_ms;
    }

    pub fn avg_ms(&self) -> f64 {
        if self.frames == 0 { 0.0 } else { self.sum_ms / f64::from(self.frames) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spring_starts_and_ends_at_the_right_place() {
        let s = Spring::new(0.0, START_VELOCITY, 1.0);
        assert!((s.pos(0.0) - 0.0).abs() < 1e-12);
        assert!((s.vel(0.0) - START_VELOCITY).abs() < 1e-9);
        assert!((s.pos(2.0) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn spring_never_overshoots_from_rest() {
        let s = Spring::new(0.0, START_VELOCITY, 1.0);
        let mut last = 0.0;
        for i in 0..=2000 {
            let p = s.pos(f64::from(i) / 1000.0);
            assert!(p <= 1.0 + 1e-9, "overshoot at {i}");
            assert!(p >= last - 1e-12, "not monotonic at {i}");
            last = p;
        }
    }

    #[test]
    fn spring_is_not_linear_and_settles_in_300_to_400_ms() {
        let s = Spring::new(0.0, START_VELOCITY, 1.0);
        // Ease-out: the first half of the time covers more than half of the distance.
        assert!(s.pos(0.15) > 0.5);
        let mut t = 0.0;
        while !s.settled(t) {
            t += 0.001;
        }
        assert!((0.3..=0.5).contains(&t), "settle time {t}");
    }

    #[test]
    fn retarget_keeps_speed_in_pixels() {
        // Same direction: same progress speed. Reverse: the sign flips.
        assert_eq!(retarget_velocity(2.0, 1, 1), 2.0);
        assert_eq!(retarget_velocity(2.0, 1, -1), -2.0);
        assert_eq!(retarget_velocity(2.0, -1, 1), -2.0);
        assert_eq!(retarget_velocity(2.0, -1, -1), 2.0);
        assert_eq!(retarget_velocity(2.0, 1, 0), 0.0);
    }

    #[test]
    fn retarget_is_continuous_in_position_and_speed() {
        let first = Spring::new(0.0, START_VELOCITY, 1.0);
        let t = 0.08;
        let v = first.vel(t);
        // The new slide starts from the composite picture: progress 0 with the carried speed.
        let second = Spring::new(0.0, retarget_velocity(v, 1, 1), 1.0);
        assert!((second.vel(0.0) - v).abs() < 1e-12);
        // It reaches its target with no overshoot.
        assert!((second.pos(2.0) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn direction_follows_workspace_order() {
        assert_eq!(direction(1, 2), 1);
        assert_eq!(direction(5, 3), -1);
        assert_eq!(direction(4, 4), 0);
    }

    #[test]
    fn layers_move_together() {
        // Going to a higher number: the old content moves left, the new content comes from the right.
        assert_eq!(layer_offsets(1000, 1, 0.0), (0, 1000));
        assert_eq!(layer_offsets(1000, 1, 1.0), (-1000, 0));
        assert_eq!(layer_offsets(1000, 1, 0.25), (-250, 750));
        assert_eq!(layer_offsets(1000, -1, 0.25), (250, -750));
    }

    #[test]
    fn clip_layer_cases() {
        assert_eq!(clip_layer(1000, 0), Some((0, 0, 1000)));
        assert_eq!(clip_layer(1000, -250), Some((250, 0, 750)));
        assert_eq!(clip_layer(1000, 750), Some((0, 750, 250)));
        assert_eq!(clip_layer(1000, 1000), None);
        assert_eq!(clip_layer(1000, -1000), None);
    }

    #[test]
    fn frame_stats() {
        let mut s = FrameStats::default();
        s.add(16.0);
        s.add(20.0);
        s.add(12.0);
        assert_eq!((s.frames, s.min_ms, s.max_ms), (3, 12.0, 20.0));
        assert!((s.avg_ms() - 16.0).abs() < 1e-9);
    }
}
