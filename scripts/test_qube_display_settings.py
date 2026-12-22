#!/usr/bin/env python3
"""Exercise Qube display settings through the firmware's actual Vial callbacks."""
from pathlib import Path
import json
import os
import re
import shutil
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
expected = [
    {"type": "integer", "title": "Display brightness", "qsid": 336, "min": 0, "max": 100, "width": 1},
    {"type": "select", "title": "Display background", "qsid": 337, "variants": ["Black", "Blue"]},
    {"type": "select", "title": "Display text size", "qsid": 338, "variants": ["Compact", "Large"]},
]
for suffix in ["", "_mini", "_micro"]:
    qube = json.loads((ROOT / f"keyboards/k04/vial_qube{suffix}.json").read_text())
    display = [group for group in qube["settings"] if group["name"] == "Qube display"]
    assert len(display) == 1 and display[0]["fields"] == expected
    standalone = json.loads((ROOT / f"keyboards/k04/vial{suffix}.json").read_text())
    assert all(field["qsid"] not in range(336, 339)
               for group in standalone["settings"] for field in group["fields"])

board_constants = "\n".join(
    line for line in (ROOT / "keyboards/k04/src/board.rs").read_text().splitlines()
    if line.startswith(("pub const DEFAULT_", "pub const AUTO_MODULES", "pub const K04_EXTENDED_SETTINGS"))
)
assert board_constants, "Board factory defaults missing"

config_source = (ROOT / 'rmk/src/config/vial.rs').read_text()
max_len = re.search(r'pub const VIAL_DEVICE_SETTINGS_MAX_LEN: usize = (\d+);', config_source)
assert max_len, "Vial storage capacity declaration changed"
source = (ROOT / 'keyboards/k04/src/layer_names.rs').read_text()
source = source.replace('use rmk::macros::processor;\n', '')
source = source.replace('use portable_atomic::{AtomicU8, Ordering};', 'use std::sync::atomic::{AtomicU8, Ordering};')
source = re.sub(r'#\[processor\(subscribe = \[PeripheralSettingsRefreshEvent, ActionEvent\]\)\]', '', source)
# This fixture exercises callbacks/storage, not the async backlight executor.
# Retain the shared owner's exact state/get/set/restore methods; substitute only
# its notification channel and omit the unpolled hardware/event-loop methods.
shared = (ROOT / 'keyboards/common/qube_display_settings.rs').read_text()
shared = shared.split('    pub async fn run_backlight(&self,')[0] + '}\n'
shared = '\n'.join(line for line in shared.splitlines()
                   if not line.startswith(('//!', 'use embassy_futures::', 'use rmk::event::')))
shared = shared.replace('use rmk::channel::channel::Channel;', r'''
struct Channel<T, const N: usize>(core::marker::PhantomData<T>);
impl<T, const N: usize> Channel<T, N> {
    const fn new() -> Self { Self(core::marker::PhantomData) }
    fn try_send(&self, _: T) -> Result<(), ()> { Ok(()) }
    async fn receive(&self) -> T { std::future::pending().await }
}
''').replace('Channel<rmk::RawMutex, (), 1>', 'Channel<(), 1>')
source = source.replace('#[path = "../../common/qube_display_settings.rs"]\npub(crate) mod qube_display_settings;',
                        'pub(crate) mod qube_display_settings {\n' + shared + '\n}')
