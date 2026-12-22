//! Layout, animation and painting. Paints straight into the shared-memory buffer.
//!
//! Every color and thumbnail is kept in premultiplied BGRA order, which is Wayland's
//! ARGB8888 (little endian): pixels go into the buffer with no conversion pass.
//!
//! Layout: slanted cards side by side. The focused card is the widest (and a bit
//! taller), with SIDE narrower cards on each side. Card edges come from one
//! piecewise-linear function of the (animated, fractional) scroll position, so while
//! scrolling every edge moves continuously and the outermost card shrinks to nothing.
//! Each card is a window onto the middle of its wallpaper, drawn 1:1 (no resampling).
//!
//! Behind the strip: a full-screen preview of the focused wallpaper. It changes with a
//! short cross-fade; otherwise only the strip's rows are repainted each frame.

use std::{sync::Arc, time::Instant};

use crate::{
    config::{Config, Position},
    library::Entry,
    thumbs::{Pixels, Spec},
};

/// Cards on each side of the focused one.
const SIDE: usize = 3;
/// Side card widths, nearest first, as shares of the room beside the focused card.
const SIDE_SHARE: [f32; SIDE] = [0.40, 0.33, 0.27];
/// Height of the focused card relative to the others.
const FOCUS_H: f32 = 1.1;
/// Intro: cards appear left to right, each over REVEAL seconds, STAGGER apart.
const REVEAL: f32 = 0.26;
const STAGGER: f32 = 0.035;
/// How far left a card starts its intro slide, in pixels.
const SLIDE_IN: f32 = 70.0;
/// Background cross-fade length in seconds.
const FADE: f32 = 0.12;
/// Windows fade out behind the wallpaper over this long at the start.
pub const OPEN_FADE: f32 = 0.25;
/// Closing: cards fold back and the overlay fades away over this long.
const CLOSE: f32 = 0.22;

#[derive(Default, Clone, Copy)]
pub struct Geom {
    pub w: f32,
    pub h: f32,
    /// Height of a side card; the focused one is FOCUS_H times taller.
    pub card_h: f32,
    /// Top edge shift to the right.
    pub slant: f32,
    /// Centre-line x of the card boundaries at 0.5, 1.5 .. SIDE + 0.5 cards from the centre.
    knots: [f32; SIDE + 1],
    pub cy: f32,
    /// Rows the strip can touch: repainted every frame.
    pub band: (i32, i32),
}

pub type Background = Arc<Pixels>;

pub struct Ui {
    pub cfg: Config,
    pub entries: Vec<Entry>,
    /// Premultiplied BGRA pixels, thumb_spec() sized.
    thumbs: Vec<Option<Pixels>>,
    /// 0..1: how focused each card looks.
    amt: Vec<f32>,
    /// 0..1: fade-in of a thumbnail that arrived late.
    appear: Vec<f32>,
    /// Focused wallpaper, and its slot: slots run without end, wallpaper = slot mod n.
    pub focus: usize,
    pub fslot: i64,
    /// Slot under the pointer.
    pub hover: Option<i64>,
    pub current: Option<usize>,
    /// Scroll position in cards; `target` is where it is heading.
    offset: f32,
    target: f32,
    animating: bool,
    last: Instant,
    /// Set at the first painted frame; drives the intro.
    born: Option<Instant>,
    intro_done: bool,
    /// Intro order: the leftmost card on screen at the start.
    intro_first: i64,
    pub g: Geom,
    veil: u32,
    /// Preview behind the strip (None: the desktop itself shows through).
    bg_from: Option<Background>,
    bg_to: Option<Background>,
    /// Cross-fade progress 0..1 from bg_from to bg_to.
    bg_t: f32,
    /// Length of the running cross-fade in seconds.
    bg_dur: f32,
    /// Set when closing starts.
    closing: Option<Instant>,
    /// Bumped whenever the settled background changes.
    pub bg_version: u64,
}

fn ease_out_cubic(t: f32) -> f32 {
    let t = 1.0 - t.clamp(0.0, 1.0);
    1.0 - t * t * t
}

fn bgra_u32(rgb: [u8; 3], a: f32) -> u32 {
    let a = a.clamp(0.0, 1.0);
    let m = |v: u8| (v as f32 * a).round() as u8;
    u32::from_le_bytes([m(rgb[2]), m(rgb[1]), m(rgb[0]), (a * 255.0).round() as u8])
}

/// All four channels times k/256 (premultiplied opacity).
#[inline(always)]
fn scale(p: u32, k: u32) -> u32 {
    const M: u32 = 0x00ff_00ff;
    let rb = ((p & M) * k >> 8) & M;
    let ag = (((p >> 8) & M) * k >> 8) & M;
    rb | (ag << 8)
}

