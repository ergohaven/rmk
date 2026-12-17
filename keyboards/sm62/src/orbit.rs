//! SM62 Orbit screen: a 224-tall starfield in rows 28..=251 plus the arriving
//! and hovering spaceship, ported from `keyboards/ergohaven/sm62/screen_orbit_exact.c`.
//!
//! Ship and flame frames come from `orbit_gen.rs` (generated from `sm30/anim.c`,
//! the same source as the C `anim_00..anim_15` images): each frame is 16 RGB888
//! palette triplets, then x0, y0, width, height (RLE starts at byte 52, as in the
//! C loop), then RLE bytes `(run << 4) | idx` (idx 0 = transparent). The ship is
//! drawn opaque; the flame mixes white over the background with the palette's
//! green channel as the alpha, per-channel like `lv_color_mix`.
//!
//! The display task repaints one stripe at a time (seven `draw` calls per frame),
//! so starfield advance lives in `tick` (called once per render) and `draw` is a
//! pure paint. Pixels are written [MSB, LSB] by `Frame::px`, matching the panel.

use embassy_time::Instant;

use crate::display::Frame;
use crate::orbit_gen::{FLAME_FRAMES, SHIP_FRAMES};

const W: i32 = 240;
const ORBIT_H: i32 = 224;
const Y_TOP: i32 = 28;
const FRAME_MS: u64 = 50;

// Star colors of screen_orbit_exact.c (same palette as macropad/sm62_starfield.c).
const STAR_RGB: [u32; 8] = [
    0xFFFFFF, 0xFF9223, 0xFFF1EB, 0xE9ECFF, 0xBFD3FF, 0xFEF9FF, 0xFF7800, 0xBACFFF,
];
const STAR_COUNT: usize = 20;

/// The 76-entry hover/out/in cycle, verbatim from `screen_orbit_exact.c`
/// (`static const uint8_t table[]`): 9/15 hover x20, then 10, 11, 12, then 13/14
/// x15, then 12, 11, 10. (The phenom port had 58 entries -- half the hover --
/// which this one must not repeat.)
const CYCLE: [u8; 76] = [
    9, 15, 9, 15, 9, 15, 9, 15, 9, 15, 9, 15, 9, 15, 9, 15, 9, 15, 9, 15, 9, 15, 9, 15, 9, 15, 9, 15, 9, 15, 9, 15, 9,
    15, 9, 15, 9, 15, 9, 15, 10, 11, 12, 13, 14, 13, 14, 13, 14, 13, 14, 13, 14, 13, 14, 13, 14, 13, 14, 13, 14, 13,
    14, 13, 14, 13, 14, 13, 14, 13, 14, 13, 14, 12, 11, 10,
];

#[inline]
fn next_random(state: &mut u32) -> u32 {
    *state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
    *state
}

#[inline]
fn rgb565(c: u32) -> u16 {
    let r = ((c >> 16) & 0xFF) >> 3;
    let g = ((c >> 8) & 0xFF) >> 2;
    let b = (c & 0xFF) >> 3;
    ((r << 11) | (g << 5) | b) as u16
}

pub struct OrbitScene {
    sx: [i32; STAR_COUNT],
    sy: [i32; STAR_COUNT],
    sspeed: [u8; STAR_COUNT],
    rand_state: u32,
    start: Instant,
}

impl OrbitScene {
    pub fn new() -> Self {
        let mut s = Self {
            sx: [0; STAR_COUNT],
            sy: [0; STAR_COUNT],
            sspeed: [0; STAR_COUNT],
            rand_state: 1,
            start: Instant::now(),
        };
        for i in 0..STAR_COUNT {
            s.reset_star(i, true);
        }
        s
    }

    fn reset_star(&mut self, i: usize, initial: bool) {
        self.sx[i] = if initial {
            (next_random(&mut self.rand_state) % W as u32) as i32
        } else {
            W - 1
        };
        self.sy[i] = (next_random(&mut self.rand_state) % ORBIT_H as u32) as i32;
        self.sspeed[i] = (next_random(&mut self.rand_state) % 8) as u8 + 3;
    }

    /// Advance the starfield one step (drift left, respawn at the right edge).
    /// Call once per render, never from `draw` (which runs per stripe).
    pub fn tick(&mut self) {
        for i in 0..STAR_COUNT {
            let nx = self.sx[i] - self.sspeed[i] as i32;
            if nx < 0 {
                self.reset_star(i, false);
            } else {
                self.sx[i] = nx;
            }
        }
    }

