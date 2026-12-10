// Minimal ST7789 (240x280) driver for SM62 — async DMA TX, portrait.

use embassy_rp::gpio::Output;
use embassy_rp::spi::Spi;
use embassy_time::Timer;

pub const WIDTH: u16 = 240;
pub const HEIGHT: u16 = 280;
pub const STRIPE_H: usize = 40;
const STRIPE_BYTES: usize = WIDTH as usize * STRIPE_H * 2;
const STRIPES: usize = 7; // 280 / 40 = 7

// Background pixels painted per uninterrupted chunk. The executor is
// cooperative: while `show` runs, the split rx/forwarder tasks only get CPU
// between display chunks. The central's UART rx ring holds one split message
// (~23 ms at 115200 baud), so every block must stay far below that.
const BG_FILL_CHUNK_PX: usize = 2048;

#[allow(static_mut_refs)]
static mut STRIPE_DATA: [u8; STRIPE_BYTES] = [0u8; STRIPE_BYTES];

pub struct Display {
    spi: Spi<'static, embassy_rp::peripherals::SPI0, embassy_rp::spi::Async>,
    cs: Output<'static>,
    dc: Output<'static>,
    rst: Output<'static>,
    bl: Output<'static>,
}

impl Display {
    pub fn new(
        spi: Spi<'static, embassy_rp::peripherals::SPI0, embassy_rp::spi::Async>,
        cs: Output<'static>,
        dc: Output<'static>,
        rst: Output<'static>,
        bl: Output<'static>,
    ) -> Self {
        Self { spi, cs, dc, rst, bl }
    }

    pub fn toggle_bl(&mut self) {
        self.bl.toggle();
    }

    async fn cmd(&mut self, data: u8) {
        self.cs.set_low();
        self.dc.set_low();
        self.spi.blocking_write(&[data]).unwrap();
        self.cs.set_high();
    }

    async fn data_sync(&mut self, data: &[u8]) {
        self.cs.set_low();
        self.dc.set_high();
        // Async DMA write: blocking_write busy-waits the core and starves the
        // matrix scan (dropped keys); .await yields and lets DMA run.
        self.spi.write(data).await.unwrap();
        self.cs.set_high();
    }

    async fn delay(ms: u64) {
        Timer::after_millis(ms).await;
    }

    pub async fn init(&mut self) {
        self.rst.set_low();
        Self::delay(120).await;
        self.rst.set_high();
        Self::delay(120).await;
        self.cmd(0x01).await; // SWRESET
        Self::delay(150).await;
        self.cmd(0x11).await; // SLPOUT
        Self::delay(120).await;
        self.cmd(0x3A).await;
        self.data_sync(&[0x55]).await; // COLMOD RGB565
        self.cmd(0x21).await; // INVERT_ON
        self.cmd(0x13).await; // NORMAL_ON
        self.cmd(0x36).await;
        self.data_sync(&[0x00]).await; // MADCTL
        self.cmd(0x29).await; // DISPON
        Self::delay(50).await;
        self.bl.set_high();
    }

    /// Draw the whole screen; `draw` is called once per stripe.
    ///
    /// Every CPU-bound part (the background fill, one stripe's raster) is
    /// split into chunks with a cooperative yield between them, so the split
    /// rx/forwarder tasks keep the executor and the split link never starves.
    pub async fn show(&mut self, bg: u16, mut draw: impl FnMut(&mut Frame)) {
        let bg_msb = (bg >> 8) as u8;
        let bg_lsb = bg as u8;
        for stripe in 0..STRIPES {
            // Yield before each stripe's work: even a stripe whose DMA tail
            // finished synchronously must hand the executor a turn.
            embassy_futures::yield_now().await;
            let start = stripe * STRIPE_H;
            let rows = core::cmp::min(STRIPE_H, HEIGHT as usize - start);
            let len = rows * WIDTH as usize * 2;
            // fetch mutable stripe buffer; single-task makes this safe
            let buf: &mut [u8] = unsafe { &mut STRIPE_DATA[..len] };
            // Paint the background in yielded chunks: a full stripe is 9600
            // px, too much for one uninterrupted block.
            let mut off = 0;
            while off < len {
                let end = core::cmp::min(off + BG_FILL_CHUNK_PX * 2, len);
                let mut i = off;
                while i < end {
                    buf[i] = bg_msb;
                    buf[i + 1] = bg_lsb;
                    i += 2;
                }
                off = end;
                if off < len {
                    embassy_futures::yield_now().await;
                }
            }
            let mut frame = Frame {
                buf,
                y_origin: start as u16,
                w: WIDTH,
            };
            draw(&mut frame);

            let yx = start as u16 + 20;
            let yx_end = (start + rows - 1) as u16 + 20;
            self.cmd(0x2A).await;
            self.data_sync(&[0x00, 0x00, ((WIDTH - 1) >> 8) as u8, (WIDTH - 1 & 0xff) as u8])
                .await;
            self.cmd(0x2B).await;
            self.data_sync(&[(yx >> 8) as u8, yx as u8, (yx_end >> 8) as u8, yx_end as u8])
                .await;
            self.cmd(0x2C).await; // RAMWR
            self.data_sync(buf).await;
        }
    }
}

