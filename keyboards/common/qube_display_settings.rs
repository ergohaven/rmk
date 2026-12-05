//! Qube display policy shared by all seven dongles. Storage and LCD adapters
//! retain their board-owned formats and rendering; there is one live owner.
use core::sync::atomic::{AtomicU8, Ordering};

use embassy_futures::select::{Either, select};
use rmk::channel::channel::Channel;
use rmk::event::{EventSubscriber, SleepStateEvent, SubscribableEvent};

pub struct DisplaySettings {
    values: [AtomicU8; 3],
    backlight_changed: Channel<rmk::RawMutex, (), 1>,
    display_changed: Channel<rmk::RawMutex, (), 1>,
}

/// The hardware adapter retains PWM polarity, channel and configuration.
pub trait Backlight {
    fn set_duty(&mut self, duty: u16);
}

impl DisplaySettings {
    pub const fn new(defaults: [u8; 3]) -> Self {
        Self {
            values: [
                AtomicU8::new(defaults[0]),
                AtomicU8::new(defaults[1]),
                AtomicU8::new(defaults[2]),
            ],
            backlight_changed: Channel::new(),
            display_changed: Channel::new(),
        }
    }

    pub fn snapshot(&self) -> [u8; 3] {
        core::array::from_fn(|i| self.values[i].load(Ordering::Relaxed))
    }

    pub fn get(&self, qsid: u16, out: &mut [u8]) -> Option<usize> {
        let index = usize::from(qsid.checked_sub(336)?);
        *out.first_mut()? = self.values.get(index)?.load(Ordering::Relaxed);
        Some(1)
    }

    pub fn set(&self, qsid: u16, value: &[u8]) -> bool {
        let Some(index) = qsid.checked_sub(336).map(usize::from).filter(|i| *i < 3) else {
            return false;
        };
        let Some(value) = value.first() else {
            return false;
        };
        let value = (*value).min(if index == 0 { 100 } else { 1 });
        if self.values[index].swap(value, Ordering::Relaxed) != value {
            // Wake tokens coalesce, never block SET, and cannot steal a wake
            // from the other consumer. Consumers read the latest target.
            let channel = if index == 0 {
                &self.backlight_changed
            } else {
                &self.display_changed
            };
            let _ = channel.try_send(());
        }
        true
    }

    pub fn restore(&self, values: [u8; 3]) {
        for (index, value) in values.into_iter().enumerate() {
            self.set(336 + index as u16, &[value]);
        }
    }

    pub async fn wait_backlight_changed(&self) {
        self.backlight_changed.receive().await;
    }

    pub async fn wait_display_changed(&self) {
        self.display_changed.receive().await;
    }

    pub async fn run_backlight(&self, hardware: &mut impl Backlight) -> ! {
        // Polled first by the family Runnable join, before LCD initialization.
        // Sleep wins over a simultaneously ready SET; updates during sleep
        // retain their target without relighting the panel.
        let mut sleep_sub = SleepStateEvent::subscriber();
        let mut sleeping = false;
        hardware.set_duty(u16::from(self.snapshot()[0]) * 10);
        loop {
            match select(sleep_sub.next_event(), self.wait_backlight_changed()).await {
                Either::First(event) => sleeping = event.0,
                Either::Second(()) => {}
            }
            hardware.set_duty(if sleeping {
                0
            } else {
                u16::from(self.snapshot()[0]) * 10
            });
        }
    }
}