    /// Ship/flame frame index for the current 50 ms tick, or -1 for a
    /// starfield-only frame: 0..=5 blank (approach), 6..=13 frames 1..=8,
    /// then the CYCLE table repeats. Same logic as `animation_index`/`frame_index`
    /// in screen_orbit_exact.c.
    pub fn frame_index(&self, now: Instant) -> i32 {
        let animation_index = (now.duration_since(self.start).as_millis() / FRAME_MS) as i32;
        if animation_index >= 14 {
            CYCLE[(animation_index - 14) as usize % CYCLE.len()] as i32
        } else if animation_index > 5 {
            animation_index - 5
        } else {
            -1
        }
    }

    /// Paint the starfield and the ship/flame frame for `frame_index`. Pure: no
    /// state advances here.
    pub fn draw(&self, frame: &mut Frame, frame_index: i32) {
        for i in 0..STAR_COUNT {
            let x = self.sx[i];
            let y = self.sy[i];
            let speed = self.sspeed[i];
            let color = rgb565(STAR_RGB[i % 8]);
            if speed >= 7 && x > 0 && x < W - 2 && y > 0 && y < ORBIT_H - 2 {
                for (dx, dy) in [(0, 0), (-1, 0), (1, 0), (0, -1), (0, 1)] {
                    frame.px((x + dx) as u16, (Y_TOP + y + dy) as u16, color);
                }
            } else if speed >= 5 && x < W - 1 && y < ORBIT_H - 1 {
                for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                    frame.px((x + dx) as u16, (Y_TOP + y + dy) as u16, color);
                }
            } else {
                frame.px(x as u16, (Y_TOP + y) as u16, color);
            }
        }

        if frame_index >= 0 {
            let fi = frame_index as usize;
            if fi < SHIP_FRAMES.len() {
                draw_ship(frame, SHIP_FRAMES[fi]);
            }
            if fi < FLAME_FRAMES.len() {
                draw_flame(frame, FLAME_FRAMES[fi]);
            }
        }
    }
}

/// Opaque ship: palette is RGB888 triplets, RLE `(run << 4) | idx`, idx 0 transparent.
fn draw_ship(frame: &mut Frame, f: &[u8]) {
    let mut palette = [0u16; 16];
    for i in 0..16 {
        palette[i] = rgb565(((f[i * 3] as u32) << 16) | ((f[i * 3 + 1] as u32) << 8) | f[i * 3 + 2] as u32);
    }
    let x0 = f[48] as i32;
    let y0 = f[49] as i32;
    let width = f[50] as i32;
    let mut u = 0i32;
    let mut row = y0;
    // f[51] is the height (see the C loop starting at 48 + 4).
    for &packed in &f[52..] {
        let idx = (packed & 0x0F) as usize;
        let mut r = (packed >> 4) as i32;
        while r > 0 {
            if u >= width {
                u -= width;
                row += 1;
            }
            // `draw` runs once per stripe: skip pixels outside this stripe
            // (the RLE walk still passes over them, but no px call is made).
            if idx != 0 && frame.row_in_stripe(Y_TOP + row) {
                frame.px((x0 + u) as u16, (Y_TOP + row) as u16, palette[idx]);
            }
            u += 1;
            r -= 1;
        }
    }
}

/// Flame: mixes white over the current pixel with the palette's green channel as
/// alpha. Per-channel, as `lv_color_mix(white, bg, a)` does (bit-replication, not
/// a 16-bit subtraction -- that borrows across the 5/6/5 fields and turns the
/// flame green/cyan instead of a warm gray).
fn draw_flame(frame: &mut Frame, f: &[u8]) {
    let mut alpha = [0u8; 16];
    for i in 0..16 {
        alpha[i] = f[i * 3 + 1]; // green channel = alpha
    }
    let x0 = f[48] as i32;
    let y0 = f[49] as i32;
    let width = f[50] as i32;
    let mut u = 0i32;
    let mut row = y0;
    for &packed in &f[52..] {
        let idx = (packed & 0x0F) as usize;
        let mut r = (packed >> 4) as i32;
        while r > 0 {
            if u >= width {
                u -= width;
                row += 1;
            }
            // `draw` runs once per stripe: only mix pixels of this stripe.
            if idx != 0 && frame.row_in_stripe(Y_TOP + row) {
                let px = (x0 + u) as u16;
                let py = (Y_TOP + row) as u16;
                if let Some(bg) = frame.get(px, py) {
                    let a = alpha[idx] as i32;
                    // white = (31, 63, 31) is the max, so out stays in [bg, white].
                    let out_r = 31i32 + (((bg >> 11) as i32 & 0x1F) - 31) * a / 255;
                    let out_g = 63i32 + (((bg >> 5) as i32 & 0x3F) - 63) * a / 255;
                    let out_b = 31i32 + ((bg as i32 & 0x1F) - 31) * a / 255;
                    let out = ((out_r << 11) | (out_g << 5) | out_b) as u16;
                    frame.px(px, py, out);
                }
            }
            u += 1;
            r -= 1;
        }
    }
}
