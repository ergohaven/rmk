use rmk::event::{ConnectionStatus, ConnectionType};
use rmk::k;
use rmk::test_support::test_block_on;
use rmk::types::action::{Action, KeyAction};
use rmk::types::ble::BleState;
use rmk::types::connection::UsbState;
use rmk::types::constants::NUM_BLE_PROFILE;
use rmk::types::keycode::HidKeyCode;
use rmk::types::modifier::ModifierCombination;

use crate::simulator::SimKeyboard;

async fn keyboard() -> SimKeyboard {
    let mut keys = [[[KeyAction::Transparent; 6]; 1]; 5];
    keys[0][0] = [
        k!(LCtrl),
        k!(Space),
        KeyAction::Single(Action::LayerToggle(1)),
        KeyAction::Single(Action::LayerOn(3)),
        KeyAction::Single(Action::LayerOn(4)),
        k!(RCtrl),
    ];
    keys[1][0][0] = k!(LGui);
    keys[2][0][0] = k!(LAlt);
    keys[3][0][0] = k!(F1);
    keys[3][0][1] = KeyAction::Single(Action::User(1));
    keys[4][0][0] = k!(Left);
    keys[4][0][1] = KeyAction::Single(Action::User(38)); // Prefer USB
    keys[4][0][2] = KeyAction::Single(Action::User(37)); // Prefer Bluetooth
    SimKeyboard::builder(keys).build().await
}

fn ble_connected(profile: u8) -> ConnectionStatus {
    let mut status = ConnectionStatus::new();
    status.ble.profile = profile;
    status.ble.state = BleState::Connected;
    status
}

fn profile_zero_overlay() -> [u8; NUM_BLE_PROFILE] {
    let mut layers = [0; NUM_BLE_PROFILE];
    layers[0] = 1;
    layers
}

impl SimKeyboard {
    fn toggle_overlay(&mut self) -> &mut Self {
        self.tap(0, 2, 10)
    }

    fn select_usb(&mut self) {
        self.press(0, 4).tap(0, 1, 10).release(0, 4).delay(1);
    }

    async fn run_with_profile_zero_overlay(&mut self) {
        self.run_with_profile_layers(ConnectionStatus::new(), &profile_zero_overlay())
            .await;
    }
}

fn tap_and_expect_modifier(kb: &mut SimKeyboard, modifier: ModifierCombination) {
    kb.tap(0, 0, 10)
        .expect_keys_with_mods(modifier.into_bits(), [])
        .expect_keys([]);
}

#[test]
fn startup_reads_an_already_connected_profile_without_waiting_for_an_event() {
    test_block_on(async {
        let mut kb = keyboard().await;
        tap_and_expect_modifier(&mut kb, ModifierCombination::LGUI);
        kb.run_with_profile_layers(ble_connected(0), &profile_zero_overlay())
            .await;
    });
}

#[test]
fn profile_outside_the_mapping_uses_the_base_layer() {
    test_block_on(async {
        let mut kb = keyboard().await;
        tap_and_expect_modifier(&mut kb, ModifierCombination::LCTRL);
        kb.run_with_profile_layers(ble_connected(NUM_BLE_PROFILE as u8), &profile_zero_overlay())
            .await;
    });
}

#[test]
fn first_connection_applies_the_overlay_and_transparent_keys_keep_their_bindings() {
    test_block_on(async {
        let mut kb = keyboard().await;
        tap_and_expect_modifier(kb.connection(ble_connected(0)), ModifierCombination::LGUI);
        kb.tap(0, 1, 10).expect_keys([HidKeyCode::Space]).expect_keys([]);
        kb.tap(0, 5, 10)
            .expect_keys_with_mods(ModifierCombination::RCTRL.into_bits(), [])
            .expect_keys([]);
        kb.run_with_profile_zero_overlay().await;
    });
}

