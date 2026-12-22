#!/usr/bin/env python3
"""Exercise the K:04 source owners with rustc; HAL/event delivery is simulated."""
import os
from pathlib import Path
import re
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
BOARD = ROOT / "keyboards/k04"
HOST = (BOARD / "src/layer_names.rs").read_text()
HALF = (BOARD / "src/module_settings.rs").read_text()
DRIVER = (BOARD / "src/touchpad.rs").read_text()


def functions(source, names):
    result = []
    for name in names.split():
        start = re.search(r"^ *(?:pub(?:\(crate\))? )?(?:async |const )?fn " + name + r"\b", source, re.M).start()
        depth = 0
        for i in range(source.index("{", start), len(source)):
            depth += (source[i] == "{") - (source[i] == "}")
            if not depth:
                result.append(source[start:i+1])
                break
        else:
            raise AssertionError(name)
    return "\n".join(result)


def host_source():
    board = "\n".join(l for l in (BOARD / "src/board.rs").read_text().splitlines()
                      if l.startswith(("pub const DEFAULT_", "pub const AUTO_MODULES", "pub const K04_",
                                       "pub const TOUCHPAD_POWER_SAVING")))
    keys = HOST[HOST.index("const BASE_SETTING_KEYS"):HOST.index("#[cfg(feature = \"qube\")]")]
    constants = HOST[HOST.index("const MODULE_SETTINGS_VERSION"):HOST.index("// `VialCommand")]
    return "\n".join(["#![allow(dead_code)]", "use std::sync::atomic::{AtomicU8, Ordering};",
        f"mod board {{{board}}}", keys, constants,
        "static MODULE_SETTINGS: [AtomicU8; MODULE_SETTINGS_LEN] = [const { AtomicU8::new(0) }; MODULE_SETTINGS_LEN];",
        """struct PeripheralSettingsEvent([u8; 27]);
        fn publish_event(event: PeripheralSettingsEvent) { PACKETS.lock().unwrap().push(event.0); }
        static PACKETS: std::sync::Mutex<Vec<[u8; 27]>> = std::sync::Mutex::new(Vec::new());
        struct Display;
        static DISPLAY: Display = Display;
        impl Display {
            fn get(&self, _: u16, _: &mut [u8]) -> Option<usize> { unreachable!() }
            fn snapshot(&self) -> [u8; 3] { unreachable!() }
        }
        fn set_display_setting(_: u16, _: u8) {}""",
        functions(HOST, """serialize_module_settings deserialize_module_settings module_settings_sync_packet
            module_profile_settings_sync_packet module_encoder_settings_sync_packet publish_module_settings ensure_module_settings_initialized reset_module_settings module_byte
            module_set_byte module_layer_color_index module_set_layer_color_index module_bt_profile_color_index
            module_set_bt_profile_color_index pack_color unpack_color set_default_layer_color module_get_setting
            module_qsid_width module_qsid_value module_set_setting module_flag module_set_flag module_axis_flag
            module_set_axis_flag module_auto_flag module_set_auto_flag module_touch_gestures module_set_touch_gestures
            module_selection_value module_set_module_selection"""),
    ])


