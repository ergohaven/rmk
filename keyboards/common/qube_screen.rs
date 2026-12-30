// Ergohaven Qube dongle display (ST7789V over SPI).
//
// Full landscape **280×240** UI without a full-frame RGB565 buffer
// (~134 KiB would OOM / kill HID on nRF52840).
//
// Strategy: **stripe multipass**
// - Logical size: 280×240 (full panel after Deg90)
// - Physical FB: 280×48×2 ≈ 27 KiB (< EasyDMA MAXCNT 65535, RAM-safe)
// - Each redraw: for each dirty stripe → clip-draw only overlapping widgets → SPI that stripe
//
// Pinout (`qube.overlay`):
// SPI2 SCK=P1.11 MOSI=P1.10 · CS=P1.13 · DC=P0.28 · RST=P0.03 · BL=P0.02
//
// The overlay uses SPI3, but with the nrf-sdc/mpsl 0.4 core SPIM3's ENABLE reads back 0
// about 145 ms after boot and the panel stays dark. SPIM2 tops out at 8 MHz, the rate the
// panel runs at anyway.

use core::fmt::Write as _;

use defmt::{info, warn};
use embassy_futures::join::join;
use embassy_futures::select::{Either, select};
use embassy_nrf::gpio::{Level, Output, OutputDrive};
use embassy_nrf::peripherals::{P0_02, P0_03, P0_28, P1_10, P1_11, P1_13, PWM0, SPI2};
use embassy_nrf::pwm::{DutyCycle, Prescaler, SimpleConfig, SimplePwm};
use embassy_nrf::spim::{self, Spim};
use embassy_nrf::{Peri, interrupt};
use embassy_time::{Delay, Duration, Instant, Timer};
use embedded_graphics::mono_font::MonoTextStyle;
use embedded_graphics::mono_font::ascii::{FONT_6X10, FONT_8X13, FONT_9X15, FONT_10X20};
use embedded_graphics::pixelcolor::Rgb565;
use embedded_graphics::prelude::*;
use embedded_graphics::primitives::Rectangle;
use embedded_graphics::text::{Alignment, Baseline, Text, TextStyleBuilder};
use embedded_hal_bus::spi::{ExclusiveDevice, NoDelay};
use lcd_async::interface::SpiInterface;
use lcd_async::models::ST7789;
use lcd_async::options::{ColorInversion, Orientation, Rotation};
use lcd_async::{Builder, Display as LcdDisplay};
use rmk::core_traits::Runnable;
use rmk::display::{DisplayRenderer, RenderContext};
use rmk::event::{
    BatteryStatusEvent, CentralConnectedEvent, ConnectionStatusChangeEvent, EventSubscriber, KeyboardEvent,
    LayerChangeEvent, LedIndicatorEvent, ModifierEvent, PeripheralBatteryEvent, PeripheralConnectedEvent,
    SleepStateEvent, SubscribableEvent,
};
use rmk_types::battery::BatteryStatus;
use static_cell::StaticCell;

// --- Panel geometry ---------------------------------------------------------

pub const PANEL_NATIVE_W: usize = 240;
pub const PANEL_NATIVE_H: usize = 280;
const PANEL_ROTATION: Rotation = Rotation::Deg90;

/// Full landscape frame (after Deg90).
pub const SCREEN_W: usize = 280;
pub const SCREEN_H: usize = 240;

/// Stripe height: 280×48×2 = 26_880 B < 64 KiB EasyDMA, comfortable RAM.
const STRIPE_H: usize = 48;
const STRIPE_BYTES: usize = SCREEN_W * STRIPE_H * 2;

const BACKLIGHT_ACTIVE_HIGH: bool = true;
const SAFE_X: i32 = 18;
const SAFE_W: u32 = SCREEN_W as u32 - (SAFE_X as u32 * 2);
#[cfg(not(qube_k04_screen))]
const MEDIA_VISIBLE_CHARS: usize = 26;
#[cfg(qube_k04_screen)]
use u8g2_fonts::{U8g2TextStyle, fonts};

#[cfg(qube_k04_screen)]
use crate::media_label::{MEDIA_VISIBLE_CHARS, marquee, media_label};
#[cfg(qube_k04_screen)]
const MEDIA_VISIBLE_LEN: usize = MEDIA_VISIBLE_CHARS * 4;
const MEDIA_GAP_CHARS: usize = 3;
const LARGE_MEDIA_VISIBLE_CHARS: usize = 19;
// The longest artist and title with the separator between them.
const MEDIA_LABEL_LEN: usize = 2 * rmk::host_data::HOST_TEXT_LEN + 3;
const PANEL_RADIUS: u32 = 14;
const CHIP_RADIUS: u32 = 7;
const BAR_RADIUS: u32 = 5;

// Keep status-only redraws away from the split/USB critical path. A complete
// 280x240 RGB565 transfer at 8 MHz takes over 130 ms before render overhead;
// these bands match the fixed vertical zones rendered below.
const HEADER_DIRTY: DirtyRegion = DirtyRegion::range(12, 44);
const LAYER_DIRTY: DirtyRegion = DirtyRegion::range(50, 138);
const MODIFIER_DIRTY: DirtyRegion = DirtyRegion::range(144, 166);
const BATTERY_DIRTY: DirtyRegion = DirtyRegion::range(174, 224);
// Display state may be a few frames late, but cursor motion must never wait
// behind framebuffer rendering or SPI. Apply pending UI changes once the
// pointing stream has been quiet for this window.
const POINTING_REDRAW_QUIET_PERIOD: Duration = Duration::from_millis(POLICY.pointing_quiet_ms);
// Modifier chips are interactive feedback. Render the complete band once,
// then commit it in one asynchronous EasyDMA transfer so the screen never
// exposes intermediate stripe renders and the executor remains available.
const INTERACTIVE_REDRAW_MIN_INTERVAL: Duration = Duration::from_millis(12);
const DIRTY_HEADER: u8 = 1 << 0;
const DIRTY_LAYER: u8 = 1 << 1;
const DIRTY_MODS: u8 = 1 << 2;
const DIRTY_BATTERY: u8 = 1 << 3;
const DIRTY_FULL: u8 = 1 << 4;

fn background() -> Rgb565 {
    if display_snapshot()[1] == 0 {
        Rgb565::BLACK
    } else {
        Rgb565::new(0, 2, 4)
    }
}
fn large_text() -> bool {
    display_snapshot()[2] != 0
}

fn media_visible_chars() -> usize {
    if large_text() {
        LARGE_MEDIA_VISIBLE_CHARS
    } else {
        MEDIA_VISIBLE_CHARS
    }
}
#[derive(Clone, Copy)]
struct Palette {
    bg: Rgb565,
    fg: Rgb565,
    muted: Rgb565,
    label: Rgb565,
    dim: Rgb565,
    accent: Rgb565,
    accent_dim: Rgb565,
    yellow: Rgb565,
    red: Rgb565,
    bar_bg: Rgb565,
    bar_fg: Rgb565,
    panel: Rgb565,
    panel_hi: Rgb565,
    border: Rgb565,
    border_dim: Rgb565,
}

const BLUE_PALETTE: Palette = Palette {
    bg: Rgb565::new(0, 2, 4),
    fg: Rgb565::new(29, 61, 30),
    muted: Rgb565::new(11, 24, 20),
    label: Rgb565::new(16, 36, 28),
    dim: Rgb565::new(5, 12, 14),
    accent: Rgb565::new(3, 38, 31),
    accent_dim: Rgb565::new(1, 16, 18),
    yellow: Rgb565::new(31, 50, 0),
    red: Rgb565::new(31, 5, 5),
    bar_bg: Rgb565::new(2, 7, 9),
    bar_fg: Rgb565::new(3, 42, 30),
    panel: Rgb565::new(2, 6, 9),
    panel_hi: Rgb565::new(3, 9, 13),
    border: Rgb565::new(5, 13, 16),
    border_dim: Rgb565::new(3, 8, 11),
};

