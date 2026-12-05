//! This build script chooses the Qube or half-board memory layout and writes it
//! as `memory.x` into a directory where the linker can always find it at build time.
//! For many projects this is optional, as the linker always searches the
//! project root directory -- wherever `Cargo.toml` is. However, if you
//! are using a workspace or have a more complicated build setup, this
//! build script becomes required. Additionally, by requesting that
//! Cargo re-run the build script whenever the memory files are changed,
//! updating those files ensures a rebuild of the application with the
//! new memory settings.
//!
//! The build script also sets the linker flags to tell it which link script to use.

#[path = "../common/factory_layout.rs"]
mod factory_layout;
#[path = "../common/qube_profiles.rs"]
mod qube_profiles;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::{env, fs};

use const_gen::*;
use xz2::read::XzEncoder;

fn main() {
    let vial_path = configured_path("VIAL_JSON_PATH", "vial.json");
    let keyboard_path = configured_path("KEYBOARD_TOML_PATH", "keyboard.toml");

    println!("cargo:rerun-if-env-changed=VIAL_JSON_PATH");
    println!("cargo:rerun-if-env-changed=KEYBOARD_TOML_PATH");
    println!("cargo:rerun-if-changed={}", vial_path.display());
    println!("cargo:rerun-if-changed={}", keyboard_path.display());
    println!("cargo:rerun-if-changed=memory_halves.x");
    println!("cargo:rerun-if-changed=memory_qube.x");
    println!("cargo:rustc-check-cfg=cfg(velvet_pointing)");
    println!("cargo:rustc-check-cfg=cfg(classic_encoder_settings)");
    println!("cargo:rustc-check-cfg=cfg(k03_qube_global)");
    println!("cargo:rustc-check-cfg=cfg(imperial_qube_global)");
    println!("cargo:rustc-check-cfg=cfg(velvet_qube_static_keymap)");

    // Put `memory.x` in our output directory and ensure it's
    // on the linker search path.
    let out = &PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let keyboard_path = factory_layout::generate(&keyboard_path, out);
    let product_id = generate_vial_config(&vial_path);
    println!("cargo:rerun-if-changed=../common/qube_profiles.rs");
    println!("cargo:rustc-check-cfg=cfg(qube_static_keymap)");
    println!("cargo:rustc-check-cfg=cfg(qube_k04_screen)");
    if env::var_os("CARGO_FEATURE_QUBE").is_some() {
        let profile = qube_profiles::lookup(product_id).expect("Qube profile");
        if profile.screen.unicode {
            println!("cargo:rustc-cfg=qube_k04_screen");
        }
        if profile.static_keymap {
            println!("cargo:rustc-cfg=qube_static_keymap");
        }
    }
    if product_id == 0x0070 && env::var_os("CARGO_FEATURE_QUBE").is_some() {
        println!("cargo:rustc-cfg=k03_qube_global");
        // Change only this dongle's product string, before the board macro resolves
        // DeviceConfig. VID/PID, serial generation, split identity and storage stay intact.
        let original = qube_factory_layout(&fs::read_to_string(&keyboard_path).unwrap());
        assert_eq!(original.matches("product_name = \"K:03\"").count(), 1);
        let generated = out.join("keyboard_k03_qube.toml");
        fs::write(
            &generated,
            original.replace("product_name = \"K:03\"", "product_name = \"K03 (Qube)\""),
        )
        .unwrap();
        println!("cargo:rustc-env=KEYBOARD_TOML_PATH={}", generated.display());
    }
    if product_id == 0x0044 && env::var_os("CARGO_FEATURE_QUBE").is_some() {
        println!("cargo:rustc-cfg=imperial_qube_global");
        let original = qube_factory_layout(&fs::read_to_string(&keyboard_path).unwrap());
        assert_eq!(original.matches("product_name = \"Imperial44\"").count(), 1);
        let generated = out.join("keyboard_imperial_qube.toml");
        fs::write(
            &generated,
            original.replace("product_name = \"Imperial44\"", "product_name = \"Imperial44(Qube)\""),
        )
        .unwrap();
        println!("cargo:rustc-env=KEYBOARD_TOML_PATH={}", generated.display());
    }
    if matches!(product_id, 0x0036 | 0x00BE) && env::var_os("CARGO_FEATURE_QUBE").is_some() {
        if product_id == 0x00BE {
            println!("cargo:rustc-cfg=velvet_qube_static_keymap");
        }
        let (base, caption) = if product_id == 0x0036 {
            ("OP36", "OP36 (Qube)")
        } else {
            ("Velvet", "Velvet (Qube)")
        };
        let original = qube_factory_layout(&fs::read_to_string(&keyboard_path).unwrap());
        let old = format!("product_name = \"{base}\"");
        let new = format!("product_name = \"{caption}\"");
        assert_eq!(original.matches(&old).count(), 1);
        let generated = out.join("keyboard_named_qube.toml");
        let named = original.replace(&old, &new);
        let named = if product_id == 0x00BE {
            assert_eq!(named.matches("action.subs = 3").count(), 1);
            named.replace("action.subs = 3", "action.subs = 4")
        } else {
            named
        };
        fs::write(&generated, named).unwrap();
        println!("cargo:rustc-env=KEYBOARD_TOML_PATH={}", generated.display());
    }
    let encoder_profile = matches!(product_id, 0x0044 | 0x0070);
    let (version, version_bcd) = if encoder_profile {
        println!("cargo:rustc-cfg=classic_encoder_settings");
        ("0.4.0", "0x0400")
    } else {
        ("0.4.0", "0x0400")
    };
    println!("cargo:rustc-env=RMK_FIRMWARE_VERSION={version}");
    println!("cargo:rustc-env=RMK_FIRMWARE_VERSION_BCD={version_bcd}");
    let settings_fn = if env::var_os("CARGO_FEATURE_QUBE").is_some() {
        "crate::qube_settings::vial_device_settings"
    } else if encoder_profile {
        "crate::encoder_device_settings::vial_device_settings"
    } else if product_id == 0x00BE {
        "crate::velvet_device_settings::vial_device_settings"
    } else {
        "crate::layer_names::vial_device_settings"
    };
    println!("cargo:rustc-env=RMK_VIAL_DEVICE_SETTINGS_FN={settings_fn}");
    generate_qube_profile(product_id, out);

    let memory = if env::var_os("CARGO_FEATURE_QUBE").is_some() {
        include_bytes!("memory_qube.x").as_slice()
    } else {
        include_bytes!("memory_halves.x").as_slice()
    };
    File::create(out.join("memory.x")).unwrap().write_all(memory).unwrap();
    println!("cargo:rustc-link-search={}", out.display());

    // By default, Cargo will re-run a build script whenever
    // any file in the project changes. By specifying the memory files
    // here, we ensure the build script is only re-run when
    // the linker memory layouts are changed.
    // Specify linker arguments.

    // `--nmagic` is required if memory section addresses are not aligned to 0x10000,
    // for example the FLASH and RAM sections in your `memory.x`.
    // See https://github.com/rust-embedded/cortex-m-quickstart/pull/95
    println!("cargo:rustc-link-arg=--nmagic");

    // Set the linker script to the one provided by cortex-m-rt.
    println!("cargo:rustc-link-arg=-Tlink.x");

    // Set the extra linker script from defmt
    println!("cargo:rustc-link-arg=-Tdefmt.x");

    // Use flip-link overflow check: https://github.com/knurling-rs/flip-link
    println!("cargo:rustc-linker=flip-link");
}