/// Colour channels times k/256, alpha kept (shade towards black).
#[inline(always)]
fn darken(p: u32, k: u32) -> u32 {
    if k >= 256 {
        return p;
    }
    (scale(p, k) & 0x00ff_ffff) | (p & 0xff00_0000)
}

/// Premultiplied src over dst.
#[inline(always)]
fn over(src: u32, dst: u32) -> u32 {
    let inv = 256 - ((src >> 24) + ((src >> 24) >> 7));
    src.wrapping_add(scale(dst, inv))
}

/// Mix two premultiplied pixels, t in 0..=256.
#[inline(always)]
fn mix(a: u32, b: u32, t: u32) -> u32 {
    const M: u32 = 0x00ff_00ff;
    let u = 256 - t;
    let rb = (((a & M) * u + (b & M) * t) >> 8) & M;
    let ag = ((((a >> 8) & M) * u + ((b >> 8) & M) * t) >> 8) & M;
    rb | (ag << 8)
}

impl Ui {
    pub fn new(cfg: Config, entries: Vec<Entry>, current: Option<usize>) -> Ui {
        let n = entries.len();
        let focus = current.unwrap_or(0).min(n.saturating_sub(1));
        let mut amt = vec![0.0; n];
        if n > 0 {
            amt[focus] = 1.0;
        }
        Ui {
            veil: u32::from_le_bytes([0, 0, 0, (cfg.dim * 255.0).round() as u8]),
            cfg,
            entries,
            thumbs: (0..n).map(|_| None).collect(),
            amt,
            appear: vec![0.0; n],
            focus,
            fslot: focus as i64,
            hover: None,
            current,
            offset: focus as f32,
            target: focus as f32,
            animating: false,
            last: Instant::now(),
            born: None,
            intro_done: false,
            intro_first: focus as i64 - SIDE as i64,
            g: Geom::default(),
            bg_from: None,
            bg_to: None,
            bg_t: 1.0,
            bg_dur: FADE,
            closing: None,
            bg_version: 0,
        }
    }

    pub fn resize(&mut self, w: u32, h: u32) {
        let (w, h) = (w as f32, h as f32);
        let card_h = (self.cfg.card_height as f32).min(h * 0.7).round();
        let big_h = card_h * FOCUS_H;
        let slant = (card_h * self.cfg.slant).round();
        let cy = match self.cfg.position {
            Position::Top => h * 0.06 + big_h / 2.0,
            Position::Center => h / 2.0,
            Position::Bottom => h - h * 0.06 - big_h / 2.0 - 24.0,
        }
        .round();
        // Centre-line room between the margins, leaving space for the slant.
        let margin = w * self.cfg.margin;
        let half = ((w - 2.0 * margin - slant * FOCUS_H) / 2.0).max(10.0);
        let focus_half = half * self.cfg.focus_share;
        let mut knots = [focus_half; SIDE + 1];
        for k in 0..SIDE {
            knots[k + 1] = knots[k] + (half - focus_half) * SIDE_SHARE[k];
        }
        let top = (cy - big_h / 2.0 - 4.0).max(0.0) as i32;
        let bot = ((cy + big_h / 2.0 + 26.0) as i32).min(h as i32);
        self.g = Geom { w, h, card_h, slant, knots, cy, band: (top, bot) };
    }

    /// At least as wide as the focused card with its slant, so no card shows an empty edge.
    pub fn thumb_spec(&self) -> Spec {
        let h = (self.g.card_h * FOCUS_H).round();
        let need = 2.0 * self.g.knots[0] + self.g.slant * FOCUS_H + 4.0;
        let w = (h * self.g.w / self.g.h).max(need).ceil();
        Spec { w: w as u32, h: h as u32 }
    }

    /// Centre-line x of the boundary `u` cards away from the scroll position.
    fn edge(&self, u: f32) -> f32 {
        let k = &self.g.knots;
        let a = u.abs();
        let x = if a <= 0.5 {
            k[0] * a / 0.5
        } else {
            let p = a - 0.5;
            let i = (p.floor() as usize).min(SIDE);
            if i >= SIDE {
                k[SIDE]
            } else {
                k[i] + (k[i + 1] - k[i]) * (p - i as f32)
            }
        };
        self.g.w / 2.0 + x.copysign(u)
    }

    /// Wallpaper shown in a slot.
    pub fn entry(&self, slot: i64) -> usize {
        slot.rem_euclid(self.entries.len().max(1) as i64) as usize
    }