const BLACK_PALETTE: Palette = Palette {
    bg: Rgb565::BLACK,
    fg: Rgb565::WHITE,
    muted: Rgb565::new(23, 46, 23),
    label: Rgb565::new(25, 50, 25),
    dim: Rgb565::new(16, 32, 16),
    panel: Rgb565::BLACK,
    panel_hi: Rgb565::BLACK,
    border: Rgb565::new(10, 20, 10),
    border_dim: Rgb565::new(6, 12, 6),
    bar_bg: Rgb565::new(3, 6, 3),
    ..BLUE_PALETTE
};

fn palette() -> Palette {
    if display_snapshot()[1] == 0 {
        BLACK_PALETTE
    } else {
        BLUE_PALETTE
    }
}

type SpiDev = ExclusiveDevice<Spim<'static>, Output<'static>, NoDelay>;
type Di = SpiInterface<SpiDev, Output<'static>>;
type Panel = LcdDisplay<Di, ST7789, Output<'static>>;

#[derive(Clone, Copy)]
#[allow(dead_code)]
enum DirtyRegion {
    Full,
    Range { y0: u16, y1: u16 },
}

impl DirtyRegion {
    const fn range(y0: u16, y1: u16) -> Self {
        Self::Range { y0, y1 }
    }

}

// --- Stripe framebuffer (clip window into full screen) ----------------------

struct StripeLcd {
    display: Panel,
    buffer: &'static mut [u8; STRIPE_BYTES],
    /// Top of the active stripe in full-screen coordinates.
    band_y: u16,
    /// Height of the active stripe (≤ STRIPE_H), last stripe may be shorter.
    band_h: u16,
}

impl StripeLcd {
    fn set_band(&mut self, y: u16, h: u16) {
        self.band_y = y;
        self.band_h = h.min(STRIPE_H as u16);
    }

    fn clear_stripe(&mut self, color: Rgb565) {
        let c = color.into_storage().to_be_bytes();
        let bytes = if POLICY.clear_full_stripe {
            STRIPE_BYTES
        } else {
            SCREEN_W * self.band_h as usize * 2
        };
        for pix in self.buffer[..bytes].chunks_exact_mut(2) {
            pix[0] = c[0];
            pix[1] = c[1];
        }
    }

    fn hits(&self, y: i32, h: u32) -> bool {
        let y0 = y;
        let y1 = y.saturating_add(h as i32);
        let band0 = self.band_y as i32;
        let band1 = band0 + self.band_h as i32;
        y0 < band1 && y1 > band0
    }

    fn put_pixel(&mut self, x: i32, y: i32, color: Rgb565) {
        let x = x + POLICY.x_offset;
        if x < 0 || y < 0 {
            return;
        }
        let x = x as u32;
        let y = y as u32;
        if x >= SCREEN_W as u32 {
            return;
        }
        let by = self.band_y as u32;
        let bh = self.band_h as u32;
        if y < by || y >= by + bh {
            return;
        }
        let ly = (y - by) as usize;
        let lx = x as usize;
        let off = (ly * SCREEN_W + lx) * 2;
        if off + 1 >= self.buffer.len() {
            return;
        }
        let c = color.into_storage().to_be_bytes();
        self.buffer[off] = c[0];
        self.buffer[off + 1] = c[1];
    }

    fn fill_hline(&mut self, x0: i32, x1: i32, y: i32, color: Rgb565) {
        if x1 <= x0 {
            return;
        }
        let y = y as u32;
        let by = self.band_y as u32;
        if y < by || y >= by + self.band_h as u32 {
            return;
        }
        let mut x0 = x0 + POLICY.x_offset;
        let mut x1 = x1 + POLICY.x_offset;
        if x1 <= 0 || x0 >= SCREEN_W as i32 {
            return;
        }
        if x0 < 0 {
            x0 = 0;
        }
        if x1 > SCREEN_W as i32 {
            x1 = SCREEN_W as i32;
        }
        let ly = (y - by) as usize;
        let c = color.into_storage().to_be_bytes();
        let mut off = (ly * SCREEN_W + x0 as usize) * 2;
        for _ in x0..x1 {
            if off + 1 >= self.buffer.len() {
                break;
            }
            self.buffer[off] = c[0];
            self.buffer[off + 1] = c[1];
            off += 2;
        }
    }

    async fn flush_band(&mut self) {
        let w = SCREEN_W as u16;
        let h = self.band_h;
        let y = self.band_y;
        // Only send used rows (last stripe may be shorter).
        let bytes = (SCREEN_W * h as usize) * 2;
        let slice = &self.buffer[..bytes];
        let _ = self.display.show_raw_data(0, y, w, h, slice).await;
    }
}

impl OriginDimensions for StripeLcd {
    fn size(&self) -> Size {
        Size::new(SCREEN_W as u32, SCREEN_H as u32)
    }
}

impl DrawTarget for StripeLcd {
    type Color = Rgb565;
    type Error = core::convert::Infallible;

    fn draw_iter<I>(&mut self, pixels: I) -> Result<(), Self::Error>
    where
        I: IntoIterator<Item = Pixel<Rgb565>>,
    {
        for Pixel(p, col) in pixels {
            self.put_pixel(p.x, p.y, col);
        }
        Ok(())
    }

    fn fill_solid(&mut self, area: &Rectangle, color: Rgb565) -> Result<(), Self::Error> {
        let by = self.band_y as i32;
        let bh = self.band_h as i32;
        let band = Rectangle::new(Point::new(0, by), Size::new(SCREEN_W as u32, bh as u32));
        let isect = area.intersection(&band);
        if isect.is_zero_sized() {
            return Ok(());
        }
        // Fast path: full-width clear of the stripe
        if isect.top_left.x == 0
            && isect.size.width == SCREEN_W as u32
            && isect.top_left.y == by
            && isect.size.height == bh as u32
        {
            self.clear_stripe(color);
            return Ok(());
        }
        let x0 = isect.top_left.x;
        let y0 = isect.top_left.y;
        let x1 = x0 + isect.size.width as i32;
        let y1 = y0 + isect.size.height as i32;
        for y in y0..y1 {
            self.fill_hline(x0, x1, y, color);
        }
        Ok(())
    }

    fn clear(&mut self, color: Rgb565) -> Result<(), Self::Error> {
        // Only clear the active stripe (multipass re-renders full UI per band).
        self.clear_stripe(color);
        Ok(())
    }
}

// --- Lazy init --------------------------------------------------------------

struct PendingPins {
    spi: Peri<'static, SPI2>,
    sck: Peri<'static, P1_11>,
    mosi: Peri<'static, P1_10>,
    cs: Peri<'static, P1_13>,
    dc: Peri<'static, P0_28>,
    rst: Peri<'static, P0_03>,
}

enum LcdState {
    Pending(PendingPins),
    Active(StripeLcd),
    Failed,
}

pub struct LazyQubeLcd<I> {
    state: LcdState,
    irq: I,
}

