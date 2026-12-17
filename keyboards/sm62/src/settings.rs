// SM62 device settings: which screen shows on each half + keymap overlay hold.

use portable_atomic::{AtomicU8, AtomicU16, Ordering};
use rmk::config::{VialDeviceSettings, VialDeviceSettingsData};

pub const MODE_CLOCK: u8 = 0;
pub const MODE_PLAYER: u8 = 1;
pub const MODE_SHIP: u8 = 2;
pub const MODE_KEYMAP: u8 = 3;

// Ids bumped so stale stored values (e.g. right=ship) are ignored and the
// new clock defaults apply on already-configured halves.
pub const SETTING_KEY_LEFT: u16 = 200;
pub const SETTING_KEY_RIGHT: u16 = 201;
pub const SETTING_KEY_SHIP: u16 = 202;
pub const SETTING_KEY_HOLD: u16 = 203;

const DEFAULT_LEFT: u8 = MODE_CLOCK;
// Clock everywhere by default: ship/orbit on the central half starves the
// split link even with bounded render CPU; ship stays available as an opt-in.
const DEFAULT_RIGHT: u8 = MODE_CLOCK;
const DEFAULT_SHIP: u8 = 1;
const DEFAULT_HOLD_MS: u16 = 350;

pub const SETTING_KEYS: [u16; 4] = [SETTING_KEY_LEFT, SETTING_KEY_RIGHT, SETTING_KEY_SHIP, SETTING_KEY_HOLD];

static LEFT_MODE: AtomicU8 = AtomicU8::new(DEFAULT_LEFT);
static RIGHT_MODE: AtomicU8 = AtomicU8::new(DEFAULT_RIGHT);
static SHIP_ENABLED: AtomicU8 = AtomicU8::new(DEFAULT_SHIP);
static HOLD_MS: AtomicU16 = AtomicU16::new(DEFAULT_HOLD_MS);

pub fn left_mode() -> u8 {
    LEFT_MODE.load(Ordering::Relaxed)
}
pub fn right_mode() -> u8 {
    RIGHT_MODE.load(Ordering::Relaxed)
}
pub fn mode_for(is_right: bool) -> u8 {
    if is_right {
        RIGHT_MODE.load(Ordering::Relaxed)
    } else {
        LEFT_MODE.load(Ordering::Relaxed)
    }
}
pub fn ship_enabled() -> bool {
    SHIP_ENABLED.load(Ordering::Relaxed) != 0
}
pub fn hold_ms() -> u16 {
    HOLD_MS.load(Ordering::Relaxed)
}

pub const fn vial_device_settings() -> VialDeviceSettings<'static> {
    VialDeviceSettings {
        setting_keys: &SETTING_KEYS,
        get_setting,
        set_setting,
        serialize,
        deserialize,
        on_keymap_loaded: None,
    }
}

fn get_setting(qsid: u16, out: &mut [u8]) -> Option<usize> {
    match qsid {
        SETTING_KEY_LEFT => {
            if out.is_empty() {
                return None;
            }
            out[0] = LEFT_MODE.load(Ordering::Relaxed);
            Some(1)
        }
        SETTING_KEY_RIGHT => {
            if out.is_empty() {
                return None;
            }
            out[0] = RIGHT_MODE.load(Ordering::Relaxed);
            Some(1)
        }
        SETTING_KEY_SHIP => {
            if out.is_empty() {
                return None;
            }
            out[0] = SHIP_ENABLED.load(Ordering::Relaxed);
            Some(1)
        }
        SETTING_KEY_HOLD => {
            let ms = HOLD_MS.load(Ordering::Relaxed);
            if out.len() >= 2 {
                out[0] = (ms >> 8) as u8;
                out[1] = ms as u8;
                Some(2)
            } else {
                out[0] = ms as u8;
                Some(1)
            }
        }
        _ => None,
    }
}

fn set_setting(qsid: u16, value: &[u8]) -> bool {
    match qsid {
        SETTING_KEY_LEFT => {
            let Some(&m) = value.first() else { return false };
            if m > MODE_KEYMAP {
                return false;
            }
            LEFT_MODE.store(m, Ordering::Relaxed);
            true
        }
        SETTING_KEY_RIGHT => {
            let Some(&m) = value.first() else { return false };
            if m > MODE_KEYMAP {
                return false;
            }
            RIGHT_MODE.store(m, Ordering::Relaxed);
            true
        }
        SETTING_KEY_SHIP => {
            let Some(&on) = value.first() else { return false };
            SHIP_ENABLED.store(on & 1, Ordering::Relaxed);
            true
        }
        SETTING_KEY_HOLD => {
            if value.is_empty() {
                return false;
            }
            let ms = if value.len() >= 2 {
                ((value[0] as u16) << 8) | value[1] as u16
            } else {
                value[0] as u16
            };
            HOLD_MS.store(ms.clamp(0, 10_000), Ordering::Relaxed);
            true
        }
        _ => false,
    }
}

// Magic + format version: the storage partition is shared with older SM62
// builds of other projects, and their blobs must not be misread as modes.
const SETTINGS_MAGIC: [u8; 4] = *b"SM62";
const SETTINGS_VERSION: u8 = 1;

fn serialize() -> VialDeviceSettingsData {
    let mut data = [0u8; 224];
    data[0] = SETTINGS_MAGIC[0];
    data[1] = SETTINGS_MAGIC[1];
    data[2] = SETTINGS_MAGIC[2];
    data[3] = SETTINGS_MAGIC[3];
    data[4] = SETTINGS_VERSION;
    data[5] = LEFT_MODE.load(Ordering::Relaxed);
    data[6] = RIGHT_MODE.load(Ordering::Relaxed);
    data[7] = SHIP_ENABLED.load(Ordering::Relaxed);
    let ms = HOLD_MS.load(Ordering::Relaxed);
    data[8] = (ms >> 8) as u8;
    data[9] = ms as u8;
    VialDeviceSettingsData { len: 10, data }
}

fn deserialize(bytes: &[u8]) {
    if bytes.len() < 10 || bytes[0..4] != SETTINGS_MAGIC || bytes[4] != SETTINGS_VERSION {
        // Unknown or stale blob: keep the compile-time defaults.
        return;
    }
    LEFT_MODE.store(bytes[5].min(MODE_KEYMAP), Ordering::Relaxed);
    RIGHT_MODE.store(bytes[6].min(MODE_KEYMAP), Ordering::Relaxed);
    SHIP_ENABLED.store(bytes[7] & 1, Ordering::Relaxed);
    HOLD_MS.store(((bytes[8] as u16) << 8) | bytes[9] as u16, Ordering::Relaxed);
}
