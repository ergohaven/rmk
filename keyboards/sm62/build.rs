use std::env;
use std::io::Read;
use std::fs;
use std::path::{Path, PathBuf};

use const_gen::*;
use xz2::read::XzEncoder;

struct Font {
    bitmap: Vec<u8>,
    glyphs: Vec<(u16, u16, u16, u16, i16, i16)>, // bitmap_index, adv_w, box_w, box_h, ofs_x, ofs_y
    line_height: u16,
    base_line: u16,
    map: Vec<(u16, u8)>, // sorted by unicode
}

fn find_block(content: &str, marker: &str) -> Option<(usize, usize)> {
    let i = content.find(marker)?;
    let start = content[i..].find('{').map(|j| i + j + 1)?;
    let end = content[start..].find("};").map(|j| start + j)?;
    Some((start, end))
}

fn parse_array_ints(content: &str, name: &str) -> Vec<u16> {
    let pat = format!("{}[]", name);
    let Some((s, e)) = find_block(content, &pat) else { return Vec::new() };
    let mut out = Vec::new();
    let body = &content[s..e];
    let mut cur = String::new();
    for (idx, c) in body.chars().enumerate() {
        if c.is_ascii_hexdigit() || c == 'x' || c == 'X' {
            cur.push(c);
        } else {
            if !cur.is_empty() {
                let t = cur.to_ascii_uppercase();
                if t.len() > 1 && t.starts_with("0X") {
                    if let Ok(v) = u16::from_str_radix(&t[2..], 16) { out.push(v); }
                } else if !t.is_empty() && t.chars().all(|c| c.is_ascii_digit()) {
                    if let Ok(v) = t.parse::<u16>() { out.push(v); }
                }
                cur.clear();
            }
        }
        let _ = idx;
    }
    if !cur.is_empty() {
        let t = cur.to_ascii_uppercase();
        if t.len() > 1 && t.starts_with("0X") {
            if let Ok(v) = u16::from_str_radix(&t[2..], 16) { out.push(v); }
        } else if t.chars().all(|c| c.is_ascii_digit()) {
            if let Ok(v) = t.parse::<u16>() { out.push(v); }
        }
    }
    out
}

fn parse_font(path: &Path) -> Font {
    let content = fs::read_to_string(path).unwrap_or_else(|e| panic!("Cannot read {}: {e}", path.display()));

    let line_height: u16 = content.split(".line_height = ").nth(1).and_then(|r| r.split(',').next()).and_then(|v| v.trim().parse().ok()).unwrap();
    let base_line: u16 = content.split(".base_line = ").nth(1).and_then(|r| r.split(',').next()).and_then(|v| v.trim().parse().ok()).unwrap();

    // glyph bitmap: hex bytes between `glyph_bitmap[] = {` and `};`
    let (bs, be) = find_block(&content, "glyph_bitmap[]").unwrap();
    let mut bitmap = Vec::new();
    for tok in content[bs..be].split(|c: char| !(c.is_ascii_hexdigit() || c == 'x')) {
        let t = tok.to_ascii_uppercase();
        if t.len() >= 3 && t.starts_with("0X") {
            bitmap.push(u8::from_str_radix(&t[2..], 16).unwrap());
        }
    }

    // glyph dsc
    let (gs, ge) = find_block(&content, "glyph_dsc[]").unwrap();
    let mut glyphs = Vec::new();
    for chunk in content[gs..ge].split('{') {
        if !chunk.contains(".adv_w") { continue; }
        let mut bitmap_index: u16 = 0;
        let mut adv_w: u16 = 0;
        let mut box_w: u16 = 0;
        let mut box_h: u16 = 0;
        let mut ofs_x: i16 = 0;
        let mut ofs_y: i16 = 0;
        for field in chunk.split(',') {
            let f = field.trim();
            if let Some(rest) = f.strip_prefix(".bitmap_index = ") { bitmap_index = parse_num(rest); }
            else if let Some(rest) = f.strip_prefix(".adv_w = ") { adv_w = parse_num(rest); }
            else if let Some(rest) = f.strip_prefix(".box_w = ") { box_w = parse_num(rest); }
            else if let Some(rest) = f.strip_prefix(".box_h = ") { box_h = parse_num(rest); }
            else if let Some(rest) = f.strip_prefix(".ofs_x = ") { ofs_x = parse_num(rest); }
            else if let Some(rest) = f.strip_prefix(".ofs_y = ") { ofs_y = parse_num(rest); }
        }
        glyphs.push((bitmap_index, adv_w, box_w, box_h, ofs_x, ofs_y));
    }

    // cmaps
    let (cs, ce) = find_block(&content, "cmaps[]").unwrap();
    let mut map = Vec::new();
    for chunk in content[cs..ce].split('{') {
        if !chunk.contains(".range_start") { continue; }
        let mut range_start: u16 = 0;
        let mut range_length: u16 = 0;
        let mut glyph_id_start: u8 = 0;
        let mut cmap_type = 0u16;
        let mut unicode_list_name = String::new();
        let mut glyph_id_ofs_list_name = String::new();
        for field in chunk.split(',') {
            let f = field.trim();
            if let Some(v) = f.strip_prefix(".range_start = ") { range_start = v.trim().parse().unwrap(); }
            else if let Some(v) = f.strip_prefix(".range_length = ") { range_length = v.trim().parse().unwrap(); }
            else if let Some(v) = f.strip_prefix(".glyph_id_start = ") { glyph_id_start = v.trim().parse().unwrap(); }
            else if let Some(v) = f.strip_prefix(".type = ") {
                let v = v.trim();
                cmap_type = if v.contains("FORMAT0_TINY") { 1 } else if v.contains("FORMAT0_FULL") { 2 } else if v.contains("SPARSE_TINY") { 3 } else { 0 };
            } else if let Some(v) = f.strip_prefix(".unicode_list = ") { unicode_list_name = v.trim().to_string(); }
            else if let Some(v) = f.strip_prefix(".glyph_id_ofs_list = ") { glyph_id_ofs_list_name = v.trim().to_string(); }
        }
        match cmap_type {
            1 => {
                for rcp in 0..range_length {
                    map.push((range_start + rcp, glyph_id_start + rcp as u8));
                }
            }
            2 => {
                let ofs = parse_array_ints(&content, &glyph_id_ofs_list_name);
                for (rcp, &o) in ofs.iter().enumerate() {
                    map.push((range_start + rcp as u16, glyph_id_start + o as u8));
                }
            }
            3 => {
                let list = parse_array_ints(&content, &unicode_list_name);
                for (i, &rcp) in list.iter().enumerate() {
                    map.push((range_start + rcp, glyph_id_start + i as u8));
                }
            }
            _ => {}
        }
    }
    map.sort_unstable_by_key(|&(u, _)| u);

    Font { bitmap, glyphs, line_height, base_line, map }
}