impl<I> LazyQubeLcd<I>
where
    I: interrupt::typelevel::Binding<<SPI2 as spim::Instance>::Interrupt, spim::InterruptHandler<SPI2>>
        + Copy
        + 'static,
{
    async fn ensure_init(&mut self) {
        let pins = match core::mem::replace(&mut self.state, LcdState::Failed) {
            LcdState::Pending(p) => p,
            LcdState::Active(d) => {
                self.state = LcdState::Active(d);
                return;
            }
            LcdState::Failed => return,
        };
        match try_init_lcd(pins, self.irq).await {
            Some(lcd) => {
                info!("ST7789 ready (full-screen stripe mode)");
                self.state = LcdState::Active(lcd);
            }
            None => {
                warn!("ST7789 init failed — HID keeps running");
                self.state = LcdState::Failed;
            }
        }
    }

    /// Redraw only the dirty widget bands. Full refresh still stripes the panel.
    async fn present_mask(&mut self, renderer: &mut QubeStatusRenderer, ctx: &RenderContext, dirty: u8) {
        // K04 captures its background once before initialization; classic reads
        // the latest target at each stripe, including after a stalled transfer.
        let colors = palette();
        self.ensure_init().await;
        let LcdState::Active(lcd) = &mut self.state else {
            return;
        };

        if dirty & DIRTY_FULL != 0 {
            Self::present_range(lcd, renderer, ctx, 0, SCREEN_H as u16, DIRTY_FULL, colors).await;
            return;
        }
        if dirty & DIRTY_HEADER != 0 {
            Self::present_region(lcd, renderer, ctx, HEADER_DIRTY, DIRTY_HEADER, colors).await;
        }
        if dirty & DIRTY_LAYER != 0 {
            Self::present_region(lcd, renderer, ctx, LAYER_DIRTY, DIRTY_LAYER, colors).await;
        }
        if dirty & DIRTY_MODS != 0 {
            Self::present_region(lcd, renderer, ctx, MODIFIER_DIRTY, DIRTY_MODS, colors).await;
        }
        if dirty & DIRTY_BATTERY != 0 {
            Self::present_region(lcd, renderer, ctx, BATTERY_DIRTY, DIRTY_BATTERY, colors).await;
        }
    }

    async fn present_region(
        lcd: &mut StripeLcd,
        renderer: &mut QubeStatusRenderer,
        ctx: &RenderContext,
        dirty: DirtyRegion,
        mask: u8,
        colors: Palette,
    ) {
        let DirtyRegion::Range { y0, y1 } = dirty else {
            return;
        };
        Self::present_range(lcd, renderer, ctx, y0, y1, mask, colors).await;
    }

    async fn present_range(
        lcd: &mut StripeLcd,
        renderer: &mut QubeStatusRenderer,
        ctx: &RenderContext,
        y0: u16,
        y1: u16,
        mask: u8,
        colors: Palette,
    ) {
        let y0 = y0.min(SCREEN_H as u16);
        let y1 = y1.min(SCREEN_H as u16);
        let mut y = y0;
        while y < y1 {
            let remaining = y1.saturating_sub(y);
            let h = remaining.min(STRIPE_H as u16);
            lcd.set_band(y, h);
            lcd.clear_stripe(if POLICY.unicode { colors.bg } else { background() });
            renderer.render_masked(ctx, lcd, mask);
            lcd.flush_band().await;
            y = y.saturating_add(h);
        }
    }
}

impl<I> OriginDimensions for LazyQubeLcd<I> {
    fn size(&self) -> Size {
        Size::new(SCREEN_W as u32, SCREEN_H as u32)
    }
}

// DrawTarget on LazyQubeLcd only needed if something draws before present;
// multipass uses StripeLcd directly via present().

async fn try_init_lcd<I>(pins: PendingPins, irq: I) -> Option<StripeLcd>
where
    I: interrupt::typelevel::Binding<<SPI2 as spim::Instance>::Interrupt, spim::InterruptHandler<SPI2>>
        + Copy
        + 'static,
{
    let mut spi_cfg = spim::Config::default();
    spi_cfg.frequency = spim::Frequency::M8;
    let spim = Spim::new_txonly(pins.spi, irq, pins.sck, pins.mosi, spi_cfg);

    let cs = Output::new(pins.cs, Level::High, OutputDrive::Standard);
    let dc = Output::new(pins.dc, Level::Low, OutputDrive::Standard);
    let rst = Output::new(pins.rst, Level::High, OutputDrive::Standard);

    let spi_dev = ExclusiveDevice::new_no_delay(spim, cs).ok()?;
    let di = SpiInterface::new(spi_dev, dc);

    let mut delay = Delay;
    let display = Builder::new(ST7789, di)
        .reset_pin(rst)
        .display_size(PANEL_NATIVE_W as u16, PANEL_NATIVE_H as u16)
        .display_offset(0, 20)
        .invert_colors(ColorInversion::Inverted)
        .orientation(Orientation::new().rotate(PANEL_ROTATION))
        .init(&mut delay)
        .await
        .ok()?;

    static FB: StaticCell<[u8; STRIPE_BYTES]> = StaticCell::new();
    let buffer = FB.init([0; STRIPE_BYTES]);
    Some(StripeLcd {
        display,
        buffer,
        band_y: 0,
        band_h: STRIPE_H as u16,
    })
}

// --- Dongle screen processor (own event loop + multipass present) -----------

// PWM has one consumer and never borrows the LCD or waits for SPI/redraw gates.
struct QubeBacklight {
    pwm: SimplePwm<'static>,
}

pub struct DongleScreen<I>
where
    I: interrupt::typelevel::Binding<<SPI2 as spim::Instance>::Interrupt, spim::InterruptHandler<SPI2>>
        + Copy
        + 'static,
{
    lcd: LazyQubeLcd<I>,
    backlight: Option<QubeBacklight>,
    last_display_settings: [u8; 3],
    renderer: QubeStatusRenderer,
    ctx: RenderContext,
    last_host_data: rmk::host_data::HostData,
    last_layer_names_version: u8,
    last_render: Instant,
    last_modifier_render: Instant,
    last_layer_render: Instant,
    pending: bool,
    modifier_pending: bool,
    layer_pending: bool,
    layer_waits_for_pointing: bool,
    layer_cause_open: bool,
    keys_held: u8,
    key_event_seen: bool,
    dirty_mask: u8,
    min_interval: Duration,
}

pub fn create_processor<I>(
    spi: Peri<'static, SPI2>,
    sck: Peri<'static, P1_11>,
    mosi: Peri<'static, P1_10>,
    cs: Peri<'static, P1_13>,
    dc: Peri<'static, P0_28>,
    rst: Peri<'static, P0_03>,
    bl: Peri<'static, P0_02>,
    pwm: Peri<'static, PWM0>,
    irq: I,
) -> DongleScreen<I>
where
    I: interrupt::typelevel::Binding<<SPI2 as spim::Instance>::Interrupt, spim::InterruptHandler<SPI2>>
        + Copy
        + 'static,
{
    let mut config = SimpleConfig::default();
    config.prescaler = Prescaler::Div1;
    config.max_duty = 1000;
    let backlight = SimplePwm::new_1ch(pwm, bl, &config);
    let host_data = rmk::host_data::snapshot();

    DongleScreen {
        lcd: LazyQubeLcd {
            state: LcdState::Pending(PendingPins {
                spi,
                sck,
                mosi,
                cs,
                dc,
                rst,
            }),
            irq,
        },
        backlight: Some(QubeBacklight { pwm: backlight }),
        last_display_settings: display_snapshot(),
        renderer: QubeStatusRenderer {
            host_data: host_data.clone(),
        },
        ctx: RenderContext::default(),
        last_host_data: host_data,
        last_layer_names_version: crate::layer_names::version()
            .wrapping_add(rmk::application_layout::names_generation()),
        last_render: Instant::from_ticks(0),
        last_modifier_render: Instant::from_ticks(0),
        last_layer_render: Instant::from_ticks(0),
        pending: true,
        modifier_pending: false,
        layer_pending: false,
        layer_waits_for_pointing: false,
        layer_cause_open: false,
        keys_held: 0,
        key_event_seen: false,
        dirty_mask: DIRTY_FULL,
        min_interval: Duration::from_millis(80),
    }
}

