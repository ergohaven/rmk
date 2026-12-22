use embassy_futures::select::{select, select3, Either, Either3};
use embassy_time::{Duration, Instant, Timer};
use embedded_hal_async::i2c::I2c;
use rmk::core_traits::Runnable;
use rmk::event::{publish_event, Axis, AxisEvent, AxisValType, PointingEvent};

use crate::board::TouchpadI2c;
use crate::module_settings;

#[path = "touchpad_hold.rs"]
mod touchpad_hold;
use touchpad_hold::TouchpadHold;

const IQS5XX_ADDR: u8 = 0x74;
const REG_PRODUCT_NUMBER: u16 = 0x0000;
const REG_PREVIOUS_CYCLE_TIME: u16 = 0x000c;
const REG_BOTTOM_BETA: u16 = 0x0637;
const REG_FILTER_SETTINGS: u16 = 0x0632;
const REG_STATIONARY_THRESH: u16 = 0x0672;
const REG_SYSTEM_CONTROL_0: u16 = 0x0431;
const REG_SYSTEM_CONTROL_1: u16 = 0x0432;
const REG_REPORT_RATE_ACTIVE: u16 = 0x057a;
const REG_REPORT_RATE_IDLE_TOUCH: u16 = 0x057c;
const REG_REPORT_RATE_IDLE: u16 = 0x057e;
const REG_REPORT_RATE_LP1: u16 = 0x0580;
const REG_REPORT_RATE_LP2: u16 = 0x0582;
const REG_ACTIVE_MODE_TIMEOUT: u16 = 0x0584;
const REG_IDLE_TOUCH_MODE_TIMEOUT: u16 = 0x0585;
const REG_IDLE_MODE_TIMEOUT: u16 = 0x0586;
const REG_LP1_MODE_TIMEOUT: u16 = 0x0587;
const REG_SYSTEM_CONFIG_0: u16 = 0x058e;
const REG_SYSTEM_CONFIG_1: u16 = 0x058f;
const REG_XY_CONFIG_0: u16 = 0x0669;
const REG_SINGLE_FINGER_GESTURES: u16 = 0x06b7;
const REG_MULTI_FINGER_GESTURES: u16 = 0x06b8;
const REG_HOLD_TIME: u16 = 0x06bd;
const REG_SCROLL_INITIAL_DISTANCE: u16 = 0x06c8;
const REG_END_COMMS: u16 = 0xeeee;

