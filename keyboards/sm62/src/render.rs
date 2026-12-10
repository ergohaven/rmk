// Minimal glyph renderer over the generated QMK 4bpp fonts.

use crate::display::Frame;
use crate::fonts::{Font, FontGlyph};

#[derive(Clone, Copy)]
pub enum Align {
    Left,
    Center,
    Right,
}

fn glyph_width(font: &Font, g: &FontGlyph) -> i32 {
    font.advance(g)
}

pub fn text_width(font: &Font, text: &str) -> i32 {
    let mut total = 0i32;
    for ch in text.chars() {
        if let Some((g, _)) = font.glyph(ch) {
            total += glyph_width(font, g);
        } else {
            total += font.advance(&FontGlyph {
                bitmap_index: 0,
                adv_w: 8,
                box_w: 0,
                box_h: 0,
                ofs_x: 0,
                ofs_y: 0,
            });
        }
    }
    total
}

pub fn draw_text(frame: &mut Frame, font: &Font, text: &str, x: u16, y: u16, color: u16, align: Align) {
    let mut cursor = match align {
        Align::Left => x as i32,
        Align::Center => x as i32 - text_width(font, text) / 2,
        Align::Right => x as i32 - text_width(font, text),
    };
    let baseline = y as i32 + font.line_height as i32 - font.base_line as i32;
    for ch in text.chars() {
        if let Some((g, _)) = font.glyph(ch) {
            // LVGL v8 placement: label_top + (line_height - base_line) - box_h - ofs_y
            // (sign of ofs_y verified against the phenom port running on hardware).
            let glyph_top = baseline - g.box_h as i32 - g.ofs_y as i32;
            // `draw` runs once per stripe: rasterize only the glyph rows that
            // fall inside this stripe, but still advance the pen past skipped
            // glyphs so the rest of the string keeps its position.
            if let Some((y0, y1)) = frame.clip_rows(glyph_top, g.box_h as i32) {
                let col0 = cursor + g.ofs_x as i32;
                let bitmap = font.bitmap;
                let w = g.box_w as usize;
                let first_row = (y0 - glyph_top) as usize;
                let last_row = (y1 - glyph_top) as usize;
                for row in first_row..last_row {
                    for col in 0..w {
                        // QMK LVGL fonts pack 4bpp rows contiguously: no per-row
                        // byte padding, so a pixel's bit offset is (row*w+col)*4.
                        let bit = (row * w + col) * 4;
                        let off = g.bitmap_index as usize + bit / 8;
                        if off >= bitmap.len() {
                            break;
                        }
                        let byte = bitmap[off];
                        let nibble = if bit % 8 == 0 { byte >> 4 } else { byte & 0x0F };
                        if nibble == 0 {
                            continue;
                        }
                        let px = col0 + col as i32;
                        // Rows are pre-clipped to the stripe (inside the panel),
                        // only the column still needs a bounds check.
                        if px >= 0 && px < 240 {
                            frame.px(px as u16, (glyph_top + row as i32) as u16, color);
                        }
                    }
                }
            }
            cursor += glyph_width(font, g);
        } else {
            cursor += font.advance(&FontGlyph {
                bitmap_index: 0,
                adv_w: 8,
                box_w: 0,
                box_h: 0,
                ofs_x: 0,
                ofs_y: 0,
            });
        }
    }
}

pub fn truncate(text: &str, max_chars: usize) -> &str {
    let mut count = 0usize;
    for (i, ch) in text.char_indices() {
        if count >= max_chars {
            return &text[..i];
        }
        let _ = ch;
        count += 1;
    }
    text
}
