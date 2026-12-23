//! What a viewer that draws the pointer itself is told about it (docs/protocol.md, Pointer).

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CursorChange {
    /// Where it is on the display shown (fractions 0..=65535), and which look it has.
    Position { x: u16, y: u16, visible: bool, shape: u32 },
    Look(CursorLook),
}

/// The core's `CursorImage`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorLook {
    pub shape: u32,
    pub hot_x: u16,
    pub hot_y: u16,
    pub width: u16,
    pub height: u16,
    pub display_width: u16,
    pub display_height: u16,
    pub png: Vec<u8>,
}

/// Returns false if it couldn't be sent (try again).
pub type CursorSink = Box<dyn FnMut(CursorChange) -> bool + Send>;

/// RGBA pixels as a PNG.
#[cfg(target_os = "linux")]
pub fn encode_png(rgba: &[u8], width: u32, height: u32) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().ok()?;
    writer.write_image_data(rgba).ok()?;
    writer.finish().ok()?;
    Some(out)
}