const REPORT_RATE_ACTIVE_MS: u16 = 8;
const REPORT_RATE_IDLE_TOUCH_MS: u16 = 8;
const REPORT_RATE_IDLE_MS: u16 = 40;
const REPORT_RATE_LP1_MS: u16 = 160;
// Keep the deepest scan cadence at LP1 speed. The extra current is only a few
// microamps, while 320 ms made the first contact after a long idle visibly lag.
const REPORT_RATE_LP2_MS: u16 = 160;
const ACTIVE_MODE_TIMEOUT_SECS: u8 = 1;
const IDLE_TOUCH_MODE_TIMEOUT_SECS: u8 = 255;
const IDLE_MODE_TIMEOUT_SECS: u8 = 5;
const LP1_MODE_TIMEOUT_20_SECS: u8 = 1;
// K:04 does not route IQS5xx RDY. Forced I2C reads can report the cadence of
// the wake cycle, so the host must downshift from observed inactivity instead
// of feeding PREVIOUS_CYCLE_TIME back into its own polling schedule.
const TOUCH_ACTIVE_POLL_WINDOW: Duration = Duration::from_secs(1);
const TOUCH_IDLE_POLL_WINDOW: Duration = Duration::from_secs(6);
const TOUCH_LP1_POLL_WINDOW: Duration = Duration::from_secs(26);
const TOUCH_EVENT_BLOCK_LEN: usize = 10;
const TOUCH_FAST_PROBE_INTERVAL: Duration = Duration::from_millis(500);
const TOUCH_SLOW_PROBE_INTERVAL: Duration = Duration::from_secs(2);
const TOUCH_FAST_PROBE_WINDOW: Duration = Duration::from_secs(10);
const TOUCH_READ_FAILURE_REINIT_THRESHOLD: u8 = 4;
// Ignore one-frame second-finger glitches caused by reference drift/re-ATI.
const TOUCH_SCROLL_CONFIRM_SAMPLES: u8 = 3;
const TOUCH_MOTION_ACCUM_LIMIT: i32 = (i8::MAX as i32) * 2;
// Keep sampling and report pacing aligned so continuous motion is emitted on
// every active sample instead of falling into an alternating 15/30 ms cadence.
const TOUCH_REPORT_INTERVAL: Duration = Duration::from_millis(8);
const SCROLL_DIVISOR: i16 = 8;
const BUTTON_LEFT: u8 = 1 << 0;
const BUTTON_RIGHT: u8 = 1 << 1;
const GESTURE_0_SINGLE_TAP: u8 = 1 << 0;
const GESTURE_0_PRESS_AND_HOLD: u8 = 1 << 1;
const GESTURE_1_TWO_FINGER_TAP: u8 = 1 << 0;
const GESTURE_1_SCROLL: u8 = 1 << 1;
const SYSTEM_INFO_0_SHOW_RESET: u8 = 1 << 7;
const SYSTEM_INFO_0_CHARGING_MODE: u8 = 0b111;
const CHARGING_MODE_ACTIVE: u8 = 0b000;
const CHARGING_MODE_IDLE_TOUCH: u8 = 0b001;
const SYSTEM_INFO_0_ATI_ERROR: u8 = 1 << 3;
const SYSTEM_INFO_0_REATI_OCCURRED: u8 = 1 << 4;
const SYSTEM_INFO_1_TP_MOVEMENT: u8 = 1 << 0;
const SYSTEM_CONTROL_0_ACK_RESET: u8 = 1 << 7;
const FILTER_IIR: u8 = 1 << 0;
const FILTER_MAV: u8 = 1 << 1;
const FILTER_ALP_COUNT: u8 = 1 << 3;
const SYSTEM_CONTROL_1_WAKE: u8 = 0;
const SYSTEM_CONTROL_1_SUSPEND: u8 = 1 << 0;
const TOUCH_WAKE_SETTLE: Duration = Duration::from_millis(100);

pub struct Touchpad {
    i2c: TouchpadI2c,
    device_id: u8,
    side: u8,
    ready: bool,
    power_saving: bool,
    suspended: bool,
    read_failures: u8,
    multi_finger_samples: u8,
    hold: TouchpadHold,
    acc_x: i32,
    acc_y: i32,
    last_report: Instant,
    last_activity: Instant,
    next_probe: Instant,
    next_poll: Instant,
    poll_interval: Duration,
    unavailable_since: Option<Instant>,
}

impl Touchpad {
    pub fn new(device_id: u8, i2c: TouchpadI2c) -> Self {
        Self {
            i2c,
            device_id,
            side: side_for_device_id(device_id),
            ready: false,
            power_saving: crate::board::TOUCHPAD_POWER_SAVING,
            suspended: false,
            read_failures: 0,
            multi_finger_samples: 0,
            hold: TouchpadHold::default(),
            acc_x: 0,
            acc_y: 0,
            last_report: Instant::MIN,
            last_activity: Instant::MIN,
            next_probe: Instant::MIN,
            next_poll: Instant::MIN,
            poll_interval: Duration::from_millis(REPORT_RATE_ACTIVE_MS as u64),
            unavailable_since: None,
        }
    }