#[test]
fn switching_profiles_preserves_held_function_layers() {
    test_block_on(async {
        let mut kb = keyboard().await;
        kb.with_ergohaven_user_keys();
        kb.press(0, 3).tap(0, 1, 10).connection(ble_connected(1));
        kb.tap(0, 0, 10).expect_keys([HidKeyCode::F1]).expect_keys([]);
        kb.press(0, 4)
            .tap(0, 0, 10)
            .expect_keys([HidKeyCode::Left])
            .expect_keys([]);
        kb.release(0, 4)
            .tap(0, 0, 10)
            .expect_keys([HidKeyCode::F1])
            .expect_keys([]);
        tap_and_expect_modifier(kb.release(0, 3), ModifierCombination::LCTRL);
        kb.run_with_profile_layers(ble_connected(0), &profile_zero_overlay())
            .await;
        assert_eq!(kb.ble_profile_actions(), ["Switch(1)"]);
    });
}

#[test]
fn holding_a_profile_key_through_an_overlay_only_clears_that_slot() {
    test_block_on(async {
        let mut kb = keyboard().await;
        kb.with_ergohaven_user_keys();
        let mut both = ble_connected(1);
        both.ble.bonded = true;
        both.usb = UsbState::Configured;
        both.preferred = ConnectionType::Ble;
        kb.press(0, 3).delay(50).tap(0, 1, 5100).release(0, 3);
        kb.run_with_profile_layers(both, &[1; NUM_BLE_PROFILE]).await;
        assert_eq!(kb.ble_profile_actions(), ["ClearSlot(1)", "Switch(1)", "Switch(1)"]);
    });
}

#[test]
fn manual_override_survives_sleep_and_reselection_until_the_profile_changes() {
    test_block_on(async {
        let mut kb = keyboard().await;
        let mut sleeping = ble_connected(1);
        sleeping.ble.state = BleState::Sleeping;
        kb.toggle_overlay().connection(ble_connected(1)).connection(sleeping);
        tap_and_expect_modifier(&mut kb, ModifierCombination::LGUI);
        tap_and_expect_modifier(kb.connection(ble_connected(1)), ModifierCombination::LGUI);
        tap_and_expect_modifier(kb.connection(ble_connected(2)), ModifierCombination::LCTRL);
        kb.run_with_profile_layers(ble_connected(1), &profile_zero_overlay())
            .await;
    });
}

#[test]
fn usb_reports_the_key_release_and_base_modifier_after_switching_from_ble() {
    test_block_on(async {
        let mut kb = keyboard().await;
        let mut both = ble_connected(0);
        both.usb = UsbState::Configured;
        tap_and_expect_modifier(kb.connection(both), ModifierCombination::LCTRL);
        both.preferred = ConnectionType::Ble;
        kb.connection(both)
            .press(0, 0)
            .expect_keys_with_mods(ModifierCombination::LGUI.into_bits(), []);
        both.preferred = ConnectionType::Usb;
        kb.connection(both).release(0, 0).expect_keys([]);
        tap_and_expect_modifier(&mut kb, ModifierCombination::LCTRL);
        kb.run_with_profile_zero_overlay().await;
    });
}

#[test]
fn each_profile_selects_its_configured_layer_including_zero() {
    test_block_on(async {
        let mut kb = keyboard().await;
        let layers = core::array::from_fn(|slot| [2, 0, 1][slot % 3]);
        for (slot, layer) in layers.iter().enumerate() {
            let expected = [
                ModifierCombination::LCTRL,
                ModifierCombination::LGUI,
                ModifierCombination::LALT,
            ][*layer as usize];
            tap_and_expect_modifier(kb.connection(ble_connected(slot as u8)), expected);
        }
        kb.run_with_profile_layers(ConnectionStatus::new(), &layers).await;
    });
}

#[test]
fn first_usb_connection_clears_an_overlay_toggled_while_disconnected() {
    test_block_on(async {
        let mut kb = keyboard().await;
        let mut usb = ConnectionStatus::new();
        usb.usb = UsbState::Configured;
        kb.toggle_overlay().delay(10);
        tap_and_expect_modifier(kb.connection(usb), ModifierCombination::LCTRL);
        kb.run_with_profile_zero_overlay().await;
    });
}

