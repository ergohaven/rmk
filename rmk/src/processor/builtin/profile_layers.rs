//! Select a keymap overlay when the active host changes.

use embassy_futures::select::{Either, select};

use crate::NUM_BLE_PROFILE;
use crate::event::{ConnectionStatusChangeEvent, ConnectionType, EventSubscriber, SubscribableEvent};
use crate::keymap::KeyMap;

#[derive(Clone, Copy, PartialEq)]
enum Output {
    Usb,
    Ble(u8),
}

/// Run the optional `[ble].profile_layers` mapping in host profile order.
/// Layer zero requests the base keymap without an overlay.
pub async fn run(keymap: &KeyMap<'_>, layers: &[u8; NUM_BLE_PROFILE]) -> ! {
    let mut changes = ConnectionStatusChangeEvent::subscriber();
    let mut status = crate::state::current_connection_status();
    let mut reset_override = false;
    let mut previous = None;
    let mut suspended = None;
    loop {
        let output = match status.report_transport() {
            Some(ConnectionType::Ble) => Some(Output::Ble(status.ble.profile)),
            Some(ConnectionType::Usb) => Some(Output::Usb),
            // Only a reconnect to the same BLE profile keeps its manual layer changes.
            None if previous == Some(Output::Ble(status.ble.profile)) => previous,
            None => None,
        };
        if output != previous || reset_override {
            if reset_override {
                suspended = None;
            } else if output == Some(Output::Usb)
                && previous == Some(Output::Ble(status.ble.profile))
                && status.preferred == ConnectionType::Ble
            {
                // Keep the manual changes while USB covers a BLE reconnect.
                suspended = Some(layers.map(|layer| keymap.is_layer_active(layer)));
            }
            previous = output;
            let active = match output {
                Some(Output::Ble(slot)) => match suspended.take() {
                    Some(saved) => saved,
                    None => layers.map(|layer| layers.get(usize::from(slot)) == Some(&layer)),
                },
                _ => [false; NUM_BLE_PROFILE],
            };
            for (&layer, enabled) in layers.iter().zip(active) {
                if layer == 0 {
                    continue;
                }
                if enabled {
                    keymap.activate_layer_if_inactive(layer);
                } else {
                    keymap.deactivate_layer_if_active(layer);
                }
            }
        }
        match select(changes.next_event(), crate::state::USB_RESELECTED.wait()).await {
            Either::First(ConnectionStatusChangeEvent(next)) => {
                reset_override = next.ble.profile != status.ble.profile
                    || (next.preferred == ConnectionType::Usb && status.preferred != next.preferred);
                status = next;
            }
            Either::Second(()) => reset_override = true,
        }
    }
}
