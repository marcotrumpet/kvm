//! The code an iPhone or iPad scans to pair.

use qrcodegen::{QrCode, QrCodeEcc};

/// The code for `data`: how many modules on a side, and which are dark, row by row.
pub fn code(data: &str) -> Option<(usize, Vec<bool>)> {
    let code = QrCode::encode_text(data, QrCodeEcc::Medium).ok()?;
    let dark = (0..code.size()).flat_map(|y| (0..code.size()).map(move |x| (x, y)));
    Some((code.size() as usize, dark.map(|(x, y)| code.get_module(x, y)).collect()))
}