impl<I> DongleScreen<I>
where
    I: interrupt::typelevel::Binding<<SPI2 as spim::Instance>::Interrupt, spim::InterruptHandler<SPI2>>
        + Copy
        + 'static,
{
    fn redraw_wait(&self) -> Duration {
        let rate_limit_wait = self
            .min_interval
            .checked_sub(self.last_render.elapsed())
            .unwrap_or(Duration::MIN);
        let pointing_wait = rmk::split::ble::central::pointing_quiet_period_remaining(POINTING_REDRAW_QUIET_PERIOD);
        if pointing_wait > rate_limit_wait {
            pointing_wait
        } else {
            rate_limit_wait
        }
    }

    fn modifier_redraw_wait(&self) -> Duration {
        INTERACTIVE_REDRAW_MIN_INTERVAL
            .checked_sub(self.last_modifier_render.elapsed())
            .unwrap_or(Duration::MIN)
    }

    fn layer_redraw_wait(&self) -> Duration {
        let interval = INTERACTIVE_REDRAW_MIN_INTERVAL
            .checked_sub(self.last_layer_render.elapsed())
            .unwrap_or(Duration::MIN);
        if self.layer_waits_for_pointing {
            let pointing_wait =
                rmk::split::ble::central::pointing_quiet_period_remaining(POINTING_REDRAW_QUIET_PERIOD);
            if pointing_wait > interval {
                return pointing_wait;
            }
        }
        interval
    }

    fn layer_change_is_key_driven(&self) -> bool {
        self.keys_held > 0 || self.key_event_seen
    }

    fn classify_layer_redraw(&mut self) {
        if self.layer_pending && (self.layer_cause_open || self.layer_change_is_key_driven()) {
            let pointing_wait =
                rmk::split::ble::central::pointing_quiet_period_remaining(POINTING_REDRAW_QUIET_PERIOD);
            self.layer_waits_for_pointing = !self.layer_change_is_key_driven() && pointing_wait > Duration::MIN;
            self.layer_cause_open = false;
        }
        if !self.layer_pending {
            self.layer_waits_for_pointing = false;
            self.layer_cause_open = false;
        }
        self.key_event_seen = false;
    }

    fn next_redraw_wait(&self) -> Option<Duration> {
        let mut wait = None;
        if self.pending {
            wait = Some(self.redraw_wait());
        }
        if self.modifier_pending {
            wait = Some(wait.map_or(self.modifier_redraw_wait(), |current| current.min(self.modifier_redraw_wait())));
        }
        if self.layer_pending {
            wait = Some(wait.map_or(self.layer_redraw_wait(), |current| current.min(self.layer_redraw_wait())));
        }
        wait
    }

    async fn redraw(&mut self) {
        self.sync_host_data();
        self.sync_layer_names();
        if self.redraw_wait() != Duration::MIN {
            self.pending = true;
            return;
        }
        let mask = if self.dirty_mask == 0 { DIRTY_FULL } else { self.dirty_mask };
        self.lcd.present_mask(&mut self.renderer, &self.ctx, mask).await;
        self.ctx.key_press_latch = false;
        self.pending = false;
        self.dirty_mask = 0;
        if mask & (DIRTY_FULL | DIRTY_LAYER) != 0 {
            self.layer_pending = false;
            self.layer_waits_for_pointing = false;
        }
        if mask & (DIRTY_FULL | DIRTY_MODS) != 0 {
            self.modifier_pending = false;
        }
        self.last_render = Instant::now();
    }

    async fn redraw_layer(&mut self) {
        if self.layer_waits_for_pointing
            && rmk::split::ble::central::pointing_quiet_period_remaining(POINTING_REDRAW_QUIET_PERIOD) > Duration::MIN
        {
            return;
        }
        if self.layer_redraw_wait() != Duration::MIN {
            return;
        }
        self.lcd.present_mask(&mut self.renderer, &self.ctx, DIRTY_LAYER).await;
        self.layer_pending = false;
        self.layer_waits_for_pointing = false;
        self.dirty_mask &= !DIRTY_LAYER;
        if self.dirty_mask == 0 {
            self.pending = false;
        }
        self.last_layer_render = Instant::now();
    }

    async fn redraw_modifiers(&mut self) {
        if self.modifier_redraw_wait() != Duration::MIN {
            return;
        }
        self.lcd.present_mask(&mut self.renderer, &self.ctx, DIRTY_MODS).await;
        self.modifier_pending = false;
        self.dirty_mask &= !DIRTY_MODS;
        if self.dirty_mask == 0 {
            self.pending = false;
        }
        self.last_modifier_render = Instant::now();
    }

    fn request_redraw(&mut self) {
        self.pending = true;
        self.dirty_mask = DIRTY_FULL;
        self.layer_pending = false;
        self.layer_waits_for_pointing = false;
        self.layer_cause_open = false;
        self.modifier_pending = false;
    }

    fn request_redraw_mask(&mut self, mask: u8) {
        if self.dirty_mask & DIRTY_FULL != 0 {
            self.pending = true;
            return;
        }
        self.dirty_mask |= mask;
        self.pending = true;
    }

    fn request_layer_redraw(&mut self) {
        self.layer_pending = true;
        self.layer_cause_open = true;
        self.request_redraw_mask(DIRTY_LAYER);
        self.pending = false;
        if self.dirty_mask & !DIRTY_LAYER != 0 {
            self.pending = true;
        }
    }

    fn request_modifier_redraw(&mut self) {
        if POLICY.fast_modifiers {
            self.modifier_pending = true;
        } else {
            self.request_redraw_mask(DIRTY_MODS);
        }
    }

    fn sync_host_data(&mut self) {
        let host_data = rmk::host_data::snapshot();
        if host_data != self.last_host_data {
            self.last_host_data = host_data.clone();
            self.renderer.host_data = host_data;
            self.request_redraw_mask(DIRTY_HEADER);
        }
    }

    fn sync_layer_names(&mut self) {
        let version = crate::layer_names::version().wrapping_add(rmk::application_layout::names_generation());
        if version != self.last_layer_names_version {
            self.last_layer_names_version = version;
            self.request_layer_redraw();
        }
    }
}

impl<I> Runnable for DongleScreen<I>
where
    I: interrupt::typelevel::Binding<<SPI2 as spim::Instance>::Interrupt, spim::InterruptHandler<SPI2>>
        + Copy
        + 'static,
{
    async fn run(&mut self) -> ! {
        // Move PWM into its sole owner, polled independently of every LCD await.
        // No extra generated task/Join tree or periodic fast polling is needed.
        let mut backlight = self.backlight.take().expect("backlight owner runs once");
        join(backlight.run(), self.run_screen()).await;
        unreachable!()
    }
}