    /// Centre-line span of the card in slot i.
    fn span(&self, i: i64) -> (f32, f32) {
        let d = i as f32 - self.offset;
        let gap = self.cfg.gap as f32 / 2.0;
        (self.edge(d - 0.5) + gap, self.edge(d + 0.5) - gap)
    }

    /// Cards that can be on screen now.
    /// Slots that can be on screen now.
    pub fn visible(&self) -> std::ops::Range<i64> {
        if self.entries.is_empty() {
            return 0..0;
        }
        let reach = SIDE as f32 + 1.0;
        (self.offset - reach).ceil() as i64..(self.offset + reach).floor() as i64 + 1
    }

    pub fn on_screen(&self, i: usize) -> bool {
        self.visible().any(|s| self.entry(s) == i)
    }

    pub fn set_thumb(&mut self, i: usize, pm: Pixels) {
        if pm.len() * 4 != self.thumb_spec().bytes() {
            return;
        }
        // Off-screen cards need no fade-in, and no frames for one.
        self.appear[i] = if self.on_screen(i) { 0.0 } else { 1.0 };
        self.thumbs[i] = Some(pm);
    }

    /// No fade-in for this thumbnail (it is there from the first frame).
    pub fn show_now(&mut self, i: usize) {
        self.appear[i] = 1.0;
    }

    pub fn has_thumb(&self, i: usize) -> bool {
        self.thumbs[i].is_some()
    }

    /// Start a cross-fade to a new background (None: show the desktop).
    pub fn set_background(&mut self, bg: Option<Background>) {
        let same = match (&self.bg_to, &bg) {
            (None, None) => true,
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            _ => false,
        };
        if same {
            return;
        }
        // Mid-fade, start from what is on screen's target: close enough and cheap.
        self.bg_from = self.bg_to.take();
        self.bg_to = bg;
        self.bg_t = 0.0;
        self.bg_dur = FADE;
        self.bg_version += 1;
    }

    /// Cross-fade to a background over `dur` seconds.
    pub fn set_background_over(&mut self, bg: Option<Background>, dur: f32) {
        self.set_background(bg);
        self.bg_dur = dur;
    }

    /// Start closing: fold the cards, fade the overlay out.
    pub fn close(&mut self) {
        if self.closing.is_none() {
            self.closing = Some(Instant::now());
            self.set_background_over(None, CLOSE);
        }
    }

    pub fn is_closing(&self) -> bool {
        self.closing.is_some()
    }

    /// True once the closing animation has finished.
    pub fn closed(&self) -> bool {
        self.closing.is_some_and(|t| t.elapsed().as_secs_f32() >= CLOSE)
    }

    /// Keyboard and wheel: move the focus, the strip follows.
    pub fn move_by(&mut self, d: isize) {
        let n = self.entries.len();
        if n == 0 {
            return;
        }
        self.fslot += d as i64;
        self.focus = self.entry(self.fslot);
        self.target = self.fslot as f32;
    }

    /// Touchpad: the strip follows the fingers; `stop` settles it on a card.
    pub fn slide(&mut self, dx: f32, stop: bool) {
        if self.entries.is_empty() {
            return;
        }
        if dx != 0.0 {
            self.target += dx / self.g.knots[0].max(1.0);
            self.offset = self.target;
            self.fslot = self.target.round() as i64;
            self.focus = self.entry(self.fslot);
        }
        if stop {
            self.target = self.fslot as f32;
        }
    }

    /// Pointer: outline the card under it. True if that changed.
    pub fn set_hover(&mut self, x: f32, y: f32) -> bool {
        let h = self.hit(x, y);
        let changed = h != self.hover;
        self.hover = h;
        changed
    }

    fn height(&self, i: i64) -> f32 {
        self.g.card_h * (1.0 + (FOCUS_H - 1.0) * self.amt[self.entry(i)])
    }

    pub fn hit(&self, x: f32, y: f32) -> Option<i64> {
        let g = &self.g;
        self.visible().find(|&i| {
            let h = self.height(i);
            if (y - g.cy).abs() > h / 2.0 {
                return false;
            }
            // Slide the point along the slant onto the centre line.
            let xm = x + g.slant * (y - g.cy) / g.card_h;
            let (l, r) = self.span(i);
            r - l > 1.0 && xm >= l && xm < r
        })
    }

    pub fn center_of(&self, i: i64) -> (f32, f32) {
        let (l, r) = self.span(i);
        ((l + r) / 2.0, self.g.cy)
    }

