// Thin settings/family adapter. All production rendering, SPI and scheduling
// live in the common screen engine; wiring is unchanged at create_processor.
use crate::qube_settings as settings;
#[allow(dead_code)]
#[path = "../../common/qube_profiles.rs"]
mod profiles;
const POLICY: profiles::ScreenPolicy = profiles::CLASSIC_SCREEN;
fn display_snapshot() -> [u8; 3] {
    settings::snapshot()
}
include!("../../common/qube_screen.rs");