impl<I> DongleScreen<I>
where
    I: interrupt::typelevel::Binding<<SPI2 as spim::Instance>::Interrupt, spim::InterruptHandler<SPI2>>
        + Copy
        + 'static,
{
    async fn run_screen(&mut self) -> ! {
        self.pending = true;
        self.sync_host_data();
        self.redraw().await;

        let mut layer_sub = LayerChangeEvent::subscriber();
        let mut key_sub = KeyboardEvent::subscriber();
        let mut led_sub = LedIndicatorEvent::subscriber();
        let mut mod_sub = ModifierEvent::subscriber();
        let mut sleep_sub = SleepStateEvent::subscriber();
        let mut bat_sub = BatteryStatusEvent::subscriber();
        let mut conn_sub = ConnectionStatusChangeEvent::subscriber();
        let mut peri_conn_sub = PeripheralConnectedEvent::subscriber();
        let mut peri_bat_sub = PeripheralBatteryEvent::subscriber();
        let mut central_sub = CentralConnectedEvent::subscriber();

        loop {
            // Wait for at least one event (or deferred redraw timer).
            if let Some(wait) = self.next_redraw_wait() {
                match select(
                    Timer::after(wait),
                    Self::next_any_or_host_tick(
                        &mut layer_sub,
                        &mut key_sub,
                        &mut led_sub,
                        &mut mod_sub,
                        &mut sleep_sub,
                        &mut bat_sub,
                        &mut conn_sub,
                        &mut peri_conn_sub,
                        &mut peri_bat_sub,
                        &mut central_sub,
                    ),
                )
                .await
                {
                    Either::First(_) => {}
                    Either::Second(ev) => {
                        self.apply(ev);
                    }
                }
            } else {
                let ev = Self::next_any_or_host_tick(
                    &mut layer_sub,
                    &mut key_sub,
                    &mut led_sub,
                    &mut mod_sub,
                    &mut sleep_sub,
                    &mut bat_sub,
                    &mut conn_sub,
                    &mut peri_conn_sub,
                    &mut peri_bat_sub,
                    &mut central_sub,
                )
                .await;
                self.apply(ev);
            }

            // Coalesce a burst of events that arrived during the previous
            // multipass present (layer MO + OSM mods, etc.) before redrawing.
            for _ in 0..16 {
                match select(
                    Timer::after(Duration::from_millis(0)),
                    Self::next_any(
                        &mut layer_sub,
                        &mut key_sub,
                        &mut led_sub,
                        &mut mod_sub,
                        &mut sleep_sub,
                        &mut bat_sub,
                        &mut conn_sub,
                        &mut peri_conn_sub,
                        &mut peri_bat_sub,
                        &mut central_sub,
                    ),
                )
                .await
                {
                    Either::First(_) => break,
                    Either::Second(ev) => self.apply(ev),
                }
            }

            let settings = display_snapshot();
            if settings[1..] != self.last_display_settings[1..] {
                self.request_redraw();
            }
            self.last_display_settings = settings;
            self.classify_layer_redraw();
            if self.layer_pending {
                self.redraw_layer().await;
            }
            if self.modifier_pending {
                self.redraw_modifiers().await;
            }
            if self.pending {
                self.redraw().await;
            }
        }
    }
}

/// Unified UI event for the dongle screen loop.
enum UiEv {
    Layer(LayerChangeEvent),
    Key(KeyboardEvent),
    Led(LedIndicatorEvent),
    Mod(ModifierEvent),
    Sleep(SleepStateEvent),
    Bat(BatteryStatusEvent),
    Conn(ConnectionStatusChangeEvent),
    PeriConn(PeripheralConnectedEvent),
    PeriBat(PeripheralBatteryEvent),
    Central(CentralConnectedEvent),
    HostDataTick,
    SettingsChanged,
}

impl<I> DongleScreen<I>
where
    I: interrupt::typelevel::Binding<<SPI2 as spim::Instance>::Interrupt, spim::InterruptHandler<SPI2>>
        + Copy
        + 'static,
{
    async fn next_any_or_host_tick(
        layer: &mut impl EventSubscriber<Event = LayerChangeEvent>,
        key: &mut impl EventSubscriber<Event = KeyboardEvent>,
        led: &mut impl EventSubscriber<Event = LedIndicatorEvent>,
        mods: &mut impl EventSubscriber<Event = ModifierEvent>,
        sleep: &mut impl EventSubscriber<Event = SleepStateEvent>,
        bat: &mut impl EventSubscriber<Event = BatteryStatusEvent>,
        conn: &mut impl EventSubscriber<Event = ConnectionStatusChangeEvent>,
        peri_conn: &mut impl EventSubscriber<Event = PeripheralConnectedEvent>,
        peri_bat: &mut impl EventSubscriber<Event = PeripheralBatteryEvent>,
        central: &mut impl EventSubscriber<Event = CentralConnectedEvent>,
    ) -> UiEv {
        match select(
            select(
                Timer::after(Duration::from_millis(250)),
                settings::wait_display_changed(),
            ),
            Self::next_any(layer, key, led, mods, sleep, bat, conn, peri_conn, peri_bat, central),
        )
        .await
        {
            Either::First(Either::First(_)) => UiEv::HostDataTick,
            Either::First(Either::Second(_)) => UiEv::SettingsChanged,
            Either::Second(ev) => ev,
        }
    }

    async fn next_any(
        layer: &mut impl EventSubscriber<Event = LayerChangeEvent>,
        key: &mut impl EventSubscriber<Event = KeyboardEvent>,
        led: &mut impl EventSubscriber<Event = LedIndicatorEvent>,
        mods: &mut impl EventSubscriber<Event = ModifierEvent>,
        sleep: &mut impl EventSubscriber<Event = SleepStateEvent>,
        bat: &mut impl EventSubscriber<Event = BatteryStatusEvent>,
        conn: &mut impl EventSubscriber<Event = ConnectionStatusChangeEvent>,
        peri_conn: &mut impl EventSubscriber<Event = PeripheralConnectedEvent>,
        peri_bat: &mut impl EventSubscriber<Event = PeripheralBatteryEvent>,
        central: &mut impl EventSubscriber<Event = CentralConnectedEvent>,
    ) -> UiEv {
        // Nested select — a bit verbose but no heap / macro dependency.
        // Prefer input events; depth is fine for status UI.
        use embassy_futures::select::{Either, Either3, select, select3};

        match select3(
            select3(layer.next_event(), key.next_event(), led.next_event()),
            select3(mods.next_event(), sleep.next_event(), bat.next_event()),
            select3(
                conn.next_event(),
                select(peri_conn.next_event(), peri_bat.next_event()),
                central.next_event(),
            ),
        )
        .await
        {
            Either3::First(Either3::First(e)) => UiEv::Layer(e),
            Either3::First(Either3::Second(e)) => UiEv::Key(e),
            Either3::First(Either3::Third(e)) => UiEv::Led(e),
            Either3::Second(Either3::First(e)) => UiEv::Mod(e),
            Either3::Second(Either3::Second(e)) => UiEv::Sleep(e),
            Either3::Second(Either3::Third(e)) => UiEv::Bat(e),
            Either3::Third(Either3::First(e)) => UiEv::Conn(e),
            Either3::Third(Either3::Second(Either::First(e))) => UiEv::PeriConn(e),
            Either3::Third(Either3::Second(Either::Second(e))) => UiEv::PeriBat(e),
            Either3::Third(Either3::Third(e)) => UiEv::Central(e),
        }
    }

    fn apply(&mut self, ev: UiEv) {
        let mut need_redraw = true;
        match ev {
            UiEv::Layer(e) => {
                self.ctx.layer = e.0;
                self.request_layer_redraw();
                need_redraw = false;
            }
            UiEv::Key(e) => {
                // A key event marks the following layer change as key-driven.
                // Pointer motion can also change the layer, and that redraw
                // still waits for the pointing quiet period.
                self.key_event_seen = true;
                if e.pressed {
                    self.keys_held = self.keys_held.saturating_add(1);
                    self.ctx.key_pressed = true;
                    self.ctx.key_press_latch = true;
                } else {
                    self.keys_held = self.keys_held.saturating_sub(1);
                    self.ctx.key_pressed = self.keys_held > 0;
                }
                need_redraw = false;
            }
            UiEv::Led(e) => {
                self.ctx.caps_lock = e.0.caps_lock();
                self.ctx.num_lock = e.0.num_lock();
                self.request_modifier_redraw();
                need_redraw = false;
            }
            UiEv::Mod(e) => {
                self.ctx.modifiers = e.modifier;
                self.request_modifier_redraw();
                need_redraw = false;
            }
            UiEv::Sleep(e) => {
                self.ctx.sleeping = e.0;
                if !POLICY.fast_modifiers {
                    if !e.0 {
                        self.request_redraw();
                    }
                    need_redraw = false;
                }
            }
            UiEv::Bat(e) => {
                self.ctx.battery = e;
                self.request_redraw_mask(DIRTY_BATTERY);
                need_redraw = false;
            }
            UiEv::Conn(e) => self.ctx.ble_status = e.0.ble,
            UiEv::PeriConn(e) => {
                if let Some(slot) = self.ctx.peripherals_connected.get_mut(e.id) {
                    *slot = e.connected;
                }
            }
            UiEv::PeriBat(e) => {
                if let Some(slot) = self.ctx.peripheral_batteries.get_mut(e.id) {
                    *slot = e.state;
                }
                self.request_redraw_mask(DIRTY_BATTERY);
                need_redraw = false;
            }
            UiEv::Central(e) => self.ctx.central_connected = e.connected,
            UiEv::SettingsChanged => need_redraw = false,
            UiEv::HostDataTick => {
                self.sync_host_data();
                self.sync_layer_names();
                if self.renderer.media_needs_marquee() {
                    self.request_redraw_mask(DIRTY_HEADER);
                }
                need_redraw = false;
            }
        }
        if need_redraw {
            self.request_redraw();
        }
    }
}

