//! Pure logic of the workspace overview: card layout, hit tests, keyboard selection and
//! title shortening. It has no Win32 calls, so it has unit tests.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub fn right(&self) -> i32 {
        self.x + self.w
    }

    pub fn bottom(&self) -> i32 {
        self.y + self.h
    }

    pub fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.right() && py >= self.y && py < self.bottom()
    }
}

/// Most window rows that one card shows.
pub const MAX_ROWS: usize = 4;

// Sizes at 96 dpi.
const MARGIN: i32 = 48;
const GAP: i32 = 24;
const PAD: i32 = 12;
const HEADER: i32 = 32;
const ROW_H: i32 = 26;
const MAX_CARD_W: i32 = 640;

/// Scale a size from 96 dpi to `dpi`.
pub fn scaled(v: i32, dpi: u32) -> i32 {
    v * dpi as i32 / 96
}

pub struct Grid {
    pub cols: usize,
    /// One rectangle for each card, in model order, relative to the area.
    pub cards: Vec<Rect>,
}

/// Parts of one card.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Inner {
    pub header: Rect,
    /// The box for the snapshot. Use `thumb_fit` to place a picture in it.
    pub thumb: Rect,
    pub list: Rect,
}

fn extra_h(dpi: u32) -> i32 {
    2 * scaled(PAD, dpi) + scaled(HEADER, dpi) + scaled(PAD, dpi) / 2 + MAX_ROWS as i32 * scaled(ROW_H, dpi)
}

fn card_h(card_w: i32, aspect: f64, dpi: u32) -> i32 {
    let inner_w = card_w - 2 * scaled(PAD, dpi);
    (inner_w as f64 * aspect) as i32 + extra_h(dpi)
}

/// Place `count` cards in an area of `w` x `h` pixels. `aspect` is the height divided by the
/// width of the monitor. The cards are as large as possible, in rows, and centered.
pub fn card_grid(count: usize, w: i32, h: i32, dpi: u32, aspect: f64) -> Grid {
    if count == 0 {
        return Grid { cols: 1, cards: Vec::new() };
    }
    let aspect = if aspect.is_finite() && aspect > 0.0 { aspect } else { 0.5625 };
    let (margin, gap, pad) = (scaled(MARGIN, dpi), scaled(GAP, dpi), scaled(PAD, dpi));
    let avail_w = (w - 2 * margin).max(1);
    let avail_h = (h - 2 * margin).max(1);
    let min_w = 2 * pad + 16;
    let mut best = (0, 1usize);
    for cols in 1..=count {
        let rows = count.div_ceil(cols) as i32;
        let by_w = (avail_w - (cols as i32 - 1) * gap) / cols as i32;
        let row_h = (avail_h - (rows - 1) * gap) / rows;
        let by_h = ((row_h - extra_h(dpi)) as f64 / aspect) as i32 + 2 * pad;
        let cw = by_w.min(by_h).min(scaled(MAX_CARD_W, dpi)).max(min_w);
        if cw > best.0 {
            best = (cw, cols);
        }
    }
    let (cw, cols) = best;
    let ch = card_h(cw, aspect, dpi);
    let rows = count.div_ceil(cols) as i32;
    let total_h = rows * ch + (rows - 1) * gap;
    let y0 = ((h - total_h) / 2).max(0);
    let mut cards = Vec::with_capacity(count);
    for i in 0..count {
        let (r, c) = ((i / cols) as i32, (i % cols) as i32);
        let in_row = (count - (i / cols) * cols).min(cols) as i32;
        let row_w = in_row * cw + (in_row - 1) * gap;
        let x0 = ((w - row_w) / 2).max(0);
        cards.push(Rect { x: x0 + c * (cw + gap), y: y0 + r * (ch + gap), w: cw, h: ch });
    }
    Grid { cols, cards }
}