#[test]
fn reconnecting_usb_clears_an_overlay_toggled_while_disconnected() {
    test_block_on(async {
        let mut kb = keyboard().await;
        let mut host = ConnectionStatus::new();
        host.ble.state = BleState::Advertising;
        host.usb = UsbState::Configured;
        tap_and_expect_modifier(kb.connection(host), ModifierCombination::LCTRL);

        // Reconnecting USB used to keep the offline toggle and send GUI instead of Ctrl.
        host.usb = UsbState::Disabled;
        kb.connection(host).toggle_overlay().delay(10);
        host.usb = UsbState::Configured;
        tap_and_expect_modifier(kb.connection(host), ModifierCombination::LCTRL);
        kb.run_with_profile_zero_overlay().await;
    });
}

#[test]
fn selecting_usb_without_a_cable_discards_the_active_ble_override() {
    test_block_on(async {
        let mut kb = keyboard().await;
        kb.with_ergohaven_user_keys();
        let mut host = ble_connected(0);
        host.preferred = ConnectionType::Ble;
        tap_and_expect_modifier(kb.connection(host), ModifierCombination::LGUI);
        tap_and_expect_modifier(kb.toggle_overlay(), ModifierCombination::LCTRL);

        // BLE stayed active without a cable, so selecting USB left the key sending Ctrl.
        kb.select_usb();
        tap_and_expect_modifier(&mut kb, ModifierCombination::LGUI);

        // Selecting Bluetooth again should keep the restored mapping.
        kb.press(0, 4).tap(0, 2, 10).release(0, 4).delay(1);
        tap_and_expect_modifier(&mut kb, ModifierCombination::LGUI);
        kb.run_with_profile_zero_overlay().await;
    });
}

#[test]
fn reselecting_usb_resets_overrides_with_and_without_a_cable() {
    test_block_on(async {
        let mut kb = keyboard().await;
        kb.with_ergohaven_user_keys();
        let mut host = ble_connected(0);
        host.preferred = ConnectionType::Usb;

        // With USB already preferred, the USB key used to leave the BLE thumb key on Ctrl.
        tap_and_expect_modifier(kb.connection(host).toggle_overlay(), ModifierCombination::LCTRL);
        tap_and_expect_modifier(kb.connection(host), ModifierCombination::LCTRL);
        kb.select_usb();
        tap_and_expect_modifier(&mut kb, ModifierCombination::LGUI);

        host.usb = UsbState::Configured;
        tap_and_expect_modifier(kb.connection(host).toggle_overlay(), ModifierCombination::LGUI);
        kb.select_usb();
        tap_and_expect_modifier(&mut kb, ModifierCombination::LCTRL);
        kb.run_with_profile_zero_overlay().await;
    });
}

#[test]
fn temporary_usb_fallback_restores_the_manual_override_only_on_the_same_profile() {
    test_block_on(async {
        let mut kb = keyboard().await;
        let mut both = ble_connected(0);
        both.usb = UsbState::Configured;
        both.preferred = ConnectionType::Ble;
        let mut fallback = both;
        fallback.ble.state = BleState::Sleeping;

        // Disable the shared overlay, then let USB cover a BLE reconnect.
        tap_and_expect_modifier(kb.connection(both).toggle_overlay(), ModifierCombination::LCTRL);
        tap_and_expect_modifier(kb.connection(fallback), ModifierCombination::LCTRL);
        tap_and_expect_modifier(kb.connection(both), ModifierCombination::LCTRL);

        // Switching hosts resets the override even when both use the same layer.
        kb.connection(fallback);
        both.ble.profile = 1;
        tap_and_expect_modifier(kb.connection(both), ModifierCombination::LGUI);

        // Explicitly choosing USB during fallback also ends the override.
        fallback.ble.profile = 1;
        kb.toggle_overlay().delay(10).connection(fallback);
        fallback.preferred = ConnectionType::Usb;
        tap_and_expect_modifier(kb.connection(fallback).connection(both), ModifierCombination::LGUI);
        kb.run_with_profile_layers(ConnectionStatus::new(), &[1; NUM_BLE_PROFILE])
            .await;
    });
}