SETTINGS = r"""
fn get(qsid: u16) -> Option<u8> {
    let mut b = [255];
    module_get_setting(qsid, &mut b).map(|width| { assert_eq!(width, 1); b[0] })
}
#[test]
fn per_side_settings_survive_reload_with_legacy_default_on() {
    let ids = [153, 154];
    if !TOUCH_POWER_SETTING {
        for id in ids {
            assert!(!SETTING_KEYS.contains(&id));
            assert_eq!(get(id), None);
            assert!(!module_set_setting(id, &[0]));
        }
        return;
    }
    let legacy = serialize_module_settings();
    assert_eq!(legacy.len(), 34);
    for version in [9, 10] {
        let mut saved = legacy;
        saved[0] = version;
        saved[28] &= !0x0c;
        deserialize_module_settings(&saved);
        assert_eq!(ids.map(get), [Some(1); 2]);
    }
    reset_module_settings();
    for (side, id) in ids.into_iter().enumerate() {
        assert!(SETTING_KEYS.contains(&id));
        assert!(!module_set_setting(id, &[]));
        assert!(!module_set_setting(id, &[2]));
        assert!(module_set_setting(id, &[0]));
        assert_eq!(ids.map(get)[1-side], Some(1));
        let stored = serialize_module_settings();
        let mut before = stored;
        before[28] &= !0x0c;
        assert_eq!(before, legacy);
        reset_module_settings();
        deserialize_module_settings(&stored);
        assert_eq!(get(id), Some(0));
        assert_eq!(ids.map(get)[1-side], Some(1));
        assert!(module_set_setting(id, &[1]));
        assert_eq!(serialize_module_settings(), legacy);
    }
}
"""


def runtime_source():
    constants = HALF[HALF.index("const VERSION:"):HALF.index("static SETTINGS:")]
    return "\n".join([host_source(), "mod module_settings { use super::*;", constants,
        "static SETTINGS: [AtomicU8; SETTINGS_LEN] = [const { AtomicU8::new(0) }; SETTINGS_LEN];",
        "fn ensure_initialized() {} fn apply_module_selection_runtime() {}",
        "mod rmk { pub mod input_device { pub mod rotary_encoder { pub fn set_encoder_steps(_:u8,_:u8) {} } } }",
        functions(HALF, "apply_settings_packet byte set_layer_color_index touchpad_power_saving"),
        "pub fn scale_touch_delta(v:i16,_:u8)->i16 {v}",
        "}" ,
        "use std::{future::Future, task::{Context, Poll, Waker}, time::Duration};",
        DRIVER[DRIVER.index("const IQS5XX_ADDR:"):DRIVER.index("pub struct Touchpad")],
        DRIVER[DRIVER.index("pub struct Touchpad"):DRIVER.index("impl Touchpad")],
        DRIVER[DRIVER.index("enum TouchReadResult"):DRIVER.index("fn relative_axis")],
        functions(DRIVER, "side_for_device_id touch_idle_registers touch_poll_interval clamp_motion_accum"),
        "impl Touchpad {",
        functions(DRIVER, "new poll_once init apply_power_saving reset schedule_next_probe"),
        SIM_METHODS,
        "}", SIM_RUNTIME, RUNTIME,
    ])


SIM_METHODS = r"""
    async fn read_u16(&mut self, _: u16) -> Option<u16> { Some(1) }
    async fn write_u8(&mut self, reg: u16, v: u8) -> bool { self.write_u16(reg, v.into()).await }
    async fn write_u16(&mut self, reg: u16, v: u16) -> bool {
        self.i2c.writes.push((reg,v));
        self.i2c.fail_at != Some(reg)
    }
    async fn end_session(&mut self) -> bool { self.write_u16(REG_END_COMMS, 0).await }
    async fn read_motion(&mut self) -> TouchReadResult { TouchReadResult::NoMotion }
    fn clear_motion_state(&mut self) { self.acc_x = 0; self.acc_y = 0; }
    fn send_gesture(&self, _:u8) {}
    fn send_scroll(&self, _:i16, _:i16) {}
    fn send_accumulated_motion(&mut self) {}
"""

SIM_RUNTIME = r"""
#[derive(Default)] pub struct TouchpadI2c { writes: Vec<(u16,u16)>, fail_at: Option<u16> }
#[derive(Default)] struct TouchpadHold;
#[derive(Clone, Copy, PartialEq, PartialOrd)] struct Instant(Duration);
static NOW: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
impl Instant {
    const MIN: Self = Self(Duration::ZERO);
    fn now() -> Self { Self(Duration::from_millis(NOW.load(Ordering::Relaxed))) }
    fn duration_since(self, earlier: Self) -> Duration { self.0 - earlier.0 }
}
impl std::ops::Add<Duration> for Instant {
    type Output = Self;
    fn add(self, d: Duration) -> Self { Self(self.0 + d) }
}
struct Timer;
impl Timer { async fn after(d: Duration) { NOW.fetch_add(d.as_millis() as u64, Ordering::Relaxed); } }
fn run_now<T>(f: impl Future<Output=T>) -> T {
    match std::pin::pin!(f).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(v) => v,
        Poll::Pending => panic!("simulated timer/I2C must complete"),
    }
}
"""