/// Header, snapshot box and window list of a card.
pub fn inner(card: Rect, dpi: u32, aspect: f64) -> Inner {
    let aspect = if aspect.is_finite() && aspect > 0.0 { aspect } else { 0.5625 };
    let pad = scaled(PAD, dpi);
    let iw = card.w - 2 * pad;
    let header = Rect { x: card.x + pad, y: card.y + pad, w: iw, h: scaled(HEADER, dpi) };
    let thumb = Rect { x: header.x, y: header.bottom(), w: iw, h: (iw as f64 * aspect) as i32 };
    let list = Rect { x: header.x, y: thumb.bottom() + pad / 2, w: iw, h: MAX_ROWS as i32 * scaled(ROW_H, dpi) };
    Inner { header, thumb, list }
}

/// The largest rectangle with the size ratio of the picture that fits in `bx`, centered in it.
pub fn thumb_fit(src_w: i32, src_h: i32, bx: Rect) -> Rect {
    if src_w <= 0 || src_h <= 0 || bx.w <= 0 || bx.h <= 0 {
        return Rect { x: bx.x, y: bx.y, w: 0, h: 0 };
    }
    // Compare src_w / src_h with bx.w / bx.h without a division.
    let (w, h) = if (src_w as i64) * (bx.h as i64) >= (src_h as i64) * (bx.w as i64) {
        (bx.w, ((src_h as i64 * bx.w as i64) / src_w as i64).max(1) as i32)
    } else {
        (((src_w as i64 * bx.h as i64) / src_h as i64).max(1) as i32, bx.h)
    };
    Rect { x: bx.x + (bx.w - w) / 2, y: bx.y + (bx.h - h) / 2, w, h }
}

/// How many window rows a card shows, and how many windows the "+N more" row stands for.
pub fn rows_plan(windows: usize) -> (usize, usize) {
    if windows <= MAX_ROWS { (windows, 0) } else { (MAX_ROWS - 1, windows - (MAX_ROWS - 1)) }
}

pub fn row_rect(list: Rect, i: usize, dpi: u32) -> Rect {
    let rh = scaled(ROW_H, dpi);
    Rect { x: list.x, y: list.y + i as i32 * rh, w: list.w, h: rh }
}

/// Index of the card at a point.
pub fn hit_card(cards: &[Rect], x: i32, y: i32) -> Option<usize> {
    cards.iter().position(|c| c.contains(x, y))
}