impl QubeBacklight {
    async fn run(&mut self) -> ! {
        settings::DISPLAY.run_backlight(self).await
    }
}

impl settings::qube_display_settings::Backlight for QubeBacklight {
    fn set_duty(&mut self, duty: u16) {
        let cycle = if BACKLIGHT_ACTIVE_HIGH {
            DutyCycle::inverted(duty)
        } else {
            DutyCycle::normal(duty)
        };
        self.pwm.set_duty(0, cycle);
    }
}

// Silence unused DisplayDriver import path if needed — keep for future.

// --- Full-screen UI ---------------------------------------------------------
//
// Fixed vertical zones (280x240) so nothing overlaps:
//   14..42   compact header
//   52..136  layer panel
//   146..164 modifier state
//   176..222 battery cards

pub struct QubeStatusRenderer {
    host_data: rmk::host_data::HostData,
}

impl QubeStatusRenderer {
    #[cfg(not(qube_k04_screen))]
    fn media_needs_marquee(&self) -> bool {
        let mut media: heapless::String<MEDIA_LABEL_LEN> = heapless::String::new();
        push_media_label(&mut media, &self.host_data);
        media.len() > media_visible_chars()
    }
    #[cfg(qube_k04_screen)]
    fn media_needs_marquee(&self) -> bool {
        media_label(&self.host_data.media_artist, &self.host_data.media_title).count() > media_visible_chars()
    }

    fn render_modifiers<D: DrawTarget<Color = Rgb565>>(&self, ctx: &RenderContext, display: &mut D) {
        draw_chip(display, 30, 146, 38, "CAPS", ctx.caps_lock);
        draw_chip(
            display,
            76,
            146,
            38,
            "CTRL",
            ctx.modifiers.left_ctrl() || ctx.modifiers.right_ctrl(),
        );
        draw_chip(
            display,
            122,
            146,
            46,
            "SHIFT",
            ctx.modifiers.left_shift() || ctx.modifiers.right_shift(),
        );
        draw_chip(
            display,
            176,
            146,
            34,
            "ALT",
            ctx.modifiers.left_alt() || ctx.modifiers.right_alt(),
        );
        draw_chip(
            display,
            218,
            146,
            34,
            "GUI",
            ctx.modifiers.left_gui() || ctx.modifiers.right_gui(),
        );
    }
}

impl QubeStatusRenderer {
    fn render_masked(&mut self, ctx: &RenderContext, display: &mut StripeLcd, mask: u8) {
        let draw_all = mask & DIRTY_FULL != 0;
        if (draw_all || mask & DIRTY_HEADER != 0) && display.hits(14, 28) {
            self.render_header(ctx, display);
        }
        if (draw_all || mask & DIRTY_LAYER != 0) && display.hits(52, 84) {
            self.render_layer(ctx, display);
        }
        if (draw_all || mask & DIRTY_MODS != 0) && display.hits(146, 18) {
            self.render_modifiers(ctx, display);
        }
        if (draw_all || mask & DIRTY_BATTERY != 0) && display.hits(176, 46) {
            self.render_battery(ctx, display);
        }
    }

    fn render_header<D: DrawTarget<Color = Rgb565>>(&self, _ctx: &RenderContext, display: &mut D) {
        let colors = palette();
        let header_fallback = MonoTextStyle::new(&FONT_8X13, colors.accent);
        #[cfg(not(qube_k04_screen))]
        let header_media = MonoTextStyle::new(if large_text() { &FONT_8X13 } else { &FONT_6X10 }, colors.fg);
        #[cfg(qube_k04_screen)]
        let header_media = if large_text() {
            U8g2TextStyle::new(fonts::u8g2_font_8x13_t_cyrillic, colors.fg)
        } else {
            U8g2TextStyle::new(fonts::u8g2_font_6x12_t_cyrillic, colors.fg)
        };
        let body = MonoTextStyle::new(if large_text() { &FONT_9X15 } else { &FONT_8X13 }, colors.fg);
        let tr = TextStyleBuilder::new()
            .alignment(Alignment::Right)
            .baseline(Baseline::Top)
            .build();

        draw_panel(display, SAFE_X, 14, SAFE_W, 28, colors.panel, colors.border_dim);
        draw_round_fill(display, SAFE_X + 11, 23, 3, 10, 2, colors.accent);
        #[cfg(not(qube_k04_screen))]
        draw_media_or_fallback(display, &self.host_data, header_media, header_fallback);
        #[cfg(qube_k04_screen)]
        draw_media_or_fallback(display, &self.host_data, &header_media, header_fallback);
        if host_time_available(&self.host_data) {
            let mut s: heapless::String<16> = heapless::String::new();
            push_host_time(&mut s, self.host_data.hour, self.host_data.minute);
            let _ = Text::with_text_style(&s, Point::new(SAFE_X + SAFE_W as i32 - 14, 21), body, tr).draw(display);
        }
    }