    async fn run_loop(&mut self) -> ! {
        loop {
            let selection = module_settings::module_selection(self.side);
            if !selection.allows(module_settings::ModuleSelection::Touchpad) {
                self.deactivate().await;
                let _ = module_settings::wait_for_module_selection_change(self.side, selection).await;
                continue;
            }

            let sleeping = module_settings::module_sleeping();
            if sleeping {
                self.enter_sleep().await;
                match select(
                    module_settings::wait_for_module_selection_change(self.side, selection),
                    module_settings::wait_for_module_sleep_change(sleeping),
                )
                .await
                {
                    Either::First(_) => self.deactivate().await,
                    Either::Second(_) => self.resume_from_sleep().await,
                }
                continue;
            }

            if self.suspended {
                self.resume_from_sleep().await;
            }

            let deadline = if self.ready { self.next_poll } else { self.next_probe };
            match select3(
                Timer::at(deadline),
                module_settings::wait_for_module_selection_change(self.side, selection),
                module_settings::wait_for_module_sleep_change(sleeping),
            )
            .await
            {
                Either3::First(_) => {
                    if module_settings::module_sleeping() {
                        self.enter_sleep().await;
                    } else {
                        self.poll_once().await;
                    }
                }
                Either3::Second(_) => self.deactivate().await,
                Either3::Third(next_sleeping) => {
                    if next_sleeping {
                        self.enter_sleep().await;
                    } else {
                        self.resume_from_sleep().await;
                    }
                }
            }
        }
    }

    async fn poll_once(&mut self) {
        if self.ready {
            let power_saving = module_settings::touchpad_power_saving(self.side);
            if self.power_saving != power_saving && !self.apply_power_saving(power_saving).await {
                self.reset();
                return;
            }
        } else {
            if !self.init().await {
                self.schedule_next_probe(Instant::now());
                return;
            }
            self.last_report = Instant::now();
        }

        let active_sample = match self.read_motion().await {
            TouchReadResult::Motion { x, y } => {
                self.read_failures = 0;
                let x = module_settings::scale_touch_delta(x, self.side);
                let y = module_settings::scale_touch_delta(y, self.side);
                self.acc_x = clamp_motion_accum(self.acc_x.saturating_add(x as i32));
                self.acc_y = clamp_motion_accum(self.acc_y.saturating_add(y as i32));
                true
            }
            TouchReadResult::Gesture { buttons } => {
                self.read_failures = 0;
                self.send_gesture(buttons);
                true
            }
            TouchReadResult::Scroll { h, v } => {
                self.read_failures = 0;
                self.send_scroll(h, v);
                true
            }
            TouchReadResult::Contact => {
                self.read_failures = 0;
                true
            }
            TouchReadResult::NoMotion => {
                self.read_failures = 0;
                false
            }
            TouchReadResult::ReadFailed => {
                // A missing frame breaks the consecutive two-finger sequence.
                self.multi_finger_samples = 0;
                self.read_failures = self.read_failures.saturating_add(1);
                if self.read_failures >= TOUCH_READ_FAILURE_REINIT_THRESHOLD {
                    self.reset();
                    Timer::after(Duration::from_millis(50)).await;
                } else {
                    self.next_poll = Instant::now() + self.poll_interval;
                }
                return;
            }
        };

        let now = Instant::now();
        if active_sample {
            self.last_activity = now;
        }
        self.poll_interval = touch_poll_interval(now.duration_since(self.last_activity), self.power_saving);
        self.next_poll = now + self.poll_interval;

        if now.duration_since(self.last_report) >= TOUCH_REPORT_INTERVAL {
            self.send_accumulated_motion();
            self.last_report = now;
        }
    }

