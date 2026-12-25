#![no_main]
#![no_std]

//! Ergohaven Qube dongle — USB HID central + ST7789 status screen.
//!
//! Build: `cargo make uf2-qube`

#[path = "../../common/default_layer_names.rs"]
mod default_layer_names;
#[cfg(classic_encoder_settings)]
#[cfg_attr(k03_qube_global, path = "k03_encoder_settings.rs")]
#[cfg_attr(imperial_qube_global, path = "imperial_encoder_settings.rs")]
#[cfg_attr(
    not(any(k03_qube_global, imperial_qube_global)),
    path = "../../common/encoder_device_settings.rs"
)]
mod encoder_device_settings;
#[allow(dead_code)]
#[path = "../../common/layer_names.rs"]
mod layer_names;
mod qube_display;
mod qube_settings;
#[cfg(velvet_pointing)]
#[path = "../../common/velvet_device_settings.rs"]
mod velvet_device_settings;
#[cfg(velvet_pointing)]
#[allow(dead_code)]
#[path = "../../common/velvet_pointing.rs"]
mod velvet_pointing;

include!(concat!(env!("OUT_DIR"), "/qube_profile_generated.rs"));

use rmk::macros::rmk_central;

#[rmk_central]
mod keyboard_central {
    #[cfg(classic_encoder_settings)]
    #[register_processor]
    fn encoder_settings_sync() -> crate::encoder_device_settings::EncoderSettingsSync {
        crate::encoder_device_settings::EncoderSettingsSync::new()
    }

    add_interrupt! {
        SPI2 => ::embassy_nrf::spim::InterruptHandler<::embassy_nrf::peripherals::SPI2>;
    }

    #[register_processor]
    fn display_processor() -> crate::qube_display::DongleScreen<'_, '_, Irqs> {
        crate::qube_display::create_processor(
            p.SPI2, p.P1_11, p.P1_10, p.P1_13, p.P0_28, p.P0_03, p.P0_02, p.PWM0, Irqs, &keymap,
        )
    }

    #[cfg(velvet_pointing)]
    #[register_processor]
    fn pointing_mode() -> crate::velvet_pointing::VelvetPointingMode {
        crate::velvet_pointing::VelvetPointingMode::new()
    }

    #[cfg(velvet_pointing)]
    #[register_processor]
    fn settings_broadcast() -> crate::velvet_device_settings::VelvetSettingsBroadcast {
        crate::velvet_device_settings::VelvetSettingsBroadcast::new()
    }

    #[register_processor]
    fn ergohaven_user_keys() -> ::rmk::processor::builtin::ergohaven::ErgohavenUserKeys {
        ::rmk::processor::builtin::ergohaven::ErgohavenUserKeys::new()
    }
}
