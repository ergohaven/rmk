// Shared Qube global-step owner, distinct from standalone per-slot settings.
use core::sync::atomic::{AtomicU8, Ordering};

use rmk::config::{VialDeviceSettings, VialDeviceSettingsData};
use rmk::event::{PeripheralSettingsEvent, PeripheralSettingsRefreshEvent, publish_event};
use rmk::input_device::encoder_settings::{
    EncoderSetting, apply_settings_packet, decode_storage_settings, encode_settings_packet,
};
use rmk::macros::processor;

const OFFSET: usize = crate::layer_names::SERIALIZED_LEN;
const COUNT: usize = crate::ENCODER_COUNT;
const LEN: usize = OFFSET + 2 + COUNT;
const _: () = assert!(LEN <= 224 && COUNT > 0 && COUNT <= 6);
const KEYS: &[u16] = &{
    let mut keys = [0; 16 + COUNT + 1];
    let mut i = 0;
    while i < 16 {
        keys[i] = 200 + i as u16;
        i += 1;
    }
    let mut slot = 0;
    while slot < COUNT {
        keys[16 + slot] = 340 + 2 * slot as u16;
        slot += 1;
    }
    keys[16 + COUNT] = 352;
    keys
};
static INTERVALS: [AtomicU8; COUNT] = [const { AtomicU8::new(0) }; COUNT];
static STEPS: AtomicU8 = AtomicU8::new(1);

pub const fn vial_device_settings() -> VialDeviceSettings<'static> {
    VialDeviceSettings {
        setting_keys: KEYS,
        get_setting,
        set_setting,
        serialize,
        deserialize,
        on_keymap_loaded: Some(crate::layer_names::on_keymap_loaded),
    }
}
fn get_setting(qsid: u16, out: &mut [u8]) -> Option<usize> {
    if qsid < 340 {
        return crate::layer_names::get_setting(qsid, out);
    }
    let value = if qsid == 352 || ((341..340 + 2 * COUNT as u16).contains(&qsid) && qsid % 2 == 1) {
        STEPS.load(Ordering::Relaxed) - 1
    } else if (340..340 + 2 * COUNT as u16).contains(&qsid) && qsid % 2 == 0 {
        INTERVALS[usize::from((qsid - 340) / 2)].load(Ordering::Relaxed)
    } else {
        return None;
    };
    *out.first_mut()? = value;
    Some(1)
}
fn set_setting(qsid: u16, value: &[u8]) -> bool {
    if qsid < 340 {
        return crate::layer_names::set_setting(qsid, value);
    }
    let Some(value) = value.first().copied() else {
        return false;
    };
    if qsid == 352 || ((341..340 + 2 * COUNT as u16).contains(&qsid) && qsid % 2 == 1) {
        if value > 7 {
            return false;
        }
        STEPS.store(value + 1, Ordering::Relaxed);
    } else if (340..340 + 2 * COUNT as u16).contains(&qsid) && qsid % 2 == 0 {
        if value > 9 {
            return false;
        }
        INTERVALS[usize::from((qsid - 340) / 2)].store(value, Ordering::Relaxed);
    } else {
        return false;
    }
    publish_settings();
    true
}
fn snapshot() -> [EncoderSetting; COUNT] {
    let steps = STEPS.load(Ordering::Relaxed);
    core::array::from_fn(|id| EncoderSetting::new(INTERVALS[id].load(Ordering::Relaxed), steps))
}
fn publish_settings() {
    publish_event(PeripheralSettingsEvent(encode_settings_packet(0xEC, &snapshot())));
}
fn serialize() -> VialDeviceSettingsData {
    let mut out = crate::layer_names::serialize();
    out.data[OFFSET] = 0xE6;
    out.data[OFFSET + 1] = 1;
    for (id, setting) in snapshot().iter().enumerate() {
        out.data[OFFSET + 2 + id] = setting.encode();
    }
    out.len = LEN as u8;
    out
}
fn deserialize(bytes: &[u8]) {
    crate::layer_names::deserialize(bytes);
    let old = if bytes.len() >= LEN && bytes[OFFSET..OFFSET + 2] == [0xE6, 1] {
        Some(&bytes[OFFSET + 2..LEN])
    } else {
        None
    };
    let settings = decode_storage_settings::<COUNT>(old);
    // Deterministic migration: encoder 1's saved step wins; no valid record = 1.
    STEPS.store(settings[0].steps, Ordering::Relaxed);
    for (id, setting) in settings.iter().enumerate() {
        INTERVALS[id].store(setting.interval_index, Ordering::Relaxed);
    }
    publish_settings();
}
#[processor(subscribe = [PeripheralSettingsEvent, PeripheralSettingsRefreshEvent])]
pub struct EncoderSettingsSync;
impl EncoderSettingsSync {
    pub fn new() -> Self {
        let _ = apply_settings_packet(0xEC, &encode_settings_packet(0xEC, &snapshot()));
        Self
    }
    async fn on_peripheral_settings_event(&mut self, event: PeripheralSettingsEvent) {
        let _ = apply_settings_packet(0xEC, &event.0);
    }
    async fn on_peripheral_settings_refresh_event(&mut self, _: PeripheralSettingsRefreshEvent) {
        publish_settings();
    }
}
