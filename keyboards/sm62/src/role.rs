//! Universal-role helpers: the primary election and the split matrix geometry,
//! ported from feat/phenom-universal-fw (PR #97) minus the K:04 module ids
//! (SM62 has no trackball/touchpad).

use embassy_futures::select::{Either, select};
use rmk::split::PeripheralMatrixConfig;

/// The half whose USB the host configures wins the election: `configured`
/// resolves when this half's USB stack is configured by the host, `deadline`
/// when the election window closes without it. True = this half becomes the
/// split central (primary), false = it becomes the peripheral.
pub async fn primary(
    configured: impl core::future::Future<Output = ()>,
    deadline: impl core::future::Future<Output = ()>,
) -> bool {
    matches!(select(configured, deadline).await, Either::First(()))
}

/// The other (non-USB-primary) half's matrix window: absolute rows 0..rows,
/// this half is the primary so the link events arrive local to the peripheral.
pub const fn matrix_config(right: bool, rows: usize, cols: usize) -> PeripheralMatrixConfig {
    PeripheralMatrixConfig {
        rows: (rows / 2) as u8,
        cols: cols as u8,
        row_offset: if right { (rows / 2) as u8 } else { 0 },
        col_offset: 0,
    }
}