    /// Advance animations; true while anything still moves.
    pub fn tick(&mut self) -> bool {
        let now = Instant::now();
        let dt = if self.animating {
            now.duration_since(self.last).as_secs_f32().clamp(0.001, 0.05)
        } else {
            1.0 / 60.0
        };
        self.last = now;
        let ease = |rate: f32| 1.0 - (-rate * dt).exp();
        let (e_off, e_focus, e_fade) = (ease(18.0), ease(20.0), ease(14.0));
        let mut busy = false;

        let d = self.target - self.offset;
        if d.abs() < 0.0015 {
            self.offset = self.target;
        } else {
            self.offset += d * e_off;
            busy = true;
        }
        let step = |v: &mut f32, goal: f32, e: f32, busy: &mut bool| {
            let d = goal - *v;
            if d.abs() < 0.003 {
                *v = goal;
            } else {
                *v += d * e;
                *busy = true;
            }
        };
        for i in 0..self.entries.len() {
            let goal = if i == self.focus { 1.0 } else { 0.0 };
            step(&mut self.amt[i], goal, e_focus, &mut busy);
            if self.thumbs[i].is_some() {
                step(&mut self.appear[i], 1.0, e_fade, &mut busy);
            }
        }
        if self.bg_t < 1.0 {
            self.bg_t = (self.bg_t + dt / self.bg_dur).min(1.0);
            if self.bg_t >= 1.0 {
                self.bg_from = None;
            }
            busy = true;
        }
        if !self.intro_done {
            let born = *self.born.get_or_insert(now);
            let count = (2 * SIDE + 1) as f32;
            if now.duration_since(born).as_secs_f32() > REVEAL + STAGGER * count {
                self.intro_done = true;
            } else {
                busy = true;
            }
        }
        busy |= self.closing.is_some();
        self.animating = busy;
        busy
    }

    /// Intro progress of card i, 0..1: left to right.
    fn reveal(&self, i: i64) -> f32 {
        if self.intro_done {
            return 1.0;
        }
        let t = self.born.map_or(0.0, |b| b.elapsed().as_secs_f32());
        let delay = STAGGER * (i - self.intro_first).max(0) as f32;
        ease_out_cubic((t - delay) / REVEAL)
    }

    /// Damage rectangle of a normal frame: the strip's rows.
    pub fn band_rect(&self) -> (i32, i32, i32, i32) {
        let (a, b) = self.g.band;
        (0, a, self.g.w as i32, b - a)
    }