    fn render_layer<D: DrawTarget<Color = Rgb565>>(&self, ctx: &RenderContext, display: &mut D) {
        let colors = palette();
        let layer_meta = MonoTextStyle::new(if large_text() { &FONT_8X13 } else { &FONT_6X10 }, colors.label);
        #[cfg(not(qube_k04_screen))]
        let title_shadow = MonoTextStyle::new(if large_text() { &FONT_10X20 } else { &FONT_9X15 }, colors.accent_dim);
        #[cfg(qube_k04_screen)]
        let title_shadow = U8g2TextStyle::new(fonts::u8g2_font_10x20_t_cyrillic, colors.accent_dim);
        #[cfg(not(qube_k04_screen))]
        let title = MonoTextStyle::new(if large_text() { &FONT_10X20 } else { &FONT_9X15 }, colors.fg);
        #[cfg(qube_k04_screen)]
        let title = U8g2TextStyle::new(fonts::u8g2_font_10x20_t_cyrillic, colors.fg);
        let tc = TextStyleBuilder::new()
            .alignment(Alignment::Center)
            .baseline(Baseline::Top)
            .build();
        let mc = TextStyleBuilder::new()
            .alignment(Alignment::Center)
            .baseline(Baseline::Middle)
            .build();
        let mut application_name = [0u8; 22];
        #[cfg(not(qube_k04_screen))]
        let mut custom_name = [0u8; crate::layer_names::LAYER_NAME_MAX];
        #[cfg(not(qube_k04_screen))]
        let name = {
            rmk::application_layout::copy_layer_name(ctx.layer, &mut application_name)
                .and_then(|len| core::str::from_utf8(&application_name[..len]).ok())
                .or_else(|| {
                    crate::layer_names::copy_layer_name(ctx.layer, &mut custom_name)
                        .and_then(|len| core::str::from_utf8(&custom_name[..len]).ok())
                })
                .unwrap_or_else(|| layer_name(ctx.layer))
        };
        #[cfg(qube_k04_screen)]
        let mut layer_name_buf = crate::layer_names::LayerNameString::new();
        #[cfg(qube_k04_screen)]
        let name = {
            let application_len = rmk::application_layout::copy_layer_name(ctx.layer, &mut application_name);
            if let Some(len) = application_len {
                core::str::from_utf8(&application_name[..len]).unwrap_or("")
            } else if crate::layer_names::copy_layer_name(ctx.layer, &mut layer_name_buf) {
                layer_name_buf.as_str()
            } else {
                layer_name(ctx.layer)
            }
        };

        draw_panel(display, SAFE_X, 52, SAFE_W, 84, colors.panel_hi, colors.border_dim);
        let mut s: heapless::String<16> = heapless::String::new();
        let _ = write!(&mut s, "LAYER {}", ctx.layer);
        let _ = Text::with_text_style(&s, Point::new(SCREEN_W as i32 / 2, 66), layer_meta, tc).draw(display);
        #[cfg(not(qube_k04_screen))]
        {
            let _ =
                Text::with_text_style(name, Point::new(SCREEN_W as i32 / 2 + 1, 101), title_shadow, mc).draw(display);
            let _ = Text::with_text_style(name, Point::new(SCREEN_W as i32 / 2, 100), title, mc).draw(display);
        }
        #[cfg(qube_k04_screen)]
        if large_text() {
            let mut scaled = DoubleSize(display);
            let _ = Text::with_text_style(name, Point::new(SCREEN_W as i32 / 4, 50), &title, mc).draw(&mut scaled);
        } else {
            let _ =
                Text::with_text_style(name, Point::new(SCREEN_W as i32 / 2 + 1, 101), &title_shadow, mc).draw(display);
            let _ = Text::with_text_style(name, Point::new(SCREEN_W as i32 / 2, 100), &title, mc).draw(display);
        }
        draw_round_fill(display, 104, 125, 72, 2, 1, colors.accent_dim);
    }

    fn render_battery<D: DrawTarget<Color = Rgb565>>(&self, ctx: &RenderContext, display: &mut D) {
        let left = ctx.peripherals_connected.first().copied().unwrap_or(false);
        let right = ctx.peripherals_connected.get(1).copied().unwrap_or(false);
        let lp = battery_reading(ctx.peripheral_batteries.first().map(|b| b.0));
        let rp = battery_reading(ctx.peripheral_batteries.get(1).map(|b| b.0));
        draw_bat(display, SAFE_X, 176, 116, lp, left, "LEFT");
        draw_bat(display, 146, 176, 116, rp, right, "RIGHT");
    }
}

impl DisplayRenderer<Rgb565> for QubeStatusRenderer {
    fn render<D: DrawTarget<Color = Rgb565>>(&mut self, ctx: &RenderContext, display: &mut D) {
        let colors = palette();
        let _ = display.clear(colors.bg);
        self.render_header(ctx, display);
        self.render_layer(ctx, display);
        self.render_modifiers(ctx, display);
        self.render_battery(ctx, display);
    }
}

#[cfg(qube_k04_screen)]
struct DoubleSize<'a, D>(&'a mut D);

#[cfg(qube_k04_screen)]
impl<D: DrawTarget<Color = Rgb565>> OriginDimensions for DoubleSize<'_, D> {
    fn size(&self) -> Size {
        Size::new(SCREEN_W as u32 / 2, SCREEN_H as u32 / 2)
    }
}

#[cfg(qube_k04_screen)]
impl<D: DrawTarget<Color = Rgb565>> DrawTarget for DoubleSize<'_, D> {
    type Color = Rgb565;
    type Error = D::Error;

    fn draw_iter<I: IntoIterator<Item = Pixel<Rgb565>>>(&mut self, pixels: I) -> Result<(), Self::Error> {
        self.0.draw_iter(pixels.into_iter().flat_map(|Pixel(point, color)| {
            [
                Pixel(point * 2, color),
                Pixel(point * 2 + Point::new(1, 0), color),
                Pixel(point * 2 + Point::new(0, 1), color),
                Pixel(point * 2 + Point::new(1, 1), color),
            ]
        }))
    }
}

fn isqrt(n: u32) -> u32 {
    if n <= 1 {
        return n;
    }
    let mut x = n;
    let mut y = x.div_ceil(2);
    while y < x {
        x = y;
        y = (x + n / x) / 2;
    }
    x
}

fn corner_inset(radius: u32, row: u32, height: u32) -> u32 {
    if radius == 0 || height == 0 {
        return 0;
    }
    let radius = radius.min(height / 2);
    let dy = if row < radius {
        radius - row
    } else if row >= height - radius {
        row + 1 - (height - radius)
    } else {
        return 0;
    };
    let rr = radius.saturating_mul(radius);
    let dy2 = dy.saturating_mul(dy);
    if dy2 >= rr {
        radius
    } else {
        radius - isqrt(rr - dy2)
    }
}

fn draw_rounded_rect<D: DrawTarget<Color = Rgb565>>(
    display: &mut D,
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    radius: u32,
    fill: Option<Rgb565>,
    stroke: Option<Rgb565>,
) {
    if w == 0 || h == 0 {
        return;
    }
    let radius = radius.min(w / 2).min(h / 2);
    for row in 0..h {
        let inset = corner_inset(radius, row, h);
        let x0 = x + inset as i32;
        let x1 = x + w as i32 - inset as i32;
        if x1 <= x0 {
            continue;
        }
        let yy = y + row as i32;
        if let Some(stroke) = stroke {
            let _ = display.fill_solid(
                &Rectangle::new(Point::new(x0, yy), Size::new((x1 - x0) as u32, 1)),
                stroke,
            );
            if let Some(fill) = fill {
                if row > 0 && row + 1 < h && x1 - x0 > 2 {
                    let inner_inset = corner_inset(radius.saturating_sub(1), row.saturating_sub(1), h.saturating_sub(2));
                    let ix0 = x + 1 + inner_inset as i32;
                    let ix1 = x + w as i32 - 1 - inner_inset as i32;
                    if ix1 > ix0 {
                        let _ = display.fill_solid(
                            &Rectangle::new(Point::new(ix0, yy), Size::new((ix1 - ix0) as u32, 1)),
                            fill,
                        );
                    }
                }
            }
        } else if let Some(fill) = fill {
            let _ = display.fill_solid(
                &Rectangle::new(Point::new(x0, yy), Size::new((x1 - x0) as u32, 1)),
                fill,
            );
        }
    }
}

fn draw_panel<D: DrawTarget<Color = Rgb565>>(
    display: &mut D,
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    fill: Rgb565,
    stroke: Rgb565,
) {
    draw_rounded_rect(display, x, y, w, h, PANEL_RADIUS, Some(fill), Some(stroke));
}

fn draw_round_fill<D: DrawTarget<Color = Rgb565>>(
    display: &mut D,
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    radius: u32,
    fill: Rgb565,
) {
    draw_rounded_rect(display, x, y, w, h, radius, Some(fill), None);
}

fn draw_chip<D: DrawTarget<Color = Rgb565>>(display: &mut D, x: i32, y: i32, w: u32, label: &str, active: bool) {
    let colors = palette();
    let font = if large_text() { &FONT_8X13 } else { &FONT_6X10 };
    let text = if active {
        MonoTextStyle::new(font, colors.fg)
    } else {
        MonoTextStyle::new(font, colors.dim)
    };
    if active {
        draw_rounded_rect(
            display,
            x,
            y,
            w,
            16,
            CHIP_RADIUS,
            Some(colors.accent_dim),
            Some(colors.accent),
        );
    }
    let tc = TextStyleBuilder::new()
        .alignment(Alignment::Center)
        .baseline(Baseline::Top)
        .build();
    let _ = Text::with_text_style(
        label,
        Point::new(x + w as i32 / 2, y + if large_text() { 1 } else { 3 }),
        text,
        tc,
    )
    .draw(display);
}
#[derive(Clone, Copy)]
enum BatReading {
    Unknown,
    Pending,
    Pct(u8),
}

