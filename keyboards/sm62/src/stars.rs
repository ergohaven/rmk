// Minimal 240x280 dark starfield, deterministic LCG.

/// Convert an RGB888 literal to RGB565.
pub const fn rgb888(c: u32) -> u16 {
    let r = ((c >> 16) & 0xff) as u16;
    let g = ((c >> 8) & 0xff) as u16;
    let b = (c & 0xff) as u16;
    ((r >> 3) << 11) | ((g >> 2) << 5) | (b >> 3)
}

pub const BG: u16 = rgb888(0x070705);
pub const TEXT: u16 = rgb888(0xFFF8E7);
pub const GOLD: u16 = rgb888(0xF2DB95);
pub const GRAY: u16 = rgb888(0xC1C1C0);
pub const OLIVE: u16 = rgb888(0x837F76);
pub const STRIPE_H: u16 = 40;

pub const STAR_COUNT: usize = 20;

// 8 star colors (RGB888), macropad/sm62_starfield.c.
pub const STAR_COLORS: [u32; 8] = [
    0xFFFFFF, 0xFF9223, 0xFFF1EB, 0xE9ECFF, 0xBFD3FF, 0xFEF9FF, 0xFF7800, 0xBACFFF,
];

#[derive(Clone)]
pub struct Stars {
    pub x: [u16; STAR_COUNT],
    pub y: [u16; STAR_COUNT],
    pub speed: [u8; STAR_COUNT],
    rng: u32,
}

impl Stars {
    pub fn new(seed: u32) -> Self {
        let mut s = Self {
            x: [0; STAR_COUNT],
            y: [0; STAR_COUNT],
            speed: [0; STAR_COUNT],
            rng: if seed != 0 { seed } else { 1 },
        };
        for i in 0..STAR_COUNT {
            s.reset_star(i, true);
        }
        s
    }

    /// Re-init with a screen-specific seed (screen_clock.c / screen_player.c
    /// pass different seeds to sm62_starfield_init).
    pub fn reseed(&mut self, seed: u32) {
        self.rng = if seed != 0 { seed } else { 1 };
        for i in 0..STAR_COUNT {
            self.reset_star(i, true);
        }
    }

    fn reset_star(&mut self, i: usize, initial: bool) {
        self.x[i] = if initial {
            (next_rand(&mut self.rng) % 240) as u16
        } else {
            239
        };
        self.y[i] = (next_rand(&mut self.rng) % 280) as u16;
        self.speed[i] = (next_rand(&mut self.rng) % 8 + 3) as u8;
    }

    /// Advance the starfield one step: drift left, respawn at the right edge
    /// (sm62_starfield_update: `x -= speed`, wrap -> reset).
    pub fn tick(&mut self) {
        for i in 0..STAR_COUNT {
            let nx = self.x[i] as i32 - self.speed[i] as i32;
            if nx < 0 {
                self.reset_star(i, false);
            } else {
                self.x[i] = nx as u16;
            }
        }
    }
}

pub fn next_rand(rng: &mut u32) -> u32 {
    *rng = rng.wrapping_mul(1664525).wrapping_add(1013904223);
    *rng
}