    async fn init(&mut self) -> bool {
        let product = self.read_u16(REG_PRODUCT_NUMBER).await.unwrap_or(0);
        if product == 0 {
            return false;
        }

        let _ = self.write_u8(REG_SYSTEM_CONTROL_1, SYSTEM_CONTROL_1_WAKE).await;
        let _ = self.end_session().await;
        Timer::after(Duration::from_millis(100)).await;

        if self.read_u16(REG_PRODUCT_NUMBER).await.unwrap_or(0) == 0 {
            return false;
        }

        let power_saving = module_settings::touchpad_power_saving(self.side);
        let (idle_report_rate, idle_timeout) = touch_idle_registers(power_saving);
        let mut ok = true;
        ok &= self.write_u16(REG_REPORT_RATE_ACTIVE, REPORT_RATE_ACTIVE_MS).await;
        ok &= self
            .write_u16(REG_REPORT_RATE_IDLE_TOUCH, REPORT_RATE_IDLE_TOUCH_MS)
            .await;
        ok &= self.write_u16(REG_REPORT_RATE_IDLE, idle_report_rate).await;
        ok &= self.write_u16(REG_REPORT_RATE_LP1, REPORT_RATE_LP1_MS).await;
        ok &= self.write_u16(REG_REPORT_RATE_LP2, REPORT_RATE_LP2_MS).await;
        ok &= self.write_u8(REG_ACTIVE_MODE_TIMEOUT, ACTIVE_MODE_TIMEOUT_SECS).await;
        ok &= self
            .write_u8(REG_IDLE_TOUCH_MODE_TIMEOUT, IDLE_TOUCH_MODE_TIMEOUT_SECS)
            .await;
        ok &= self.write_u8(REG_IDLE_MODE_TIMEOUT, idle_timeout).await;
        ok &= self.write_u8(REG_LP1_MODE_TIMEOUT, LP1_MODE_TIMEOUT_20_SECS).await;
        ok &= self.write_u8(REG_SYSTEM_CONFIG_1, 0x46).await;
        ok &= self.write_u8(REG_BOTTOM_BETA, 5).await;
        ok &= self.write_u8(REG_STATIONARY_THRESH, 5).await;
        ok &= self
            .write_u8(REG_FILTER_SETTINGS, FILTER_IIR | FILTER_MAV | FILTER_ALP_COUNT)
            .await;
        ok &= self.write_u8(REG_XY_CONFIG_0, 0x05).await;
        ok &= self
            .write_u8(
                REG_SINGLE_FINGER_GESTURES,
                GESTURE_0_SINGLE_TAP | GESTURE_0_PRESS_AND_HOLD,
            )
            .await;
        ok &= self
            .write_u8(REG_MULTI_FINGER_GESTURES, GESTURE_1_TWO_FINGER_TAP | GESTURE_1_SCROLL)
            .await;
        ok &= self.write_u16(REG_HOLD_TIME, 0x012c).await;
        ok &= self.write_u16(REG_SCROLL_INITIAL_DISTANCE, 0x0001).await;
        ok &= self.write_u8(REG_SYSTEM_CONFIG_0, 0x60).await;
        ok &= self.end_session().await;

        if ok {
            self.power_saving = power_saving;
            self.ready = true;
            self.suspended = false;
            self.read_failures = 0;
            let now = Instant::now();
            self.next_probe = Instant::MIN;
            self.next_poll = now + Duration::from_millis(REPORT_RATE_ACTIVE_MS as u64);
            self.poll_interval = Duration::from_millis(REPORT_RATE_ACTIVE_MS as u64);
            self.last_activity = now;
            self.unavailable_since = None;
            self.clear_motion_state();
        }
        ok
    }

    async fn apply_power_saving(&mut self, enabled: bool) -> bool {
        // A read opens the session and retries the expected first NACK in LP.
        if self.read_u16(REG_PRODUCT_NUMBER).await.unwrap_or(0) == 0 {
            let _ = self.end_session().await;
            return false;
        }
        let (rate, timeout) = touch_idle_registers(enabled);
        let mut ok = self.write_u16(REG_REPORT_RATE_IDLE, rate).await;
        ok &= self.write_u8(REG_IDLE_MODE_TIMEOUT, timeout).await;
        ok &= self.end_session().await;
        if ok {
            self.power_saving = enabled;
            self.poll_interval = touch_poll_interval(Instant::now().duration_since(self.last_activity), enabled);
        }
        ok
    }

    async fn enter_sleep(&mut self) {
        if self.suspended {
            return;
        }

        self.clear_motion_state();
        self.next_poll = Instant::MIN;
        if self.ready {
            self.suspended = self.set_suspend(true).await;
            if !self.suspended {
                // Even if the command window was missed, stop forced polling;
                // the IQS5xx can still downshift to its autonomous LP mode.
                self.ready = false;
            }
        }
    }

