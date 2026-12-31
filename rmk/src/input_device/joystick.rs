use rmk_macro::processor;

use crate::channel::send_hid_report;
use crate::event::PointingEvent;
use crate::hid::{MouseReport, Report};
use crate::input_device::pointing::ALL_POINTING_DEVICES;
use crate::keymap::KeyMap;

#[processor(subscribe = [PointingEvent])]
pub struct JoystickProcessor<'a, const N: usize> {
    /// Only process events from this device id. Use ALL_POINTING_DEVICES (255) to accept all.
    device_id: u8,
    transform: [[i16; N]; N],
    bias: [i16; N],
    keymap: &'a KeyMap<'a>,
    record: [i16; N],
    resolution: u16,
}

impl<'a, const N: usize> JoystickProcessor<'a, N> {
    pub fn new(
        device_id: u8,
        transform: [[i16; N]; N],
        bias: [i16; N],
        resolution: u16,
        keymap: &'a KeyMap<'a>,
    ) -> Self {
        Self {
            device_id,
            transform,
            bias,
            resolution,
            keymap,
            record: [0; N],
        }
    }

    async fn on_pointing_event(&mut self, event: PointingEvent) {
        if self.device_id != ALL_POINTING_DEVICES && event.device_id != self.device_id {
            return;
        }
        for (rec, e) in self.record.iter_mut().zip(event.axes.iter()) {
            *rec = e.value;
        }
        debug!("Joystick info: {:#?}", self.record);
        self.generate_report().await;
    }

    async fn generate_report(&mut self) {
        let mut report = [0i16; N];

        debug!("JoystickProcessor::generate_report: record = {:?}", self.record);
        for (rec, b) in self.record.iter_mut().zip(self.bias.iter()) {
            *rec = rec.saturating_add(*b);
        }

        for (rep, transform) in report.iter_mut().zip(self.transform.iter()) {
            for (w, v) in transform.iter().zip(self.record) {
                if *w == 0 {
                    // ignore zero weight
                    continue;
                }
                *rep = rep.saturating_add(v.saturating_div(*w));
                *rep = *rep - *rep % self.resolution as i16;
            }
        }

        debug!("JoystickProcessor::generate_report: report = {:?}", report);
        let (x, y) = (report[0], report[1]);
        if x == 0 && y == 0 {
            return;
        }

        // Send mouse report directly
        send_hid_report(Report::MouseReport(MouseReport {
            buttons: self.keymap.mouse_buttons(),
            x,
            y,
            wheel: 0,
            pan: 0,
        }))
        .await;
    }
}

#[cfg(all(test, not(feature = "_no_usb")))]
mod tests {
    use rmk_types::connection::UsbState;

    use super::*;
    use crate::channel::USB_REPORT_CHANNEL;
    use crate::config::{BehaviorConfig, PositionalConfig};
    use crate::keymap::{KeyMap, KeymapData};
    use crate::test_support::test_block_on as block_on;

    #[test]
    fn zero_motion_does_not_emit_a_mouse_report() {
        block_on(async {
            let mut data = KeymapData::<1, 1, 1>::new([[[crate::k!(A)]]]);
            let mut behavior = BehaviorConfig::default();
            let positional = PositionalConfig::<1, 1>::default();
            let keymap = KeyMap::new(&mut data, &mut behavior, &positional).await;
            let mut joystick = JoystickProcessor::<2>::new(0, [[1, 0], [0, 1]], [0, 0], 1, &keymap);
            crate::state::set_usb_state(UsbState::Configured);
            USB_REPORT_CHANNEL.clear();

            joystick.generate_report().await;
            assert!(USB_REPORT_CHANNEL.try_receive().is_err());

            joystick.record[0] = 1;
            joystick.generate_report().await;
            let report = USB_REPORT_CHANNEL.try_receive().expect("motion report").into_report();
            assert!(matches!(report, Report::MouseReport(MouseReport { x: 1, y: 0, .. })));
            USB_REPORT_CHANNEL.clear();
        });
    }
}