fn battery_reading(status: Option<BatteryStatus>) -> BatReading {
    match status {
        Some(BatteryStatus::Available { level: Some(level), .. }) => BatReading::Pct(level),
        Some(BatteryStatus::Available { level: None, .. }) => BatReading::Pending,
        Some(BatteryStatus::Unavailable) | None => BatReading::Unknown,
    }
}

fn draw_bat<D: DrawTarget<Color = Rgb565>>(
    display: &mut D,
    x: i32,
    y: i32,
    w: i32,
    reading: BatReading,
    connected: bool,
    side: &str,
) {
    let colors = palette();
    let (label, col, fill_pct): (heapless::String<8>, Rgb565, Option<u8>) = match (connected, reading) {
        (false, _) => {
            let mut s = heapless::String::new();
            let _ = s.push_str("--");
            (s, colors.dim, None)
        }
        (true, BatReading::Unknown) | (true, BatReading::Pending) => {
            let mut s = heapless::String::new();
            let _ = s.push_str("??");
            (s, colors.dim, None)
        }
        (true, BatReading::Pct(p)) => {
            let mut s = heapless::String::new();
            let _ = write!(&mut s, "{}%", p);
            let c = if p < 10 {
                colors.red
            } else if p < 25 {
                colors.yellow
            } else {
                colors.fg
            };
            (s, c, Some(p))
        }
    };

    draw_panel(display, x, y, w as u32, 46, colors.panel, colors.border_dim);

    let title = MonoTextStyle::new(if large_text() { &FONT_8X13 } else { &FONT_6X10 }, colors.muted);
    let percent = MonoTextStyle::new(if large_text() { &FONT_10X20 } else { &FONT_9X15 }, col);
    let top = TextStyleBuilder::new().baseline(Baseline::Top).build();
    let tr = TextStyleBuilder::new()
        .alignment(Alignment::Right)
        .baseline(Baseline::Top)
        .build();
    let _ = Text::with_text_style(side, Point::new(x + 10, y + 8), title, top).draw(display);
    let _ = Text::with_text_style(&label, Point::new(x + w - 12, y + 6), percent, tr).draw(display);

    let bx = x + 10;
    let by = y + 30;
    let bw = w - 28;
    let bh = 8u32;
    draw_rounded_rect(
        display,
        bx,
        by,
        bw as u32,
        bh,
        BAR_RADIUS,
        Some(colors.bar_bg),
        Some(colors.border),
    );
    draw_round_fill(display, bx + bw + 2, by + 2, 4, 3, 2, colors.border_dim);
    if let Some(pct) = fill_pct {
        if pct > 0 {
            let inner = (bw - 4).max(1) as u32;
            let fw = (inner * pct as u32 / 100).max(2);
            let fc = if pct < 10 {
                colors.red
            } else if pct < 25 {
                colors.yellow
            } else {
                colors.bar_fg
            };
            draw_round_fill(display, bx + 2, by + 2, fw, bh - 4, 3, fc);
        }
    }
}

fn layer_name(layer: u8) -> &'static str {
    crate::DEFAULT_LAYER_NAMES.get(layer as usize).copied().unwrap_or("?")
}

fn push_host_time(buffer: &mut heapless::String<16>, hour: Option<u8>, minute: Option<u8>) {
    match (hour, minute) {
        (Some(hour), Some(minute)) => {
            let _ = write!(buffer, "{:02}:{:02}", hour, minute);
        }
        _ => {
            let _ = buffer.push_str("--:--");
        }
    }
}

#[cfg(not(qube_k04_screen))]
fn draw_media_or_fallback<D: DrawTarget<Color = Rgb565>>(
    display: &mut D,
    host_data: &rmk::host_data::HostData,
    media_style: MonoTextStyle<'_, Rgb565>,
    fallback_style: MonoTextStyle<'_, Rgb565>,
) {
    let top = TextStyleBuilder::new().baseline(Baseline::Top).build();
    let mut media: heapless::String<MEDIA_LABEL_LEN> = heapless::String::new();
    push_media_label(&mut media, host_data);

    if media.is_empty() {
        if !host_time_available(host_data) {
            let _ = Text::with_text_style("QUBE", Point::new(SAFE_X + 22, 21), fallback_style, top).draw(display);
        }
        return;
    }

    let mut visible: heapless::String<32> = heapless::String::new();
    if media.len() <= media_visible_chars() {
        let _ = visible.push_str(&media);
    } else {
        let elapsed = Instant::now().duration_since(Instant::from_ticks(0)).as_millis() as usize;
        let offset = (elapsed / 300) % (media.len() + MEDIA_GAP_CHARS);
        push_marquee_slice(&mut visible, &media, offset);
    }

    let _ = Text::with_text_style(&visible, Point::new(SAFE_X + 22, 22), media_style, top).draw(display);
}

fn push_media_label(buffer: &mut heapless::String<MEDIA_LABEL_LEN>, host_data: &rmk::host_data::HostData) {
    if !host_data.media_artist.is_empty() {
        push_ascii_text(buffer, &host_data.media_artist);
    }
    if !host_data.media_title.is_empty() {
        if !buffer.is_empty() {
            let _ = buffer.push_str(" - ");
        }
        push_ascii_text(buffer, &host_data.media_title);
    }
}

fn push_ascii_text<const N: usize>(buffer: &mut heapless::String<N>, value: &str) {
    for ch in value.chars() {
        let ch = if ch.is_ascii_graphic() || ch == ' ' { ch } else { '?' };
        if buffer.push(ch).is_err() {
            break;
        }
    }
}

fn push_marquee_slice(buffer: &mut heapless::String<32>, text: &str, offset: usize) {
    let bytes = text.as_bytes();
    let cycle_len = bytes.len() + MEDIA_GAP_CHARS;
    for i in 0..media_visible_chars() {
        let idx = (offset + i) % cycle_len;
        let ch = if idx < bytes.len() { bytes[idx] as char } else { ' ' };
        let _ = buffer.push(ch);
    }
}

#[cfg(qube_k04_screen)]
fn draw_media_or_fallback<D: DrawTarget<Color = Rgb565>>(
    display: &mut D,
    host_data: &rmk::host_data::HostData,
    media_style: &U8g2TextStyle<Rgb565>,
    fallback_style: MonoTextStyle<'_, Rgb565>,
) {
    let top = TextStyleBuilder::new().baseline(Baseline::Top).build();
    let mut media: heapless::String<MEDIA_LABEL_LEN> = heapless::String::new();
    for ch in media_label(&host_data.media_artist, &host_data.media_title) {
        let _ = media.push(ch);
    }

    if media.is_empty() {
        if !host_time_available(host_data) {
            let _ = Text::with_text_style("QUBE", Point::new(SAFE_X + 22, 21), fallback_style, top).draw(display);
        }
        return;
    }

    let mut visible: heapless::String<MEDIA_VISIBLE_LEN> = heapless::String::new();
    if media.chars().count() <= media_visible_chars() {
        let _ = visible.push_str(&media);
    } else {
        let elapsed = Instant::now().duration_since(Instant::from_ticks(0)).as_millis() as usize;
        for ch in marquee(&media, elapsed / 300).take(media_visible_chars()) {
            let _ = visible.push(ch);
        }
    }

    let _ = Text::with_text_style(&visible, Point::new(SAFE_X + 22, 22), media_style, top).draw(display);
}

fn host_time_available(host_data: &rmk::host_data::HostData) -> bool {
    host_data.hour.is_some() && host_data.minute.is_some()
}