pub struct Frame<'a> {
    buf: &'a mut [u8],
    y_origin: u16,
    w: u16,
}

impl<'a> Frame<'a> {
    /// Rows this stripe holds.
    fn rows(&self) -> usize {
        self.buf.len() / self.w as usize / 2
    }

    /// Intersection of [y, y + h) with this stripe's rows, or None when the
    /// range misses the stripe. `draw` runs once per stripe, so screens skip
    /// out-of-stripe rows instead of rasterizing them into per-pixel bounds
    /// checks that always reject: that keeps each stripe's CPU block small.
    pub fn clip_rows(&self, y: i32, h: i32) -> Option<(i32, i32)> {
        let top = self.y_origin as i32;
        let y0 = y.max(top);
        let y1 = (y + h).min(top + self.rows() as i32);
        (y0 < y1).then_some((y0, y1))
    }

    /// True when absolute row `y` falls inside this stripe's rows.
    pub fn row_in_stripe(&self, y: i32) -> bool {
        let top = self.y_origin as i32;
        y >= top && y < top + self.rows() as i32
    }

    /// Read one [MSB, LSB] pixel; None outside this stripe or the panel.
    pub fn get(&self, x: u16, y: u16) -> Option<u16> {
        if x >= self.w || y < self.y_origin {
            return None;
        }
        let rows = self.rows();
        if y >= self.y_origin + rows as u16 {
            return None;
        }
        let i = ((y - self.y_origin) as usize * self.w as usize + x as usize) * 2;
        Some(u16::from_be_bytes([self.buf[i], self.buf[i + 1]]))
    }

    pub fn px(&mut self, x: u16, y: u16, color: u16) {
        if x >= self.w || y < self.y_origin {
            return;
        }
        let rows = self.rows();
        if y >= self.y_origin + rows as u16 {
            return;
        }
        let i = ((y - self.y_origin) as usize * self.w as usize + x as usize) * 2;
        self.buf[i] = (color >> 8) as u8;
        self.buf[i + 1] = color as u8;
    }

    pub fn fill_rect(&mut self, x: u16, y: u16, w: u16, h: u16, color: u16) {
        // Rows outside this stripe are skipped outright; the stripe range is
        // inside the panel, so no per-row panel check is needed here.
        let (y0, y1) = match self.clip_rows(y as i32, h as i32) {
            Some(range) => range,
            None => return,
        };
        for yy in y0..y1 {
            for col in 0..w {
                let xx = x as i32 + col as i32;
                if xx < 0 || xx >= WIDTH as i32 {
                    continue;
                }
                self.px(xx as u16, yy as u16, color);
            }
        }
    }

    pub fn text(
        &mut self,
        font: &crate::fonts::Font,
        text: &str,
        x: u16,
        y: u16,
        color: u16,
        align: crate::render::Align,
    ) {
        crate::render::draw_text(self, font, text, x, y, color, align);
    }

    pub fn bitmap(&mut self, data: &[u16], w: u16, h: u16, x: u16, y: u16) {
        for row in 0..h {
            let yy = y as i32 + row as i32;
            if yy < 0 || yy >= HEIGHT as i32 {
                continue;
            }
            for col in 0..w {
                let xx = x as i32 + col as i32;
                if xx < 0 || xx >= WIDTH as i32 {
                    continue;
                }
                let c = data[row as usize * w as usize + col as usize];
                if c != 0 {
                    self.px(xx as u16, yy as u16, c);
                }
            }
        }
    }

    pub fn pixel(&mut self, x: u16, y: u16, color: u16) {
        self.px(x, y, color);
    }
}
