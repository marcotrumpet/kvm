//! What happens in the viewer window, on every platform that has one.

use std::path::PathBuf;
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ViewerEvent {
    Closed,
    /// The picture was clicked here, as fractions 0..=65535.
    Clicked { x: u16, y: u16 },
    /// The pointer came into the picture here (with [`Options::hover`]).
    Hovered { x: u16, y: u16 },
    /// Files were dropped on the window.
    Dropped(Vec<PathBuf>),
    /// The window's picture area changed size, in pixels.
    Resized { width: u32, height: u32 },
}

/// Called on the viewer's event thread.
pub type ViewerHandler = Arc<dyn Fn(ViewerEvent) + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Options {
    /// Say when the pointer comes into the picture.
    pub hover: bool,
    /// The peer follows the window's shape: don't give it the first picture's.
    pub keep_shape: bool,
}
