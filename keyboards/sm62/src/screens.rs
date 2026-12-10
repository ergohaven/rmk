// SM62 screen draws — 240x280, dark background.

use crate::display::Frame;
use crate::fonts;
use crate::layout::{KEY_LABELS, LAYOUT, index_of};
use crate::render::{Align, draw_text, text_width, truncate};
use crate::stars::{BG, GOLD, GRAY, OLIVE, STAR_COLORS, Stars, TEXT, rgb888};

pub fn draw_starfield(frame: &mut Frame, stars: &Stars) {
    for i in 0..crate::stars::STAR_COUNT {
        let x = stars.x[i];
        let y = stars.y[i];
        let speed = stars.speed[i];
        let color = rgb888(STAR_COLORS[i % 8]);
        let px = x;
        let py = y;
        if speed >= 7 && x > 0 && x < 238 && y > 0 && y < 278 {
            for (dx, dy) in [(0, 0), (-1, 0), (1, 0), (0, -1), (0, 1)] {
                frame.px(
                    px.saturating_add_signed(dx as i16),
                    py.saturating_add_signed(dy as i16),
                    color,
                );
            }
        } else if speed >= 5 && x < 239 && y < 279 {
            frame.px(px, py, color);
            frame.px(px + 1, py, color);
            frame.px(px, py + 1, color);
            frame.px(px + 1, py + 1, color);
        } else {
            frame.px(px, py, color);
        }
    }
}

/// Saturating signed add on u16 (i16 deltas are bounded to +-1).
trait SaturatingSignedAdd {
    fn saturating_add_signed(&self, d: i16) -> u16;
}
impl SaturatingSignedAdd for u16 {
    fn saturating_add_signed(&self, d: i16) -> u16 {
        let v = *self as i32 + d as i32;
        v.clamp(0, 255) as u16
    }
}

pub fn layer_name(layer: u8) -> &'static str {
    match layer {
        0 => "Base",
        1 => "NAV",
        _ => "Layer",
    }
}

pub struct ClockModel<'a> {
    pub layer: u8,
    pub layer_name: &'a str,
    pub hours: Option<u8>,
    pub minutes: Option<u8>,
    pub language: Option<&'a str>,
    pub media_title: &'a str,
    pub media_artist: &'a str,
}

pub fn draw_clock(frame: &mut Frame, stars: &Stars, model: &ClockModel<'_>) {
    draw_starfield(frame, stars);
    let mut buf = heapless::String::<24>::new();
    let _ = core::fmt::write(&mut buf, format_args!("LAYER / {}", model.layer));
    draw_text(
        frame,
        &fonts::ZEN_REGULAR_20,
        buf.as_str(),
        120,
        17,
        GRAY,
        Align::Center,
    );
    frame.fill_rect(72, 41, 96, 3, GOLD);
    draw_text(
        frame,
        &fonts::ZEN_MEDIUM_20,
        truncate(model.layer_name, 18),
        120,
        49,
        TEXT,
        Align::Center,
    );

    let mut time = heapless::String::<8>::new();
    match (model.hours, model.minutes) {
        (Some(h), Some(m)) => {
            let _ = core::fmt::write(&mut time, format_args!("{h:02}:{m:02}"));
        }
        _ => {
            let _ = time.push_str("SM:62");
        }
    }
    draw_text(
        frame,
        &fonts::UNBOUNDED_48,
        time.as_str(),
        120,
        124,
        TEXT,
        Align::Center,
    );

    if !model.media_title.is_empty() || !model.media_artist.is_empty() {
        draw_text(
            frame,
            &fonts::ZEN_MEDIUM_20,
            truncate(model.media_title, 26),
            120,
            186,
            TEXT,
            Align::Center,
        );
        if !model.media_artist.is_empty() {
            draw_text(
                frame,
                &fonts::ZEN_REGULAR_20,
                truncate(model.media_artist, 28),
                120,
                212,
                GRAY,
                Align::Center,
            );
        }
    }

    if let Some(lang) = model.language {
        draw_text(frame, &fonts::ZEN_MEDIUM_20, lang, 180, 243, TEXT, Align::Right);
    }
}

pub struct PlayerModel<'a> {
    pub layer: u8,
    pub layer_name: &'a str,
    pub title: &'a str,
    pub artist: &'a str,
    pub language: Option<&'a str>,
}

pub fn draw_player(frame: &mut Frame, model: &PlayerModel<'_>) {
    let mut buf = heapless::String::<24>::new();
    let _ = core::fmt::write(&mut buf, format_args!("LAYER / {}", model.layer));
    draw_text(
        frame,
        &fonts::ZEN_REGULAR_20,
        buf.as_str(),
        120,
        17,
        GRAY,
        Align::Center,
    );
    draw_text(
        frame,
        &fonts::ZEN_MEDIUM_20,
        truncate(model.layer_name, 18),
        120,
        49,
        TEXT,
        Align::Center,
    );
    draw_text(
        frame,
        &fonts::ZEN_BOLD_24,
        truncate(model.title, 26),
        20,
        64,
        TEXT,
        Align::Left,
    );
    draw_text(
        frame,
        &fonts::ZEN_REGULAR_20,
        truncate(model.artist, 28),
        20,
        149,
        TEXT,
        Align::Left,
    );
    draw_text(
        frame,
        &fonts::ZEN_MEDIUM_20,
        "--:-- / --:--",
        220,
        202,
        OLIVE,
        Align::Right,
    );
    if let Some(lang) = model.language {
        draw_text(frame, &fonts::ZEN_MEDIUM_20, lang, 180, 243, TEXT, Align::Right);
    }
}

pub fn draw_keymap(frame: &mut Frame, pressed: &[bool; 62], center: Option<usize>) {
    let pressed_key = center.unwrap_or(30);
    let (row, col) = LAYOUT[pressed_key];
    let top_row = row.saturating_sub(1).min(7);
    let left_col = col.saturating_sub(1).min(4);

    for wr in 0..3u8 {
        let actual_row = top_row + wr;
        for wc in 0..3u8 {
            let actual_col = left_col + wc;
            let Some(i) = index_of(actual_row, actual_col) else {
                continue;
            };
            let x = (10 + wc as u16 * 75) as u16;
            let y = (30 + wr as u16 * 75) as u16;
            let active = pressed[i];
            if active {
                frame.fill_rect(x, y, 69, 69, GOLD);
            } else {
                frame.fill_rect(x, y, 69, 69, BG);
                frame.fill_rect(x, y, 69, 1, OLIVE);
                frame.fill_rect(x, y + 68, 69, 1, OLIVE);
                frame.fill_rect(x, y, 1, 69, OLIVE);
                frame.fill_rect(x + 68, y, 1, 69, OLIVE);
            }
            let color = if active { BG } else { OLIVE };
            let label = KEY_LABELS[i];
            let font = &fonts::ZEN_MEDIUM_28;
            let w = text_width(font, label);
            let tx = x as i32 + (69 - w) / 2;
            let ty = y as i32 + (69 - font.line_height as i32) / 2;
            draw_text(frame, font, label, tx as u16, ty as u16, color, Align::Left);
        }
    }
}
