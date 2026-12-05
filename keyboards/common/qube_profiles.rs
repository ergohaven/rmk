//! Authoritative Qube model policy shared by build scripts and screen adapters.
//! No standalone/half profile, protocol, storage schema or Cargo feature policy.
#[derive(Clone, Copy)]
pub struct Profile {
    pub product_id: u16,
    pub screen: ScreenPolicy,
    pub encoder_count: usize,
    pub static_keymap: bool,
    pub remove_adjust_outputs: bool,
}
pub const PROFILES: [Profile; 7] = [
    Profile {
        product_id: 0x0036,
        screen: CLASSIC_SCREEN,
        encoder_count: 0,
        static_keymap: false,
        remove_adjust_outputs: false,
    },
    Profile {
        product_id: 0x0070,
        screen: CLASSIC_SCREEN,
        encoder_count: 6,
        static_keymap: true,
        remove_adjust_outputs: false,
    },
    Profile {
        product_id: 0x0044,
        screen: CLASSIC_SCREEN,
        encoder_count: 2,
        static_keymap: true,
        remove_adjust_outputs: false,
    },
    Profile {
        product_id: 0x00BE,
        screen: CLASSIC_SCREEN,
        encoder_count: 0,
        static_keymap: true,
        remove_adjust_outputs: false,
    },
    Profile {
        product_id: 0x0071,
        screen: K04_SCREEN,
        encoder_count: 0,
        static_keymap: true,
        remove_adjust_outputs: false,
    },
    Profile {
        product_id: 0x0072,
        screen: K04_SCREEN,
        encoder_count: 0,
        static_keymap: true,
        remove_adjust_outputs: true,
    },
    Profile {
        product_id: 0x0073,
        screen: K04_SCREEN,
        encoder_count: 0,
        static_keymap: true,
        remove_adjust_outputs: true,
    },
];
pub fn lookup(product_id: u16) -> Option<Profile> {
    PROFILES.iter().copied().find(|p| p.product_id == product_id)
}

/// Preserved family presentation/scheduling policies; no per-model copies.
#[derive(Clone, Copy)]
pub struct ScreenPolicy {
    pub unicode: bool,
    pub x_offset: i32,
    pub clear_full_stripe: bool,
    pub fast_modifiers: bool,
    pub pointing_quiet_ms: u64,
    pub default_settings: [u8; 3],
}
pub const CLASSIC_SCREEN: ScreenPolicy = ScreenPolicy {
    unicode: false,
    x_offset: 0,
    clear_full_stripe: false,
    fast_modifiers: true,
    pointing_quiet_ms: 100,
    default_settings: [100, 1, 1],
};
pub const K04_SCREEN: ScreenPolicy = ScreenPolicy {
    unicode: true,
    x_offset: 5,
    clear_full_stripe: true,
    fast_modifiers: false,
    pointing_quiet_ms: 0,
    default_settings: [100, 0, 1],
};
