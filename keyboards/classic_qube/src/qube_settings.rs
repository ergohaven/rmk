//! Qube-local display settings appended to the existing board settings record.
//! No global storage schema, Cargo features, split packets or half-board hooks change.
#[allow(dead_code)]
#[path = "../../common/qube_profiles.rs"]
mod profiles;
#[path = "../../common/qube_display_settings.rs"]
pub(crate) mod qube_display_settings;
const DISPLAY_DEFAULTS: [u8; 3] = profiles::CLASSIC_SCREEN.default_settings;
pub(crate) static DISPLAY: qube_display_settings::DisplaySettings =
    qube_display_settings::DisplaySettings::new(DISPLAY_DEFAULTS);
use rmk::config::{VialDeviceSettings, VialDeviceSettingsData};

#[cfg(classic_encoder_settings)]
const BASE: VialDeviceSettings<'static> = crate::encoder_device_settings::vial_device_settings();
#[cfg(velvet_pointing)]
const BASE: VialDeviceSettings<'static> = crate::velvet_device_settings::vial_device_settings();
#[cfg(not(any(classic_encoder_settings, velvet_pointing)))]
const BASE: VialDeviceSettings<'static> = crate::layer_names::vial_device_settings();

const KEYS: [u16; BASE.setting_keys.len() + 3] = {
    let mut keys = [0; BASE.setting_keys.len() + 3];
    let mut i = 0;
    while i < BASE.setting_keys.len() {
        keys[i] = BASE.setting_keys[i];
        i += 1;
    }
    keys[i] = 336;
    keys[i + 1] = 337;
    keys[i + 2] = 338;
    // Cursor-based discovery uses the last returned QSID, not a row offset.
    // Encoder owners already advertise 340..351, so the combined table must stay sorted.
    let mut end = keys.len();
    while end > 1 {
        let mut j = 1;
        while j < end {
            if keys[j - 1] > keys[j] {
                let previous = keys[j - 1];
                keys[j - 1] = keys[j];
                keys[j] = previous;
            }
            j += 1;
        }
        end -= 1;
    }
    keys
};
const MARKER: u8 = 0xD6;

pub async fn wait_backlight_changed() {
    DISPLAY.wait_backlight_changed().await;
}
pub async fn wait_display_changed() {
    DISPLAY.wait_display_changed().await;
}

pub const fn vial_device_settings() -> VialDeviceSettings<'static> {
    VialDeviceSettings {
        setting_keys: &KEYS,
        get_setting,
        set_setting,
        serialize,
        deserialize,
        on_keymap_loaded: BASE.on_keymap_loaded,
    }
}

pub fn snapshot() -> [u8; 3] {
    DISPLAY.snapshot()
}

fn get_setting(qsid: u16, out: &mut [u8]) -> Option<usize> {
    if (336..=338).contains(&qsid) {
        DISPLAY.get(qsid, out)
    } else {
        (BASE.get_setting)(qsid, out)
    }
}

fn set_setting(qsid: u16, value: &[u8]) -> bool {
    if (336..=338).contains(&qsid) {
        DISPLAY.set(qsid, value)
    } else {
        (BASE.set_setting)(qsid, value)
    }
}

fn serialize() -> VialDeviceSettingsData {
    let mut data = (BASE.serialize)();
    let offset = usize::from(data.len);
    // Largest existing owner is Velvet: 210 + 11 + 3 == 224.
    assert!(offset + 3 <= data.data.len());
    let [brightness, background, large] = snapshot();
    data.data[offset..offset + 3].copy_from_slice(&[MARKER, brightness, background | (large << 1)]);
    data.len += 3;
    data
}

fn deserialize(bytes: &[u8]) {
    (BASE.deserialize)(bytes);
    let offset = usize::from((BASE.serialize)().len);
    let values = if bytes.len() == offset + 3 && bytes[offset] == MARKER {
        [bytes[offset + 1], bytes[offset + 2] & 1, (bytes[offset + 2] >> 1) & 1]
    } else {
        DISPLAY_DEFAULTS
    };
    DISPLAY.restore(values);
}