fn parse_logo(path: &Path) -> (u16, u16, Vec<u16>) {
    let content = fs::read_to_string(path).unwrap();
    let (bs, be) = find_block(&content, "logo_data[]").unwrap();
    let mut rgb = Vec::new();
    for tok in content[bs..be].split(|c: char| !(c.is_ascii_hexdigit() || c == 'x')) {
        let t = tok.to_ascii_uppercase();
        if t.len() >= 3 && t.starts_with("0X") {
            rgb.push(u8::from_str_radix(&t[2..], 16).unwrap());
        }
    }
    assert!(rgb.len() % 3 == 0);
    let w = 144u16;
    let h = rgb.len() as u32 / 3 / w as u32;
    let mut out = Vec::with_capacity(w as usize * h as usize);
    for px in rgb.chunks(3) {
        let r = px[0] as u16;
        let g = px[1] as u16;
        let b = px[2] as u16;
        out.push(((r >> 3) << 11) | ((g >> 2) << 5) | (b >> 3));
    }
    (w, h as u16, out)
}

fn main() {
    let keyboard_path = std::env::var_os("KEYBOARD_TOML_PATH").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("keyboard.toml"));
    println!("cargo:rerun-if-env-changed=KEYBOARD_TOML_PATH");
    println!("cargo:rerun-if-changed={}", keyboard_path.display());
    println!("cargo:rerun-if-changed=memory.x");
    println!("cargo:rerun-if-changed=board_def.json");

    let home = std::env::var("HOME").unwrap_or_default();
    let font_dir = std::env::var_os("SM62_FONTS_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(format!("{home}/projects/vial-qmk/keyboards/ergohaven/macropad")));
    let logo_path = font_dir.parent().unwrap().join("sm62/assets/sm62_logo.c");

    let mut fonts_code = String::new();
    for (name, file) in [
        ("UNBOUNDED_48", "sm62_font_unbounded_48.c"),
        ("UNBOUNDED_16", "sm62_font_unbounded_16.c"),
        ("ZEN_BOLD_24", "sm62_font_zen_bold_24.c"),
        ("ZEN_MEDIUM_16", "sm62_font_zen_medium_16.c"),
        ("ZEN_MEDIUM_20", "sm62_font_zen_medium_20.c"),
        ("ZEN_MEDIUM_28", "sm62_font_zen_medium_28.c"),
        ("ZEN_REGULAR_20", "sm62_font_zen_regular_20.c"),
    ] {
        let font = parse_font(&font_dir.join(file));
        let hex = |b: &[u8]| b.iter().map(|x| format!("0x{:02X}", x)).collect::<Vec<_>>().join(",");
        fonts_code.push_str(&format!("pub static {name}_BITMAP: &[u8] = &[{}];\n", hex(&font.bitmap)));
        fonts_code.push_str(&format!("pub static {name}_GLYPHS: &[FontGlyph] = &[\n"));
        for g in &font.glyphs {
            fonts_code.push_str(&format!("    FontGlyph {{ bitmap_index: {}, adv_w: {}, box_w: {}, box_h: {}, ofs_x: {}, ofs_y: {} }},\n", g.0, g.1, g.2, g.3, g.4, g.5));
        }
        fonts_code.push_str("];\n");
        fonts_code.push_str(&format!("pub static {name}_MAP: &[(u16, u8)] = &[\n"));
        for (u, id) in &font.map {
            fonts_code.push_str(&format!("    ({u}, {id}),\n"));
        }
        fonts_code.push_str(&format!("];\n"));
        fonts_code.push_str(&format!("pub static {name}: Font = Font {{ line_height: {}, base_line: {}, bitmap: {name}_BITMAP, glyphs: {name}_GLYPHS, map: {name}_MAP }};\n\n", font.line_height, font.base_line));
    }

    let fonts_rs = format!(
        "// Generated by build.rs from QMK LVGL font tables. Do not edit.\n\
         #[derive(Clone, Copy)]\n\
         pub struct FontGlyph {{ pub bitmap_index: u16, pub adv_w: u16, pub box_w: u16, pub box_h: u16, pub ofs_x: i16, pub ofs_y: i16 }}\n\
         pub struct Font {{ pub line_height: u16, pub base_line: u16, pub bitmap: &'static [u8], pub glyphs: &'static [FontGlyph], pub map: &'static [(u16, u8)] }}\n\
         impl Font {{\n\
         pub fn glyph(&self, c: char) -> Option<(&FontGlyph, u8)> {{\n\
         let u = c as u16;\n\
         let i = self.map.binary_search_by_key(&u, |&(u, _)| u).ok()?;\n\
         let glyph_id = self.map[i].1;\n\
         self.glyphs.get(glyph_id as usize).map(|g| (g, glyph_id))\n\
         }}\n\
         pub fn advance(&self, g: &FontGlyph) -> i32 {{ ((g.adv_w + 8) >> 4).into() }}\n\
         }}\n\n\
         {}",
        fonts_code
    );

    let (lw, lh, rgb565) = parse_logo(&logo_path);
    let mut logo_code = format!("pub const SHIP_W: u16 = {lw};\npub const SHIP_H: u16 = {lh};\npub static SHIP: &[u16] = &[\n");
    let mut i = 0;
    while i < rgb565.len() {
        let n = 20usize.min(rgb565.len() - i);
        logo_code.push_str(&rgb565[i..i + n].iter().map(|v| format!("0x{:04X}", v)).collect::<Vec<_>>().join(","));
        logo_code.push_str(",\n");
        i += n;
    }
    logo_code.push_str("];\n");

    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    fs::write(out.join("fonts.rs"), fonts_rs).unwrap();
    fs::write(out.join("ship.rs"), logo_code).unwrap();

    fs::write(out.join("memory.x"), fs::read("memory.x").unwrap()).unwrap();
    println!("cargo:rustc-link-search={}", out.display());

    // ---- vial board definition ----
    let contents = fs::read_to_string("board_def.json").unwrap();
    let keyboard_id: Vec<u8> = vec![0x11, 0x41, 0xE1, 0x16, 0xD8, 0x0E, 0x2E, 0xB2];
    let compressed = {
        let mut buf = Vec::new();
        XzEncoder::new(contents.as_bytes(), 6).read_to_end(&mut buf).unwrap();
        buf
    };
    let const_declarations = [
        const_declaration!(pub VIAL_KEYBOARD_DEF = compressed),
        const_declaration!(pub VIAL_KEYBOARD_ID = keyboard_id),
    ].map(|s| "#[allow(clippy::redundant_static_lifetimes)]\n".to_owned() + s.as_str()).join("\n");
    fs::write(out.join("config_generated.rs"), const_declarations).unwrap();
    println!("cargo:rustc-env=RMK_VIAL_DEVICE_SETTINGS_FN=crate::settings::vial_device_settings");
    println!("cargo:rustc-env=RMK_FIRMWARE_VERSION=0.1.0");
    println!("cargo:rustc-env=RMK_FIRMWARE_VERSION_BCD=0x0100");

    println!("cargo:rustc-link-arg=--nmagic");
    println!("cargo:rustc-link-arg=-Tlink.x");
    println!("cargo:rustc-link-arg=-Tdefmt.x");
}

fn parse_num<T: std::str::FromStr>(rest: &str) -> T
where
    <T as std::str::FromStr>::Err: core::fmt::Debug,
{
    let end = rest.find(|c: char| c == '}' || c == '/').unwrap_or(rest.len());
    rest[..end].trim().parse().unwrap()
}