// Only generated dongle inputs change: shared half/standalone factory maps stay intact.
// Adjust output controls are unassigned, not transparent. Do not restore
// USER37/38 or the former Switch Output (User8) replacement on these dongles.
fn qube_factory_layout(source: &str) -> String {
    assert_eq!(source.matches("User37").count(), 1);
    assert_eq!(source.matches("User38").count(), 1);
    source.replace("User37", "No").replace("User38", "No")
}

fn configured_path(variable: &str, default: &str) -> PathBuf {
    env::var_os(variable)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(default))
}

fn generate_vial_config(vial_path: &Path) -> u16 {
    // Generated vial config file
    let out_file = Path::new(&env::var_os("OUT_DIR").unwrap()).join("config_generated.rs");

    let mut content = String::new();
    match File::open(vial_path) {
        Ok(mut file) => {
            file.read_to_string(&mut content)
                .unwrap_or_else(|e| panic!("Cannot read {}: {e}", vial_path.display()));
        }
        Err(e) => panic!("Cannot find {}: {e}", vial_path.display()),
    };

    let mut parsed = json::parse(&content).unwrap_or_else(|e| panic!("Cannot parse {}: {e}", vial_path.display()));
    let product_id = parsed["productId"]
        .as_str()
        .and_then(|value| value.strip_prefix("0x").or_else(|| value.strip_prefix("0X")))
        .and_then(|value| u16::from_str_radix(value, 16).ok())
        .unwrap_or_else(|| panic!("{} productId must be a hexadecimal string", vial_path.display()));
    match product_id {
        0x0036 | 0x0044 | 0x0070 | 0x00BE => {}
        _ => panic!("Unsupported Ergohaven Qube productId: 0x{product_id:04X}"),
    }

    if !parsed.has_key("entropy") {
        parsed.insert("entropy", json::object! {}).unwrap();
    }
    parsed["firmware"].insert("name", "RMK").unwrap();
    let mut firmware_update = json::object! {};
    firmware_update.insert("asset", qube_release_asset(product_id)).unwrap();
    parsed["entropy"].insert("firmwareUpdate", firmware_update).unwrap();
    parsed["entropy"]["liveFeatures"] = json::array!["time", "media"];
    parsed["entropy"]["batteryHalves"] = true.into();
    // Advertise only on the dongle, never on the descriptor-sharing halves.
    if env::var_os("CARGO_FEATURE_QUBE").is_some() {
        if !parsed.has_key("settings") {
            parsed["settings"] = json::array![];
        }
        parsed["settings"]
            .push(json::object! {
                "name": "Qube display",
                "fields": [
                    {"type": "integer", "title": "Display brightness", "qsid": 336, "min": 0, "max": 100, "width": 1},
                    {"type": "select", "title": "Display background", "qsid": 337, "variants": ["Black", "Blue"]},
                    {"type": "select", "title": "Display text size", "qsid": 338, "variants": ["Compact", "Large"]}
                ]
            })
            .unwrap();
    }
    if env::var_os("CARGO_FEATURE_QUBE").is_some() {
        if product_id == 0x0036 {
            parsed["name"] = "OP36 (Qube)".into();
        }
        if product_id == 0x00BE {
            parsed["name"] = "Velvet (Qube)".into();
        }
    }
    if product_id == 0x00BE && env::var_os("CARGO_FEATURE_QUBE").is_some() {
        assert_eq!(parsed["customKeycodes"].len(), 60);
        // Exact per-device advertised action capability; legacy definitions lack
        // slot60, so their picker never offers an action the old resolver ignores.
        parsed["customKeycodes"]
            .push(json::object! {
                "name": "EH_NORMAL", "shortName": "Normal\nmode", "title": "Set trackball to normal mode"
            })
            .unwrap();
        let auto = parsed["settings"]
            .members_mut()
            .find(|group| group["name"] == "Auto layer")
            .expect("Velvet auto-layer owner");
        let timeout = auto["fields"]
            .members_mut()
            .find(|field| field["qsid"].as_u16() == Some(324))
            .expect("Velvet timeout owner");
        timeout["variants"] = json::array![
            "250 ms", "500 ms", "750 ms", "1000 ms", "1250 ms", "1500 ms", "50 ms", "100 ms", "150 ms", "200 ms",
            "300 ms", "350 ms", "400 ms", "450 ms", "1750 ms", "2000 ms", "2250 ms", "2500 ms", "2750 ms", "3000 ms"
        ];
        auto["fields"]
            .push(json::object! {
                "type": "integer", "title": "Auto layer threshold", "qsid": 339,
                "width": 1, "min": 0, "max": 100
            })
            .unwrap();
        auto["fields"]
            .push(json::object! {
                "type": "boolean", "title": "Auto layer deactivate on key", "qsid": 335, "bit": 0
            })
            .unwrap();
    }
    let vial_cfg = json::stringify(parsed);
    let vial_cfg = if matches!(product_id, 0x0070 | 0x0044) && env::var_os("CARGO_FEATURE_QUBE").is_some() {
        let mut definition = json::parse(&vial_cfg).unwrap();
        definition["name"] = if product_id == 0x0070 {
            "K03 (Qube)"
        } else {
            "Imperial44 (Qube)"
        }
        .into();
        // Keep per-slot intervals. Retire only old step editors; legacy GET/SET
        // aliases remain firmware-side, but cannot create six independent values.
        for group in definition["settings"].members_mut() {
            let fields: Vec<_> = group["fields"]
                .members()
                .filter(|field| !matches!(field["qsid"].as_u16(), Some(341 | 343 | 345 | 347 | 349 | 351)))
                .cloned()
                .collect();
            group["fields"] = fields.into();
        }
        definition["settings"]
            .push(json::object! {
                "name": "Encoders",
                "fields": [{"type": "select", "title": "Encoder steps", "qsid": 352,
                    "variants": ["1", "2", "3", "4", "5", "6", "7", "8"]}]
            })
            .unwrap();
        json::stringify(definition)
    } else {
        vial_cfg
    };
    let mut keyboard_def_compressed: Vec<u8> = Vec::new();
    XzEncoder::new(vial_cfg.as_bytes(), 6)
        .read_to_end(&mut keyboard_def_compressed)
        .unwrap();

    let keyboard_id: Vec<u8> = vec![0xB9, 0xBC, 0x09, 0xB2, 0x9D, 0x37, 0x4C, 0xEA];
    let const_declarations = [
        const_declaration!(pub VIAL_KEYBOARD_DEF = keyboard_def_compressed),
        const_declaration!(pub VIAL_KEYBOARD_ID = keyboard_id),
    ]
    .map(|s| "#[allow(clippy::redundant_static_lifetimes)]\n".to_owned() + s.as_str())
    .join("\n");
    fs::write(out_file, const_declarations).unwrap();

    product_id
}

fn qube_release_asset(product_id: u16) -> &'static str {
    match product_id {
        0x0036 => "op36-qube",
        0x0044 => "imperial44-qube",
        0x0070 => "k03-qube",
        0x00BE => "velvet-qube",
        _ => unreachable!(),
    }
}

fn generate_qube_profile(product_id: u16, out: &Path) {
    let profile = qube_profiles::lookup(product_id).expect("Qube profile");
    let defaults = if product_id == 0x00BE {
        println!("cargo:rustc-cfg=velvet_pointing");
        "STANDARD_WITH_MOUSE"
    } else {
        "STANDARD_NO_MOUSE"
    };
    let mut source = format!("pub const DEFAULT_LAYER_NAMES: [&str; 16] = crate::default_layer_names::{defaults};\n");
    if profile.encoder_count > 0 {
        let count = profile.encoder_count;
        let keys: Vec<u16> = (200..216).chain(340..340 + 2 * count as u16).collect();
        source.push_str(&format!(
            "pub const ENCODER_COUNT: usize = {count};\npub const ENCODER_SETTING_KEYS: &[u16] = &{keys:?};\n"
        ));
    }
    fs::write(out.join("qube_profile_generated.rs"), source).unwrap();
}
