// Thin settings/family adapter. All production rendering, SPI and scheduling
// live in the common screen engine; wiring is unchanged at create_processor.
use crate::layer_names as settings;
#[allow(dead_code)]
#[path = "../../common/qube_profiles.rs"]
mod profiles;
const POLICY: profiles::ScreenPolicy = profiles::K04_SCREEN;
fn display_snapshot() -> [u8; 3] {
    settings::qube_display_settings()
}
include!("../../common/qube_screen.rs");