    async fn resume_from_sleep(&mut self) {
        if self.suspended {
            let woke = self.set_suspend(false).await;
            self.suspended = false;
            if woke && self.ready {
                let now = Instant::now();
                self.read_failures = 0;
                self.clear_motion_state();
                self.last_activity = now;
                self.poll_interval = Duration::from_millis(REPORT_RATE_ACTIVE_MS as u64);
                self.next_poll = now + TOUCH_WAKE_SETTLE;
                return;
            }
            self.ready = false;
        }

        if !self.ready {
            self.next_probe = Instant::MIN;
            self.next_poll = Instant::MIN;
            self.unavailable_since = None;
        }
    }

    async fn set_suspend(&mut self, suspend: bool) -> bool {
        // Addressing a suspended IQS5xx deliberately NACKs once. read() owns
        // the required >=150 us retry, then this same communication session
        // clears SUSPEND before END_COMMS as required by the datasheet.
        let mut control = [0u8; 1];
        if !self.read(REG_SYSTEM_CONTROL_1, &mut control).await {
            return false;
        }
        let value = if suspend {
            control[0] | SYSTEM_CONTROL_1_SUSPEND
        } else {
            control[0] & !SYSTEM_CONTROL_1_SUSPEND
        };
        let wrote = self.write_u8(REG_SYSTEM_CONTROL_1, value).await;
        let ended = self.end_session().await;
        wrote && ended
    }

    async fn read_motion(&mut self) -> TouchReadResult {
        let mut data = [0u8; TOUCH_EVENT_BLOCK_LEN];
        if !self.read(REG_PREVIOUS_CYCLE_TIME, &mut data).await {
            return TouchReadResult::ReadFailed;
        }

        let previous_cycle_time = data[0];
        let gesture_0 = data[1];
        let gesture_1 = data[2];
        let system_info_0 = data[3];
        let system_info_1 = data[4];
        let number_of_fingers = data[5];
        let movement_or_scroll =
            (system_info_1 & SYSTEM_INFO_1_TP_MOVEMENT) != 0 || (gesture_1 & GESTURE_1_SCROLL) != 0;
        let x = if movement_or_scroll {
            i16::from_be_bytes([data[6], data[7]])
        } else {
            0
        };
        let y = if movement_or_scroll {
            i16::from_be_bytes([data[8], data[9]])
        } else {
            0
        };

        if (system_info_0 & SYSTEM_INFO_0_SHOW_RESET) != 0 {
            let _ = self.write_u8(REG_SYSTEM_CONTROL_0, SYSTEM_CONTROL_0_ACK_RESET).await;
            let _ = self.end_session().await;
            self.reset();
            return TouchReadResult::NoMotion;
        }

        if !self.end_session().await {
            return TouchReadResult::ReadFailed;
        }

        // Finger counts and deltas are trustworthy only while the controller
        // scans for touch. Low-power transition frames and ATI/re-ATI frames can
        // retain stale fingers and movement, which previously surfaced as a
        // phantom scroll after the pad had already been released.
        let charging_mode = system_info_0 & SYSTEM_INFO_0_CHARGING_MODE;
        let scanning_for_touch = charging_mode == CHARGING_MODE_ACTIVE || charging_mode == CHARGING_MODE_IDLE_TOUCH;
        if !scanning_for_touch || (system_info_0 & (SYSTEM_INFO_0_ATI_ERROR | SYSTEM_INFO_0_REATI_OCCURRED)) != 0 {
            self.clear_motion_state();
            return TouchReadResult::NoMotion;
        }

        self.multi_finger_samples = if number_of_fingers >= 2 {
            self.multi_finger_samples.saturating_add(1)
        } else {
            0
        };
        let two_fingers_settled = self.multi_finger_samples >= TOUCH_SCROLL_CONFIRM_SAMPLES;

        let gestures_enabled = module_settings::touch_gestures_enabled(self.side);

        if let Some(state) = self.hold.update(
            gestures_enabled,
            gesture_0,
            number_of_fingers,
            Instant::now().as_millis() as u32,
        ) {
            self.send_gesture_state(state);
        }

        if gestures_enabled && (gesture_0 & GESTURE_0_SINGLE_TAP) != 0 {
            return TouchReadResult::Gesture { buttons: BUTTON_LEFT };
        }

        // Keep the IQS5xx/QMK guard that suppresses duplicate two-finger taps.
        if gestures_enabled && (gesture_1 & GESTURE_1_TWO_FINGER_TAP) != 0 && previous_cycle_time != 0 {
            return TouchReadResult::Gesture { buttons: BUTTON_RIGHT };
        }

        if gestures_enabled && two_fingers_settled && ((gesture_1 & GESTURE_1_SCROLL) != 0 || x != 0 || y != 0) {
            return match scroll_delta(x, y) {
                Some((h, v)) => TouchReadResult::Scroll { h, v },
                None => TouchReadResult::Contact,
            };
        }

        if number_of_fingers == 0 {
            return TouchReadResult::NoMotion;
        }
        if number_of_fingers != 1 || (x == 0 && y == 0) {
            // A stationary finger is still activity. Keeping the host poll at
            // 8 ms here prevents the first real delta after LP2 from arriving
            // in a burst of slow, stale samples.
            return TouchReadResult::Contact;
        }

        TouchReadResult::Motion {
            x,
            y: y.saturating_neg(),
        }
    }