    /// Paint a frame. With `full` (a buffer that is new or behind) the whole screen is
    /// painted, else only the strip rows. Returns true if the whole screen changed.
    ///
    /// Rows are painted one at a time, background and cards together: the background is
    /// only written where no card replaces it, so each strip pixel is written about once.
    pub fn paint(&self, canvas: &mut [u8], full: bool) -> bool {
        let (w, h) = (self.g.w as usize, self.g.h as usize);
        let fading = self.bg_t < 1.0;
        // The mmap is page aligned, so this is the whole buffer as pixels.
        let (pre, px, _) = unsafe { canvas.align_to_mut::<u32>() };
        debug_assert!(pre.is_empty());
        let px = &mut px[..w * h];
        let (r0, r1) = if full || fading {
            (0, h)
        } else {
            let (a, b) = self.g.band;
            (a.max(0) as usize, (b as usize).min(h))
        };
        let bg = if fading {
            let t = (ease_out_cubic(self.bg_t) * 256.0) as u32;
            match (&self.bg_from, &self.bg_to) {
                (Some(a), Some(b)) => Bg::Mix(a, b, t),
                (Some(a), None) => Bg::ToVeil(a, self.veil, t),
                (None, Some(b)) => Bg::FromVeil(self.veil, b, t),
                (None, None) => Bg::Solid(self.veil),
            }
        } else {
            match &self.bg_to {
                Some(b) => Bg::Image(b),
                None => Bg::Solid(self.veil),
            }
        };

        // Focused card last, so its extra height is never covered.
        let mut order = [0i64; 2 * SIDE + 5];
        let mut n = 0;
        for i in self.visible().take(order.len()) {
            order[n] = i;
            n += 1;
        }
        let order = &mut order[..n];
        order.sort_by(|a, b| self.amt[self.entry(*a)].total_cmp(&self.amt[self.entry(*b)]));
        let spec = self.thumb_spec();
        let mut cards: [Option<CardDraw>; 2 * SIDE + 5] = Default::default();
        let mut nc = 0;
        let (mut ctop, mut cbot) = (i32::MAX, i32::MIN);
        for &slot in order.iter() {
            if let Some(c) = self.card_draw(slot, spec, h) {
                ctop = ctop.min(c.top);
                cbot = cbot.max(c.bot);
                cards[nc] = Some(c);
                nc += 1;
            }
        }
        let cards = &cards[..nc];
        // Outlines go over every card, in the same order.
        let mut outlines: [Option<Outline>; 2 * SIDE + 5] = Default::default();
        let mut no = 0;
        for &slot in order.iter() {
            if let Some(o) = self.outline(slot) {
                let (a, b) = o.rows();
                ctop = ctop.min(a);
                cbot = cbot.max(b);
                outlines[no] = Some(o);
                no += 1;
            }
        }
        let outlines = &outlines[..no];

        for y in r0..r1 {
            let row = &mut px[y * w..(y + 1) * w];
            let off = y * w;
            if (y as i32) < ctop || (y as i32) >= cbot {
                bg.run(row, off);
                continue;
            }
            // Where each card meets this row, and the runs that replace the background.
            let mut spans: [Option<RowSpan>; 2 * SIDE + 5] = Default::default();
            let mut holes = [(0usize, 0usize); 2 * SIDE + 5];
            let mut nh = 0;
            for (k, c) in cards.iter().enumerate() {
                let Some(c) = c else { continue };
                if let Some(sp) = c.row(y as i32, w as i32, spec) {
                    if let Some(run) = sp.opaque {
                        holes[nh] = run;
                        nh += 1;
                    }
                    spans[k] = Some(sp);
                }
            }
            let holes = &mut holes[..nh];
            holes.sort_unstable_by_key(|r| r.0);
            let mut x = 0;
            for &(a, b) in holes.iter() {
                if a > x {
                    bg.run(&mut row[x..a], off + x);
                }
                x = x.max(b);
            }
            if x < w {
                bg.run(&mut row[x..], off + x);
            }
            for (c, sp) in cards.iter().zip(&spans) {
                if let (Some(c), Some(sp)) = (c, sp) {
                    c.draw_row(row, sp, spec);
                }
            }
            for o in outlines.iter().flatten() {
                o.row(row, y as i32);
            }
        }
        for &slot in order.iter() {
            self.paint_dot(px, w, h, slot);
        }
        full || fading
    }

    pub fn fading(&self) -> bool {
        self.bg_t < 1.0
    }

    /// Where card i is drawn now: centre-line span, height, slant, intro progress.
    fn placed(&self, i: i64) -> Option<(f32, f32, f32, f32, f32)> {
        let mut rv = self.reveal(i);
        if let Some(t) = self.closing {
            rv *= 1.0 - ease_out_cubic(t.elapsed().as_secs_f32() / CLOSE);
        }
        if rv <= 0.002 {
            return None;
        }
        let (l, r) = self.span(i);
        if r - l < 1.0 {
            return None;
        }
        // Intro: unfold from the centre line while sliding in from the left.
        let dx = -SLIDE_IN * (1.0 - rv);
        let ch = self.height(i) * rv;
        let s = self.g.slant * ch / self.g.card_h;
        Some((l + dx, r + dx, ch, s, rv))
    }

    /// The card's picture, shade and fade for this frame; drawn row by row in paint().
    fn card_draw(&self, slot: i64, spec: Spec, h: usize) -> Option<CardDraw<'_>> {
        let (l, r, ch, s, rv) = self.placed(slot)?;
        let i = self.entry(slot);
        let g = &self.g;
        let a = self.amt[i];
        let ap = self.appear[i];
        let top = (g.cy - ch / 2.0).round().max(0.0) as i32;
        let bot = ((g.cy + ch / 2.0).round() as i32).min(h as i32);
        if bot <= top {
            return None;
        }
        let (tw, th) = (spec.w as i32, spec.h as i32);
        Some(CardDraw {
            l,
            r,
            ch,
            s,
            top_f: g.cy - ch / 2.0,
            top,
            bot,
            thumb: self.thumbs[i].as_deref().filter(|_| ap > 0.0),
            shade: (((1.0 - 0.30 * (1.0 - a)) * 256.0) as u32).min(256),
            alpha: ((ap * rv) * 256.0) as u32,
            ph: bgra_u32(self.cfg.fg, 0.12 * rv * (1.0 - ap)),
            tx: ((l + r) / 2.0 - tw as f32 / 2.0).round() as i32,
            ty: (g.cy - th as f32 / 2.0).round() as i32,
        })
    }

    /// Outline of the focused or hovered card.
    fn outline(&self, slot: i64) -> Option<Outline> {
        let (l, r, ch, s, rv) = self.placed(slot)?;
        let a = self.amt[self.entry(slot)];
        let hover = if self.hover == Some(slot) { 0.6 } else { 0.0 };
        let outline = a.max(hover);
        if outline <= 0.004 {
            return None;
        }
        let color = if a >= hover { self.cfg.accent } else { self.cfg.fg };
        Outline::new((l, r, self.g.cy, ch, s), 2.0 + a, bgra_u32(color, outline * rv))
    }

    /// The dot under the current wallpaper's card.
    fn paint_dot(&self, px: &mut [u32], w: usize, h: usize, slot: i64) {
        let Some((l, r, ch, s, rv)) = self.placed(slot) else { return };
        if self.current == Some(self.entry(slot)) {
            let x = (l + r) / 2.0 - s / 2.0;
            let y = self.g.cy + ch / 2.0 + 14.0;
            fill_circle(px, w, h, x, y, 3.0, bgra_u32(self.cfg.accent, rv));
        }
    }
}