RUNTIME = r"""
fn registers(pad: &Touchpad) -> (u16,u16) {
    let last = |reg| pad.i2c.writes.iter().rev().find(|(r,_)| *r == reg).unwrap().1;
    (last(REG_REPORT_RATE_IDLE), last(REG_IDLE_MODE_TIMEOUT))
}
#[test]
fn split_snapshot_changes_only_selected_awake_touchpad() {
    let mut left = Touchpad::new(2, TouchpadI2c::default());
    let mut right = Touchpad::new(3, TouchpadI2c::default());
    assert!(run_now(left.init()) && run_now(right.init()));
    NOW.store(30_000, Ordering::Relaxed);
    run_now(left.poll_once()); run_now(right.poll_once());
    assert_eq!((registers(&left), registers(&right)), ((40,5),(40,5)));
    assert_eq!(left.poll_interval.as_millis(), 160);
    assert!(module_set_setting(154, &[0]));
    let packets = std::mem::take(&mut *PACKETS.lock().unwrap());
    assert_eq!(packets.len(), if cfg!(feature = "qube") { 2 } else { 3 });
    for packet in &packets { module_settings::apply_settings_packet(packet); }
    run_now(left.poll_once()); run_now(right.poll_once());
    assert_eq!(registers(&right), (8,255));
    assert_eq!(right.poll_interval.as_millis(), 8);
    assert_eq!(registers(&left), (40,5));
    assert_eq!(left.poll_interval.as_millis(), 160);

    for mut packet in packets {
        if packet[0] & 0x80 != 0 { packet[6] = 0; }
        if packet[0] & 0x40 != 0 { packet[4] = 0x80; }
        module_settings::apply_settings_packet(&packet);
    }
    run_now(right.poll_once());
    assert_eq!(registers(&right), (40,5));
    assert_eq!(right.poll_interval.as_millis(), 160);
    assert!(module_set_setting(153, &[0]));
    for packet in std::mem::take(&mut *PACKETS.lock().unwrap()) {
        module_settings::apply_settings_packet(&packet);
    }
    left.i2c.fail_at = Some(REG_IDLE_MODE_TIMEOUT);
    run_now(left.poll_once());
    assert!(!left.ready);
    assert!(left.next_probe > Instant::now());
    left.i2c.fail_at = None;
    run_now(left.poll_once());
    assert!(left.ready);
    assert_eq!(registers(&left), (8,255));
    assert_eq!(registers(&right), (40,5));
}
"""


def run(source, standalone, qube=False):
    with tempfile.TemporaryDirectory(prefix="k04-touchpad-power-") as temp:
        src = Path(temp) / "test.rs"
        exe = Path(temp) / "test"
        src.write_text(source)
        flags = ['--cfg', 'feature="standalone"'] if standalone else []
        if qube:
            flags += ['--cfg', 'feature="qube"']
        env = os.environ.copy()
        env.pop('RMK_K04_TOUCHPAD_POWER_SETTING', None)
        if standalone or qube:
            env['RMK_K04_TOUCHPAD_POWER_SETTING'] = '1'
        subprocess.run(["rustc", "--edition=2021", "--test", str(src), "-o", str(exe), *flags], check=True, env=env)
        subprocess.run([str(exe), "--test-threads=1"], check=True)


if __name__ == "__main__":
    for standalone in [True, False]:
        run(host_source() + SETTINGS, standalone)
    run(runtime_source(), True)
    run(runtime_source(), False, qube=True)