source = source.replace('../../common/qube_profiles.rs', str(ROOT / 'keyboards/common/qube_profiles.rs'))
# Host shims replace event transport, strings and the restored-keymap context.
prefix = r'''
#![allow(dead_code)]
extern crate self as rmk;
extern crate self as rmk_types;
mod action { pub enum Action { User(u8), No } }
mod board {
@BOARD_CONSTANTS@
}
mod config {
    #[derive(Clone, Copy)]
    pub struct VialDeviceSettings<'a> {
        pub setting_keys: &'a [u16],
        pub get_setting: fn(u16, &mut [u8]) -> Option<usize>,
        pub set_setting: fn(u16, &[u8]) -> bool,
        pub serialize: fn() -> VialDeviceSettingsData,
        pub deserialize: fn(&[u8]),
        pub on_keymap_loaded: Option<fn(&crate::keymap::KeyMap<'_>)>,
    }
    pub struct VialDeviceSettingsData { pub data: [u8; @MAX_LEN@], pub len: u8 }
    impl VialDeviceSettingsData { pub fn empty() -> Self { Self { data: [0;@MAX_LEN@], len: 0 } } }
}
mod event {
    pub struct KeyboardEvent { pub pressed: bool }
    pub struct ActionEvent { pub action: crate::action::Action, pub keyboard_event: KeyboardEvent }
    pub struct PeripheralSettingsEvent(pub [u8;27]);
    pub struct PeripheralSettingsRefreshEvent;
    pub fn publish_event<T>(_: T) {}
}
mod heapless { pub type String<const N: usize> = super::FixedString; }
#[derive(Default)]
pub struct FixedString(std::string::String);
impl FixedString {
    fn new() -> Self { Self::default() }
    fn push(&mut self, c: char) -> Result<(), ()> { self.0.push(c); Ok(()) }
    fn clear(&mut self) { self.0.clear(); }
    fn push_str(&mut self, s: &str) -> Result<(), ()> { self.0.push_str(s); Ok(()) }
    fn as_str(&self) -> &str { &self.0 }
    fn as_bytes(&self) -> &[u8] { self.0.as_bytes() }
}
mod keymap {
    pub struct KeyMap<'a> {
        occupied: u16,
        marker: core::marker::PhantomData<&'a ()>,
    }
    impl KeyMap<'_> {
        pub fn new(occupied: u16) -> Self {
            Self { occupied, marker: core::marker::PhantomData }
        }
        pub fn layer_has_assignments(&self, layer: usize) -> bool {
            self.occupied & (1 << layer) != 0
        }
    }
}
#[path = "@DEFAULT_LAYER_NAMES_PATH@"]
mod default_layer_names;
const DEFAULT_LAYER_NAMES: [&str;16] = default_layer_names::STANDARD_WITH_MOUSE;
'''
prefix = prefix.replace('@MAX_LEN@', max_len.group(1)).replace('@BOARD_CONSTANTS@', board_constants)
prefix = prefix.replace('@DEFAULT_LAYER_NAMES_PATH@', str(ROOT / 'keyboards/common/default_layer_names.rs'))
helper = (ROOT / 'rmk/src/input_device/pointing_settings.rs').read_text().split('#[cfg(test)]')[0]
helper = '\n'.join(line for line in helper.splitlines() if not line.startswith('//!'))
prefix += '\nmod input_device { pub mod pointing_settings {\n' + helper + '\n} }\n'
tests = r'''
#[test]
fn empty_names_wait_for_keymap_and_keep_populated_or_custom_layers() {
    let api = layer_names::vial_device_settings();
    (api.deserialize)(&[]);
    for index in 5..16 {
        assert!((api.set_setting)(200 + index, index.to_string().as_bytes()));
    }
    let old = (api.serialize)();
    (api.deserialize)(&old.data[..old.len as usize]);
    let read = |index: u16| {
        let mut bytes = [0u8; 16];
        let len = (api.get_setting)(200 + index, &mut bytes).unwrap();
        String::from_utf8(bytes[..len - 1].to_vec()).unwrap()
    };
    assert_eq!(read(5), "5", "must not clear names before restoring actions");
    (api.on_keymap_loaded.unwrap())(&keymap::KeyMap::new(1 << 6));
    assert_eq!(read(5), "");
    assert_eq!(read(6), "6", "a populated user layer keeps its old name");
    (api.deserialize)(&old.data[..old.len as usize]);
    assert!((api.set_setting)(208, b"My layer"));
    (api.on_keymap_loaded.unwrap())(&keymap::KeyMap::new(0));
    assert_eq!(read(8), "My layer");
    assert_eq!(read(5), "5", "custom profiles are not factory-wide renamed");
}

#[test]
fn sticky_keys_change_live_settings_and_preserve_stored_values() {
    let api = layer_names::vial_device_settings();
    (api.deserialize)(&[]);
    let get = |id| { let mut out=[0;16]; assert_eq!((api.get_setting)(id,&mut out),Some(1)); out[0] };
    assert!((api.set_setting)(140,&[0]));
    assert!((api.set_setting)(141,&[1]));
    assert!((api.set_setting)(200,b"my base"));
    assert!((api.set_setting)(143,&[7]));
    let key = |id, pressed| input_device::pointing_settings::handle_sticky_mode_key(
        event::ActionEvent { action: action::Action::User(id), keyboard_event: event::KeyboardEvent { pressed } }, api, 41);
    key(41,true); assert_eq!([get(140),get(141)], [1,1]);
    key(41,false); assert_eq!([get(140),get(141)], [1,1]);
    key(46,true); assert_eq!([get(140),get(141)], [0,1]);
    let saved=(api.serialize)();
    (api.deserialize)(&[]);
    (api.deserialize)(&saved.data[..saved.len as usize]);
    assert_eq!([get(140),get(141)], [0,1]);
    assert_eq!(get(143),7);
    let mut name=[0;16];
    assert_eq!((api.get_setting)(200,&mut name),Some(8));
    assert_eq!(&name[..7],b"my base");
}

#[test]
fn display_settings_vial_and_storage_round_trip() {
    let api = layer_names::vial_device_settings();
    (api.deserialize)(&[]);
    let get = |id| { let mut out=[0;16]; assert_eq!((api.get_setting)(id,&mut out),Some(1)); out[0] };
    if cfg!(feature="qube") {
        for id in 336..=338 { assert!(api.setting_keys.contains(&id)); }
        assert_eq!([get(336),get(337),get(338)], [100,0,1]);
        assert!((api.set_setting)(336,&[37]));
        assert!((api.set_setting)(337,&[1]));
        assert!((api.set_setting)(338,&[0]));
        assert!((api.set_setting)(316,&[17,0]));
        // All sixteen names fit without truncation at ten bytes each.
        for id in 200..216 { assert!((api.set_setting)(id,b"abcdefghij")); }
        for id in (300..316).chain(318..323) { assert!((api.set_setting)(id,&[24])); }
        assert!((api.set_setting)(332,&[5]));
        assert!((api.set_setting)(333,&[6]));
        let saved=(api.serialize)();
        assert!(saved.len as usize <= saved.data.len());
        (api.deserialize)(&[]);
        (api.deserialize)(&saved.data[..saved.len as usize]);
        assert_eq!([get(336),get(337),get(338)], [37,1,0]);
        let mut out=[0;16];
        assert_eq!((api.get_setting)(316,&mut out),Some(2)); assert_eq!(out[0],17);
        for id in 200..216 {
            assert_eq!((api.get_setting)(id,&mut out),Some(11)); assert_eq!(&out[..10],b"abcdefghij");
        }
        for id in (300..316).chain(318..323) { assert_eq!(get(id),24); }
        assert_eq!([get(332),get(333)], [5,6]);
        // An existing v5 blob keeps all names/modules and gains readable display defaults.
        let mut legacy=saved.data;
        legacy[1]=5;
        legacy[2+28] &= 0x01;
        legacy[2+32] &= 0x77;
        (api.deserialize)(&legacy[..saved.len as usize]);
        assert_eq!([get(336),get(337),get(338)], [100,0,1]);
        assert_eq!((api.get_setting)(215,&mut out),Some(11)); assert_eq!(&out[..10],b"abcdefghij");
        assert_eq!([get(332),get(333)], [5,6]);
        // Full legacy capacity stays available: no new trailer and no overflow.
        for id in 200..216 { assert!((api.set_setting)(id,b"abcdefghijkl")); }
        let full=(api.serialize)();
        assert_eq!(full.len as usize, full.data.len());
        (api.deserialize)(&full.data[..full.len as usize]);
        assert_eq!([get(336),get(337),get(338)], [100,0,1]);
        assert_eq!([get(332),get(333)], [5,6]);
        for id in 200..214 {
            assert_eq!((api.get_setting)(id,&mut out),Some(13)); assert_eq!(&out[..12],b"abcdefghijkl");
        }
        assert!((api.set_setting)(336,&[0]));
        assert!((api.set_setting)(337,&[1]));
        assert!((api.set_setting)(338,&[0]));
        let updated=(api.serialize)();
        assert_eq!(&full.data[36..], &updated.data[36..]);
        (api.deserialize)(&updated.data[..updated.len as usize]);
        assert_eq!([get(336),get(337),get(338)], [0,1,0]);
        for (id,max) in [(336,100),(337,1),(338,1)] {
            assert!((api.set_setting)(id,&[255])); assert_eq!(get(id),max);
            assert!(!(api.set_setting)(id,&[]));
        }
        // The largest encoder steps must remain independent of both display flags.
        for id in [332,333] { assert!((api.set_setting)(id,&[7])); }
        let maximum=(api.serialize)();
        (api.deserialize)(&maximum.data[..maximum.len as usize]);
        assert_eq!([get(332),get(333)], [7,7]);
        assert_eq!([get(336),get(337),get(338)], [100,1,1]);
    } else {
        for id in 336..=338 {
            assert!(!api.setting_keys.contains(&id));
            assert_eq!((api.get_setting)(id,&mut [0;16]),None);
            assert!(!(api.set_setting)(id,&[1]));
        }
        assert_eq!((api.serialize)().data[1],5);
    }
}

#[cfg(feature="qube")]
#[test]
fn qube_touchpad_power_round_trips_independently_of_display() {
    let api = layer_names::vial_device_settings();
    let get = |id| { let mut out=[0]; assert_eq!((api.get_setting)(id,&mut out),Some(1)); out[0] };
    for brightness in [0, 6, 32, 99, 100] {
        for (left, right) in [(0,1), (1,0), (0,0), (1,1)] {
            (api.deserialize)(&[]);
            let settings = [(336,brightness),(337,1),(338,0),(325,9),(332,7),(333,6),(153,left),(154,right)];
            for (id,value) in settings { assert!((api.set_setting)(id,&[value])); }
            for id in 200..214 { assert!((api.set_setting)(id,b"abcdefghijkl")); }
            let saved = (api.serialize)();
            (api.deserialize)(&[]);
            (api.deserialize)(&saved.data[..usize::from(saved.len)]);
            for (id,value) in settings { assert_eq!(get(id),value,"brightness={brightness}, left={left}, right={right}, qsid={id}"); }
            let mut out=[0;16];
            assert_eq!((api.get_setting)(213,&mut out),Some(13));
            assert_eq!(&out[..12],b"abcdefghijkl");
        }
    }
}

#[cfg(feature="qube")]
#[test]
fn qube_touchpad_power_loads_existing_v6_without_reinterpreting_brightness_or_reserved_nibble() {
    let api = layer_names::vial_device_settings();
    let get = |id| { let mut out=[0]; assert_eq!((api.get_setting)(id,&mut out),Some(1)); out[0] };
    // Legacy v6 layout: 2-byte header, 34-byte module block, compact layer names.
    let mut previous = [0; 41];
    previous[..3].copy_from_slice(&[0xE4, 6, 9]);
    previous[2+28] = 37 << 1;
    previous[2+32] = 5 | (1 << 3) | (6 << 4);
    previous[36..].copy_from_slice(b"\x04Base");
    for retired_timeout in 0..=15 {
        previous[2+29] = (9 << 4) | retired_timeout;
        (api.deserialize)(&previous);
        assert_eq!([get(153),get(154),get(336),get(337),get(338),get(325),get(332),get(333)], [1,1,37,1,0,9,5,6]);
        let mut name=[0;16];
        assert_eq!((api.get_setting)(200,&mut name),Some(5));
        assert_eq!(&name[..4],b"Base");
    }
}
'''
with tempfile.TemporaryDirectory(prefix='qube-settings-test-') as d:
    path=Path(d)/'test.rs'
    path.write_text(prefix+'\nmod layer_names {\nuse crate::heapless;\n'+source+'\n}\n'+tests)
    for feature in ['qube','standalone']:
        binary=Path(d)/feature
        subprocess.run([shutil.which('rustc') or str(Path.home()/'.cargo/bin/rustc'),'--edition=2024','--test','--cfg',f'feature="{feature}"',str(path),'-o',str(binary)],check=True,
                       env=os.environ | {'RMK_K04_TOUCHPAD_POWER_SETTING': '1'})
        subprocess.run([str(binary),'--test-threads=1'],check=True)