/// Where the background comes from this frame.
enum Bg<'a> {
    Solid(u32),
    Image(&'a [u32]),
    Mix(&'a [u32], &'a [u32], u32),
    ToVeil(&'a [u32], u32, u32),
    FromVeil(u32, &'a [u32], u32),
}

impl Bg<'_> {
    /// Background pixels for `dst`, which starts at pixel `off` of the screen.
    #[inline]
    fn run(&self, dst: &mut [u32], off: usize) {
        let n = dst.len();
        match *self {
            Bg::Solid(c) => dst.fill(c),
            Bg::Image(b) => dst.copy_from_slice(&b[off..off + n]),
            Bg::Mix(a, b, t) => {
                for ((o, a), b) in dst.iter_mut().zip(&a[off..off + n]).zip(&b[off..off + n]) {
                    *o = mix(*a, *b, t);
                }
            }
            // No veil (dim = 0): mixing with nothing is plain scaling.
            Bg::ToVeil(a, 0, t) => {
                for (o, a) in dst.iter_mut().zip(&a[off..off + n]) {
                    *o = scale(*a, 256 - t);
                }
            }
            Bg::FromVeil(0, b, t) => {
                for (o, b) in dst.iter_mut().zip(&b[off..off + n]) {
                    *o = scale(*b, t);
                }
            }
            Bg::ToVeil(a, v, t) => {
                for (o, a) in dst.iter_mut().zip(&a[off..off + n]) {
                    *o = mix(*a, v, t);
                }
            }
            Bg::FromVeil(v, b, t) => {
                for (o, b) in dst.iter_mut().zip(&b[off..off + n]) {
                    *o = mix(v, *b, t);
                }
            }
        }
    }
}

/// One card's constants for a frame.
struct CardDraw<'a> {
    /// Centre-line span, height and slant (as placed()).
    l: f32,
    r: f32,
    ch: f32,
    s: f32,
    top_f: f32,
    /// Rows it covers.
    top: i32,
    bot: i32,
    thumb: Option<&'a [u32]>,
    /// Darkening of side cards and opacity, both out of 256.
    shade: u32,
    alpha: u32,
    /// Placeholder tint while the thumbnail fades in.
    ph: u32,
    /// Thumbnail origin on screen.
    tx: i32,
    ty: i32,
}

/// A card on one row: pixels [x0, x1), fully covered [c0, c1), thumbnail row `sy`.
struct RowSpan {
    x0: i32,
    x1: i32,
    c0: i32,
    c1: i32,
    xl: f32,
    xr: f32,
    sy: i32,
    /// Screen run the card replaces outright (no blending with what is below).
    opaque: Option<(usize, usize)>,
}