    fn reset(&mut self) {
        let now = Instant::now();
        self.ready = false;
        self.suspended = false;
        self.read_failures = 0;
        self.clear_motion_state();
        self.last_report = Instant::MIN;
        self.last_activity = Instant::MIN;
        self.poll_interval = Duration::from_millis(REPORT_RATE_ACTIVE_MS as u64);
        self.schedule_next_probe(now);
    }

    async fn deactivate(&mut self) {
        if self.ready && !self.suspended {
            self.suspended = self.set_suspend(true).await;
        }
        self.ready = false;
        self.read_failures = 0;
        self.clear_motion_state();
        self.last_report = Instant::MIN;
        self.last_activity = Instant::MIN;
        self.next_probe = Instant::MIN;
        self.next_poll = Instant::MIN;
        self.poll_interval = Duration::from_millis(REPORT_RATE_ACTIVE_MS as u64);
        self.unavailable_since = None;
    }

    fn clear_motion_state(&mut self) {
        self.release_hold();
        self.multi_finger_samples = 0;
        self.acc_x = 0;
        self.acc_y = 0;
    }

    fn schedule_next_probe(&mut self, now: Instant) {
        let unavailable_since = *self.unavailable_since.get_or_insert(now);
        let interval = if now.duration_since(unavailable_since) < TOUCH_FAST_PROBE_WINDOW {
            TOUCH_FAST_PROBE_INTERVAL
        } else {
            TOUCH_SLOW_PROBE_INTERVAL
        };
        self.next_probe = now + interval;
        self.next_poll = Instant::MIN;
    }

    fn send_gesture(&self, buttons: u8) {
        self.send_gesture_state(i16::from(buttons));
    }

    fn release_hold(&mut self) {
        if let Some(state) = self.hold.update(false, 0, 0, 0) {
            self.send_gesture_state(state);
        }
    }

    fn send_gesture_state(&self, state: i16) {
        // Keep legacy pulses distinct from sustained hold/release state.
        publish_event(PointingEvent {
            device_id: self.device_id,
            axes: [
                relative_axis(Axis::X, 0),
                relative_axis(Axis::Y, 0),
                relative_axis(Axis::Z, state),
            ],
        });
    }

    fn send_scroll(&self, h: i16, v: i16) {
        publish_event(PointingEvent {
            device_id: self.device_id,
            axes: [
                relative_axis(Axis::H, h),
                relative_axis(Axis::V, v),
                relative_axis(Axis::Z, 0),
            ],
        });
    }

    fn send_accumulated_motion(&mut self) {
        if self.acc_x == 0 && self.acc_y == 0 {
            return;
        }

        let report_x = self.acc_x.clamp(i8::MIN as i32, i8::MAX as i32) as i16;
        let report_y = self.acc_y.clamp(i8::MIN as i32, i8::MAX as i32) as i16;
        self.acc_x -= report_x as i32;
        self.acc_y -= report_y as i32;

        publish_event(PointingEvent {
            device_id: self.device_id,
            axes: [
                relative_axis(Axis::X, report_x),
                relative_axis(Axis::Y, report_y),
                relative_axis(Axis::Z, 0),
            ],
        });
    }

