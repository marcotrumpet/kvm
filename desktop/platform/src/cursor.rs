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

/// A PNG as straight RGBA pixels, with its width and height.
#[cfg(target_os = "linux")]
pub fn decode_png(png: &[u8]) -> Option<(Vec<u8>, usize, usize)> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(png));
    decoder.set_transformations(png::Transformations::normalize_to_color8() | png::Transformations::ALPHA);
    let mut reader = decoder.read_info().ok()?;
    let mut data = vec![0; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut data).ok()?;
    data.truncate(info.buffer_size());
    let rgba = match info.color_type {
        png::ColorType::Rgba => data,
        png::ColorType::GrayscaleAlpha => data.chunks_exact(2).flat_map(|p| [p[0], p[0], p[0], p[1]]).collect(),
        _ => return None,
    };
    Some((rgba, info.width as usize, info.height as usize))
}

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
