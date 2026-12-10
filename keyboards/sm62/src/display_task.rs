// SM62 display task: owns the ST7789, renders screens per settings, ticks
// the starfield at 50 ms cadence.

use rmk::event::{KeyboardEvent, KeyboardEventSource, LayerChangeEvent};
use rmk::macros::processor;

use crate::display::Display;
use crate::orbit::OrbitScene;
use crate::screens;
use crate::settings;
use crate::stars::{BG, Stars};

const LAYER_NAMES: [&str; 16] = [
    "Base", "NAV", "Layer", "Layer", "Layer", "Layer", "Layer", "Layer", "Layer", "Layer", "Layer", "Layer", "Layer",
    "Layer", "Layer", "Layer",
];

// Per-screen starfield seeds, screen_clock.c / screen_player.c.
const SEED_CLOCK: u32 = 0x0139_A62;
const SEED_PLAYER: u32 = 0x0239_A62;

#[processor(subscribe = [KeyboardEvent, LayerChangeEvent], poll_interval = 200)]
pub struct DisplayTask {
    display: Display,
    stars: Stars,
    orbit: OrbitScene,
    last_mode: u8,
    layer: u8,
    pressed: [bool; 62],
    last_index: Option<usize>,
    initialized: bool,
    // Last state actually pushed to the panel. The keymap screen has no
    // ambient animation, so an unchanged state needs no redraw: every
    // redraw is CPU that starves the split link, and an idle keymap
    // (e.g. on the USB-primary half while the peer types) must cost none.
    // `drawn_mode` tracks the last drawn mode, so switching away and back
    // still repaints.
    drawn_mode: u8,
    drawn_layer: u8,
    drawn_index: Option<usize>,
    drawn_pressed: [bool; 62],
}

impl DisplayTask {
    pub fn new(
        spi: embassy_rp::spi::Spi<'static, embassy_rp::peripherals::SPI0, embassy_rp::spi::Async>,
        cs: embassy_rp::gpio::Output<'static>,
        dc: embassy_rp::gpio::Output<'static>,
        rst: embassy_rp::gpio::Output<'static>,
        bl: embassy_rp::gpio::Output<'static>,
    ) -> Self {
        let display = Display::new(spi, cs, dc, rst, bl);
        let stars = Stars::new(SEED_CLOCK);
        let orbit = OrbitScene::new();
        let last_mode = settings::mode_for(crate::runtime_is_right());
        Self {
            display,
            stars,
            orbit,
            last_mode,
            layer: 0,
            pressed: [false; 62],
            last_index: None,
            initialized: false,
            drawn_mode: u8::MAX,
            drawn_layer: u8::MAX,
            drawn_index: None,
            drawn_pressed: [false; 62],
        }
    }

    fn layer_name(&self) -> &'static str {
        LAYER_NAMES.get(self.layer as usize).copied().unwrap_or("Layer")
    }

    async fn render(&mut self) {
        if !self.initialized {
            self.display.init().await;
            self.initialized = true;
        }

        let now = embassy_time::Instant::now();
        let mode = settings::mode_for(crate::runtime_is_right());
        if mode != self.last_mode {
            self.last_mode = mode;
            self.stars.reseed(if mode == settings::MODE_PLAYER {
                SEED_PLAYER
            } else {
                SEED_CLOCK
            });
        }
        match mode {
            settings::MODE_CLOCK | settings::MODE_PLAYER => self.stars.tick(),
            settings::MODE_SHIP => self.orbit.tick(),
            _ => {}
        }

        let layer = self.layer;
        let pressed = self.pressed;
        let last_index = self.last_index;

        // Keymap dirty check: nothing it shows changed since the last push,
        // so skip the redraw (and its CPU-bound raster) entirely. Placed
        // before the host snapshot: the keymap screen draws no host data, so
        // an idle keymap does no work at all. Clock, player and ship animate
        // continuously and always redraw.
        if mode == settings::MODE_KEYMAP
            && self.drawn_mode == mode
            && self.drawn_layer == layer
            && self.drawn_index == last_index
            && self.drawn_pressed == pressed
        {
            return;
        }

        let snap = rmk::host_data::snapshot();
        let layer_name = self.layer_name();
        let stars = self.stars.clone();
        let orbit = &self.orbit;
        let title = snap.media_title.clone();
        let artist = snap.media_artist.clone();
        let language = language_name(snap.layout);
        let hours = snap.hour;
        let minutes = snap.minute;
        let display = &mut self.display;
        display
            .show(BG, |frame| match mode {
                settings::MODE_CLOCK => {
                    screens::draw_clock(
                        frame,
                        &stars,
                        &screens::ClockModel {
                            layer,
                            layer_name,
                            hours,
                            minutes,
                            language,
                            media_title: title.as_str(),
                            media_artist: artist.as_str(),
                        },
                    );
                }
                settings::MODE_PLAYER => {
                    screens::draw_player(
                        frame,
                        &screens::PlayerModel {
                            layer,
                            layer_name,
                            title: title.as_str(),
                            artist: artist.as_str(),
                            language,
                        },
                    );
                }
                settings::MODE_SHIP => {
                    orbit.draw(frame, orbit.frame_index(now));
                }
                settings::MODE_KEYMAP => {
                    screens::draw_keymap(frame, &pressed, last_index);
                }
                _ => {}
            })
            .await;

        self.drawn_mode = mode;
        self.drawn_layer = layer;
        self.drawn_index = last_index;
        self.drawn_pressed = pressed;
    }

    async fn poll(&mut self) {
        self.render().await;
    }

    async fn on_keyboard_event(&mut self, event: KeyboardEvent) {
        if let KeyboardEventSource::Key(pos) = event.source {
            if let Some(index) = crate::layout::index_of(pos.row, pos.col) {
                self.pressed[index] = event.pressed;
                if event.pressed {
                    self.last_index = Some(index);
                }
            }
        }
        // The 50 ms cadence covers repaint latency.
    }

    async fn on_layer_change_event(&mut self, event: LayerChangeEvent) {
        self.layer = event.0;
    }
}

fn language_name(layout: Option<u8>) -> Option<&'static str> {
    layout.map(|l| match l {
        0 => "EN",
        1 => "RU",
        _ => "EN",
    })
}