    async fn read_u16(&mut self, reg: u16) -> Option<u16> {
        let mut buf = [0u8; 2];
        if self.read(reg, &mut buf).await {
            Some(u16::from_be_bytes(buf))
        } else {
            None
        }
    }

    async fn read(&mut self, reg: u16, out: &mut [u8]) -> bool {
        let address = reg.to_be_bytes();
        if I2c::write_read(&mut self.i2c, IQS5XX_ADDR, &address, out).await.is_ok() {
            return true;
        }

        // IQS5xx deliberately NACKs the first address while waking from LP or
        // suspend. The datasheet requires a retry after at least 150 us.
        Timer::after(Duration::from_micros(200)).await;
        I2c::write_read(&mut self.i2c, IQS5XX_ADDR, &address, out).await.is_ok()
    }

    async fn write_u8(&mut self, reg: u16, val: u8) -> bool {
        let r = reg.to_be_bytes();
        I2c::write(&mut self.i2c, IQS5XX_ADDR, &[r[0], r[1], val]).await.is_ok()
    }

    async fn write_u16(&mut self, reg: u16, val: u16) -> bool {
        let r = reg.to_be_bytes();
        let v = val.to_be_bytes();
        I2c::write(&mut self.i2c, IQS5XX_ADDR, &[r[0], r[1], v[0], v[1]])
            .await
            .is_ok()
    }

    async fn end_session(&mut self) -> bool {
        let r = REG_END_COMMS.to_be_bytes();
        I2c::write(&mut self.i2c, IQS5XX_ADDR, &[r[0], r[1], 0]).await.is_ok()
    }
}

fn side_for_device_id(device_id: u8) -> u8 {
    match device_id {
        2 => 0,
        3 => 1,
        _ => device_id.min(1),
    }
}

enum TouchReadResult {
    Motion { x: i16, y: i16 },
    Gesture { buttons: u8 },
    Scroll { h: i16, v: i16 },
    Contact,
    NoMotion,
    ReadFailed,
}

fn relative_axis(axis: Axis, value: i16) -> AxisEvent {
    AxisEvent {
        typ: AxisValType::Rel,
        axis,
        value,
    }
}

fn scroll_delta(x: i16, y: i16) -> Option<(i16, i16)> {
    // IQS5xx and the original K:04 backend report only one scroll direction
    // per sample, with horizontal motion taking priority.
    if x != 0 {
        let h = x / SCROLL_DIVISOR;
        return (h != 0).then_some((h, 0));
    }
    if y != 0 {
        let v = y / SCROLL_DIVISOR;
        return (v != 0).then_some((0, v));
    }
    None
}

fn touch_idle_registers(power_saving: bool) -> (u16, u8) {
    if power_saving {
        (REPORT_RATE_IDLE_MS, IDLE_MODE_TIMEOUT_SECS)
    } else {
        // IQS5xx timeout 255 disables the autonomous idle-to-LP transition.
        (REPORT_RATE_ACTIVE_MS, u8::MAX)
    }
}

fn touch_poll_interval(idle_for: Duration, power_saving: bool) -> Duration {
    if !power_saving {
        return Duration::from_millis(REPORT_RATE_ACTIVE_MS as u64);
    }
    let interval_ms = if idle_for < TOUCH_ACTIVE_POLL_WINDOW {
        REPORT_RATE_ACTIVE_MS
    } else if idle_for < TOUCH_IDLE_POLL_WINDOW {
        REPORT_RATE_IDLE_MS
    } else if idle_for < TOUCH_LP1_POLL_WINDOW {
        REPORT_RATE_LP1_MS
    } else {
        REPORT_RATE_LP2_MS
    };
    Duration::from_millis(interval_ms as u64)
}

impl Runnable for Touchpad {
    async fn run(&mut self) -> ! {
        self.run_loop().await
    }
}

fn clamp_motion_accum(value: i32) -> i32 {
    value.clamp(-TOUCH_MOTION_ACCUM_LIMIT, TOUCH_MOTION_ACCUM_LIMIT)
}