#[test]
fn wake_key_after_advertising_timeout_uses_the_selected_profile() {
    test_block_on(async {
        let mut kb = keyboard().await;
        let mut host = ble_connected(0);
        host.ble.bonded = true;
        host.ble.state = BleState::Advertising;
        kb.connection(host);
        host.ble.state = BleState::Sleeping;
        // After advertising timed out, the buffered wake key used to send Ctrl instead of GUI.
        kb.connection(host).tap(0, 0, 10).delay(1);
        host.ble.state = BleState::Connected;
        kb.connection(host)
            .expect_keys_with_mods(ModifierCombination::LGUI.into_bits(), [])
            .expect_keys([]);
        kb.run_with_profile_zero_overlay().await;
    });
}

#[test]
fn unplugging_usb_while_ble_sleeps_restores_the_overlay_before_the_wake_key() {
    test_block_on(async {
        let mut kb = keyboard().await;
        let mut host = ble_connected(0);
        host.ble.bonded = true;
        host.preferred = ConnectionType::Ble;
        host.usb = UsbState::Configured;
        tap_and_expect_modifier(kb.connection(host), ModifierCombination::LGUI);
        host.ble.state = BleState::Sleeping;
        tap_and_expect_modifier(kb.connection(host), ModifierCombination::LCTRL);
        // Unplugging USB used to leave the wake key on Ctrl until BLE reconnected.
        host.usb = UsbState::Disabled;
        tap_and_expect_modifier(kb.connection(host), ModifierCombination::LGUI);
        host.ble.state = BleState::Connected;
        tap_and_expect_modifier(kb.connection(host), ModifierCombination::LGUI);
        kb.run_with_profile_zero_overlay().await;
    });
}

#[test]
fn switching_to_an_unavailable_profile_clears_the_override_while_usb_stays_active() {
    test_block_on(async {
        let mut kb = keyboard().await;
        kb.with_ergohaven_user_keys();
        let mut host = ble_connected(0);
        host.usb = UsbState::Configured;
        tap_and_expect_modifier(kb.connection(host), ModifierCombination::LCTRL);
        tap_and_expect_modifier(kb.toggle_overlay(), ModifierCombination::LGUI);

        // The slot change used to leave USB sending GUI because the output stayed on USB.
        kb.press(0, 3).tap(0, 1, 10).release(0, 3).delay(10);
        host.ble.profile = 1;
        host.ble.state = BleState::Inactive;
        kb.connection(host);
        host.ble.state = BleState::Advertising;
        tap_and_expect_modifier(kb.connection(host), ModifierCombination::LCTRL);
        kb.run_with_profile_zero_overlay().await;
        assert_eq!(kb.ble_profile_actions(), ["Switch(1)"]);
    });
}

#[test]
fn visiting_an_unavailable_profile_discards_the_previous_manual_override() {
    test_block_on(async {
        let mut kb = keyboard().await;
        tap_and_expect_modifier(
            kb.connection(ble_connected(0)).toggle_overlay(),
            ModifierCombination::LCTRL,
        );
        // Visiting an unreachable slot used to leave the original profile's overlay disabled.
        for slot in [1, 0] {
            let mut host = ble_connected(slot);
            host.ble.state = BleState::Inactive;
            kb.connection(host);
            host.ble.state = BleState::Advertising;
            kb.connection(host);
        }
        tap_and_expect_modifier(kb.connection(ble_connected(0)), ModifierCombination::LGUI);
        kb.run_with_profile_zero_overlay().await;
    });
}