impl CardDraw<'_> {
    fn row(&self, y: i32, w: i32, spec: Spec) -> Option<RowSpan> {
        if y < self.top || y >= self.bot {
            return None;
        }
        let t = ((y as f32 + 0.5) - self.top_f) / self.ch;
        let shift = self.s * (0.5 - t);
        let (xl, xr) = (self.l + shift, self.r + shift);
        let x0 = (xl.floor() as i32).max(0);
        let x1 = (xr.ceil() as i32).min(w);
        if x1 <= x0 {
            return None;
        }
        // Fully covered middle [c0, c1); the edge pixels get their coverage.
        let c0 = (xl.ceil() as i32).clamp(x0, x1);
        let c1 = (xr.floor() as i32).clamp(c0, x1);
        let (tw, th) = (spec.w as i32, spec.h as i32);
        let sy = y - self.ty;
        let has_src = self.thumb.is_some() && sy >= 0 && sy < th;
        let opaque = (has_src && self.ph >> 24 == 0 && self.alpha >= 256)
            .then(|| (c0.max(self.tx), c1.min(self.tx + tw)))
            .filter(|(a, b)| b > a)
            .map(|(a, b)| (a as usize, b as usize));
        // Thumbnail rows are far apart in memory: fetch a few rows ahead.
        #[cfg(target_arch = "x86_64")]
        if let Some(t) = self.thumb {
            use std::arch::x86_64::{_mm_prefetch, _MM_HINT_T0};
            let py = sy + 3;
            if py >= 0 && py < th {
                let a = (x0 - self.tx).clamp(0, tw) as usize;
                let b = (x1 - self.tx).clamp(0, tw) as usize;
                let rowp = &t[(py * tw) as usize..((py + 1) * tw) as usize];
                let mut o = a;
                while o < b {
                    // SAFETY: prefetching never faults; the address is inside the row anyway.
                    unsafe { _mm_prefetch(rowp.as_ptr().add(o).cast::<i8>(), _MM_HINT_T0) };
                    o += 16;
                }
                if b > a {
                    unsafe { _mm_prefetch(rowp.as_ptr().add(b - 1).cast::<i8>(), _MM_HINT_T0) };
                }
            }
        }
        Some(RowSpan { x0, x1, c0, c1, xl, xr, sy: if has_src { sy } else { -1 }, opaque })
    }

    /// One row of the card: a run of thumbnail pixels, only the slanted edge pixels blend.
    #[inline]
    fn draw_row(&self, row: &mut [u32], sp: &RowSpan, spec: Spec) {
        let tw = spec.w as i32;
        let (shade, alpha, ph, tx) = (self.shade, self.alpha, self.ph, self.tx);
        let src = self
            .thumb
            .filter(|_| sp.sy >= 0)
            .map(|t| &t[(sp.sy * tw) as usize..((sp.sy + 1) * tw) as usize]);
        let (xl, xr) = (sp.xl, sp.xr);
        let edge_cov = |x: i32| {
            let c = ((x as f32 + 1.0).min(xr) - (x as f32).max(xl)).clamp(0.0, 1.0);
            (c * 256.0) as u32
        };
        let put = |x: i32, cov: u32, row: &mut [u32]| {
            let d = &mut row[x as usize];
            if ph >> 24 != 0 {
                *d = over(scale(ph, cov), *d);
            }
            if let Some(src) = src {
                let sx = x - tx;
                if (0..tw).contains(&sx) {
                    let k = (alpha * cov) >> 8;
                    *d = over(scale(darken(src[sx as usize], shade), k), *d);
                }
            }
        };
        let (x0, x1, c0, c1) = (sp.x0, sp.x1, sp.c0, sp.c1);
        for x in (x0..c0).chain(c1..x1) {
            put(x, edge_cov(x), row);
        }
        if c1 <= c0 {
            return;
        }
        match src {
            Some(src) if ph >> 24 == 0 => {
                // Clip the run to the thumbnail.
                let a0 = c0.max(tx);
                let a1 = c1.min(tx + tw);
                if a1 <= a0 {
                    return;
                }
                let dst = &mut row[a0 as usize..a1 as usize];
                let sp = &src[(a0 - tx) as usize..(a1 - tx) as usize];
                if alpha >= 256 && shade >= 256 {
                    dst.copy_from_slice(sp); // thumbnails are opaque wallpapers
                } else if alpha >= 256 {
                    for (d, s) in dst.iter_mut().zip(sp) {
                        *d = darken(*s, shade);
                    }
                } else {
                    for (d, s) in dst.iter_mut().zip(sp) {
                        *d = over(scale(darken(*s, shade), alpha), *d);
                    }
                }
            }
            _ => {
                for x in c0..c1 {
                    put(x, 256, row);
                }
            }
        }
    }
}

/// Length of [a0, a1) inside [b0, b1).
#[inline(always)]
fn overlap(a0: f32, a1: f32, b0: f32, b1: f32) -> f32 {
    (a1.min(b1) - a0.max(b0)).max(0.0)
}

/// A card outline of some width, centred on its edges, with mitred corners: the ring
/// between the card grown and shrunk by half the width. Painted a row at a time with
/// per-pixel area coverage.
struct Outline {
    color: u32,
    cy: f32,
    slope: f32,
    /// Outer and inner parallelograms: top, bottom, and left/right x at the centre line.
    outer: (f32, f32, f32, f32),
    inner: Option<(f32, f32, f32, f32)>,
}