/// Index of the window row at a point (only the `shown` rows count).
pub fn hit_row(list: Rect, shown: usize, dpi: u32, x: i32, y: i32) -> Option<usize> {
    (0..shown).find(|&i| row_rect(list, i, dpi).contains(x, y))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Left,
    Right,
    Up,
    Down,
    Enter,
    Esc,
    /// 1..=9
    Digit(u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyAction {
    /// Mark another card (index from 0).
    Select(usize),
    /// Switch to this card (index from 0) and close.
    Switch(usize),
    Close,
    Nothing,
}

/// What a key does. `sel` is the marked card, `cols` the number of columns. No key wraps.
pub fn key_action(sel: usize, count: usize, cols: usize, key: Key) -> KeyAction {
    let cols = cols.max(1);
    match key {
        Key::Esc => KeyAction::Close,
        _ if count == 0 => KeyAction::Nothing,
        Key::Left if sel > 0 => KeyAction::Select(sel - 1),
        Key::Right if sel + 1 < count => KeyAction::Select(sel + 1),
        Key::Up if sel >= cols => KeyAction::Select(sel - cols),
        Key::Down if sel + cols < count => KeyAction::Select(sel + cols),
        // The last row can be shorter: Down from a card above a gap goes to the last card.
        Key::Down if sel / cols < (count - 1) / cols => KeyAction::Select(count - 1),
        Key::Enter => KeyAction::Switch(sel.min(count - 1)),
        Key::Digit(n) if n >= 1 && (n as usize) <= count => KeyAction::Switch(n as usize - 1),
        _ => KeyAction::Nothing,
    }
}

/// The workspace number (from 1) of a stable workspace id, or None if the workspace is gone.
/// `ids` are the ids of the workspaces now, in order.
pub fn number_of(ids: &[usize], id: usize) -> Option<usize> {
    ids.iter().position(|&i| i == id).map(|p| p + 1)
}

/// Put an overview number and a value in one message parameter (64-bit).
pub fn pack(seq: u32, val: u32) -> usize {
    (((seq as u64) << 32) | val as u64) as usize
}

/// The reverse of `pack`: (number of the overview, value).
pub fn unpack(wp: usize) -> (u32, u32) {
    ((wp as u64 >> 32) as u32, wp as u64 as u32)
}

/// Shorten a title to at most `max` characters. The end becomes "...". Control characters
/// become spaces.
pub fn shorten(title: &str, max: usize) -> String {
    let clean: String = title.trim().chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    if clean.chars().count() <= max {
        return clean;
    }
    if max <= 3 {
        return clean.chars().take(max).collect();
    }
    let mut s: String = clean.chars().take(max - 3).collect();
    s.push_str("...");
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_overlap(cards: &[Rect]) {
        for (i, a) in cards.iter().enumerate() {
            for b in &cards[i + 1..] {
                let apart = a.right() <= b.x || b.right() <= a.x || a.bottom() <= b.y || b.bottom() <= a.y;
                assert!(apart, "{a:?} overlaps {b:?}");
            }
        }
    }

    #[test]
    fn grid_fits_in_the_area_for_many_counts() {
        for &(w, h, dpi) in &[(1920, 1040, 96u32), (2560, 1400, 144), (800, 600, 96), (3840, 2100, 192)] {
            for count in 1..=12 {
                let g = card_grid(count, w, h, dpi, h as f64 / w as f64);
                assert_eq!(g.cards.len(), count);
                no_overlap(&g.cards);
                for c in &g.cards {
                    assert!(c.x >= 0 && c.y >= 0 && c.right() <= w && c.bottom() <= h, "{c:?} outside {w}x{h} (count {count})");
                }
            }
        }
    }

    #[test]
    fn grid_is_in_model_order_and_centered() {
        let g = card_grid(3, 1920, 1040, 96, 0.5625);
        // Row by row, left to right.
        for i in 1..3 {
            let (a, b) = (g.cards[i - 1], g.cards[i]);
            assert!(b.y > a.y || (b.y == a.y && b.x > a.x));
        }
        // One row of three, centered.
        if g.cols == 3 {
            let left = g.cards[0].x;
            let right = 1920 - g.cards[2].right();
            assert!((left - right).abs() <= 1);
        }
    }

    #[test]
    fn one_card_is_centered_and_capped() {
        let g = card_grid(1, 1920, 1040, 96, 0.5625);
        let c = g.cards[0];
        assert!(c.w <= MAX_CARD_W);
        assert!((c.x - (1920 - c.right())).abs() <= 1);
        assert!((c.y - (1040 - c.bottom())).abs() <= 1);
    }

    #[test]
    fn empty_and_bad_input_do_not_panic() {
        assert!(card_grid(0, 100, 100, 96, 0.5).cards.is_empty());
        let g = card_grid(5, 50, 50, 96, f64::NAN);
        assert_eq!(g.cards.len(), 5);
    }

    #[test]
    fn inner_parts_are_inside_the_card() {
        let g = card_grid(2, 1920, 1040, 96, 0.5625);
        let c = g.cards[0];
        let i = inner(c, 96, 0.5625);
        for r in [i.header, i.thumb, i.list] {
            assert!(r.x >= c.x && r.right() <= c.right() && r.y >= c.y && r.bottom() <= c.bottom(), "{r:?} outside {c:?}");
        }
        assert!(i.header.bottom() <= i.thumb.y && i.thumb.bottom() <= i.list.y);
    }

    #[test]
    fn thumb_keeps_its_ratio_and_stays_in_the_box() {
        let bx = Rect { x: 10, y: 20, w: 200, h: 100 };
        let r = thumb_fit(1920, 1080, bx);
        assert_eq!((r.w, r.h), (177, 100));
        assert!(r.x >= bx.x && r.right() <= bx.right());
        let r = thumb_fit(100, 400, bx);
        assert_eq!((r.w, r.h), (25, 100));
        assert_eq!(thumb_fit(0, 10, bx).w, 0);
    }

    #[test]
    fn rows_plan_limits_the_list() {
        assert_eq!(rows_plan(0), (0, 0));
        assert_eq!(rows_plan(4), (4, 0));
        assert_eq!(rows_plan(5), (3, 2));
        assert_eq!(rows_plan(10), (3, 7));
    }

    #[test]
    fn hit_tests() {
        let cards = [Rect { x: 0, y: 0, w: 10, h: 10 }, Rect { x: 20, y: 0, w: 10, h: 10 }];
        assert_eq!(hit_card(&cards, 5, 5), Some(0));
        assert_eq!(hit_card(&cards, 25, 9), Some(1));
        assert_eq!(hit_card(&cards, 15, 5), None);
        assert_eq!(hit_card(&cards, 10, 5), None); // the right edge is outside
        let list = Rect { x: 0, y: 100, w: 100, h: 104 };
        assert_eq!(hit_row(list, 2, 96, 5, 100), Some(0));
        assert_eq!(hit_row(list, 2, 96, 5, 126), Some(1));
        assert_eq!(hit_row(list, 2, 96, 5, 152), None); // the third row is not shown
    }

    #[test]
    fn keys_move_without_wrap() {
        use Key::*;
        // 5 cards in 3 columns: [0 1 2] [3 4]
        assert_eq!(key_action(0, 5, 3, Left), KeyAction::Nothing);
        assert_eq!(key_action(1, 5, 3, Left), KeyAction::Select(0));
        assert_eq!(key_action(4, 5, 3, Right), KeyAction::Nothing);
        assert_eq!(key_action(1, 5, 3, Right), KeyAction::Select(2));
        assert_eq!(key_action(0, 5, 3, Down), KeyAction::Select(3));
        assert_eq!(key_action(2, 5, 3, Down), KeyAction::Select(4)); // the last row is shorter
        assert_eq!(key_action(4, 5, 3, Down), KeyAction::Nothing);
        assert_eq!(key_action(4, 5, 3, Up), KeyAction::Select(1));
        assert_eq!(key_action(1, 5, 3, Up), KeyAction::Nothing);
    }

    #[test]
    fn enter_digits_and_esc() {
        use Key::*;
        assert_eq!(key_action(2, 5, 3, Enter), KeyAction::Switch(2));
        assert_eq!(key_action(0, 5, 3, Digit(4)), KeyAction::Switch(3));
        assert_eq!(key_action(0, 5, 3, Digit(6)), KeyAction::Nothing);
        assert_eq!(key_action(0, 5, 3, Esc), KeyAction::Close);
        assert_eq!(key_action(0, 0, 1, Enter), KeyAction::Nothing);
        assert_eq!(key_action(0, 0, 1, Esc), KeyAction::Close);
    }

    #[test]
    fn id_to_number_follows_removed_workspaces() {
        // The overview showed ids 5, 7, 9. Workspace 7 was removed: 9 is number 2 now.
        assert_eq!(number_of(&[5, 9], 9), Some(2));
        assert_eq!(number_of(&[5, 9], 5), Some(1));
        assert_eq!(number_of(&[5, 9], 7), None);
        assert_eq!(number_of(&[], 7), None);
    }

    #[test]
    fn pack_round_trips() {
        assert_eq!(unpack(pack(7, 3)), (7, 3));
        assert_eq!(unpack(pack(u32::MAX, u32::MAX)), (u32::MAX, u32::MAX));
        assert_eq!(unpack(pack(0, 1)), (0, 1));
    }

    #[test]
    fn shorten_titles() {
        assert_eq!(shorten("short", 10), "short");
        assert_eq!(shorten("a very long window title", 10), "a very ...");
        assert_eq!(shorten("  pad  ", 10), "pad");
        assert_eq!(shorten("a\nb", 10), "a b");
        assert_eq!(shorten("abcdef", 3), "abc");
        assert_eq!(shorten("äöüäöüäöü", 6).chars().count(), 6);
    }
}