impl Outline {
    /// `q` is (l, r, cy, h, slant) as in placed().
    fn new(q: (f32, f32, f32, f32, f32), width: f32, color: u32) -> Option<Outline> {
        let (l, r, cy, ch, s) = q;
        if ch <= 0.0 {
            return None;
        }
        let hw = width / 2.0;
        let slope = s / ch;
        // A perpendicular shift of the slanted edges by hw moves them this far sideways.
        let dx = hw * (1.0 + slope * slope).sqrt();
        let outer = (cy - ch / 2.0 - hw, cy + ch / 2.0 + hw, l - dx, r + dx);
        let inner = (cy - ch / 2.0 + hw, cy + ch / 2.0 - hw, l + dx, r - dx);
        let inner = (inner.1 > inner.0 && inner.3 > inner.2).then_some(inner);
        Some(Outline { color, cy, slope, outer, inner })
    }

    /// Rows it touches.
    fn rows(&self) -> (i32, i32) {
        (self.outer.0.floor() as i32, self.outer.1.ceil() as i32)
    }

    fn row(&self, row: &mut [u32], y: i32) {
        let (ot, ob, ol, or) = self.outer;
        let yf = y as f32;
        let fo = overlap(yf, yf + 1.0, ot, ob).min(1.0);
        if fo <= 0.0 {
            return;
        }
        let (fi, il, ir) = match self.inner {
            Some((it, ib, il, ir)) => (overlap(yf, yf + 1.0, it, ib).min(1.0), il, ir),
            None => (0.0, 0.0, 0.0),
        };
        let sh = self.slope * (self.cy - (yf + 0.5));
        let (oxl, oxr, ixl, ixr) = (ol + sh, or + sh, il + sh, ir + sh);
        let color = self.color;
        let w = row.len() as f32;
        let at = |v: f32| v.clamp(0.0, w) as usize;
        let hcov = |x: f32, a: f32, b: f32| overlap(x, x + 1.0, a, b).min(1.0);
        // Pixels an edge crosses: exact coverage each.
        let mut edge = |a: f32, b: f32| {
            for x in at(a.floor())..at(b.ceil()) {
                let xf = x as f32;
                let c = fo * hcov(xf, oxl, oxr) - fi * hcov(xf, ixl, ixr);
                let k = (c * 256.0 + 0.5) as u32;
                if k > 0 {
                    row[x] = over(scale(color, k.min(256)), row[x]);
                }
            }
        };
        if fi > 0.0 && ixr - ixl >= 2.0 {
            edge(oxl, oxl);
            edge(ixl, ixl);
            edge(ixr, ixr);
            edge(oxr, oxr);
        } else if fi > 0.0 {
            edge(oxl, oxr); // a sliver of a card: every pixel
            return;
        } else {
            edge(oxl, oxl);
            edge(oxr, oxr);
        }
        // Between the edges coverage is constant: fo outside the inner card, fo - fi inside.
        let mut fill = |a: f32, b: f32, c: f32| {
            let k = (c * 256.0 + 0.5) as u32;
            let (a, b) = (at(a.ceil()), at(b.floor()));
            if k > 0 && b > a {
                let src = scale(color, k.min(256));
                for d in &mut row[a..b] {
                    *d = over(src, *d);
                }
            }
        };
        if fi > 0.0 {
            fill(oxl, ixl, fo);
            fill(ixl, ixr, fo - fi);
            fill(ixr, oxr, fo);
        } else {
            fill(oxl, oxr, fo);
        }
    }
}

/// Anti-aliased disc, 4×4 samples per pixel.
fn fill_circle(px: &mut [u32], w: usize, h: usize, cx: f32, cy: f32, rad: f32, color: u32) {
    let y0 = (cy - rad).floor().max(0.0) as usize;
    let y1 = ((cy + rad).ceil().min(h as f32)).max(0.0) as usize;
    let x0 = (cx - rad).floor().max(0.0) as usize;
    let x1 = ((cx + rad).ceil().min(w as f32)).max(0.0) as usize;
    for y in y0..y1 {
        for x in x0..x1 {
            let mut n = 0;
            for j in 0..4 {
                for i in 0..4 {
                    let sx = x as f32 + (i as f32 + 0.5) / 4.0 - cx;
                    let sy = y as f32 + (j as f32 + 0.5) / 4.0 - cy;
                    n += (sx * sx + sy * sy <= rad * rad) as u32;
                }
            }
            if n > 0 {
                let d = &mut px[y * w + x];
                *d = over(scale(color, n * 16), *d);
            }
        }
    }
}
