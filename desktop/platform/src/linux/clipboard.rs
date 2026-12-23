//! The clipboard: arboard puts things on it (and serves pastes from a thread of its own);
//! reading is done here, over a connection of its own, to hear about copies (XFixes) instead
//! of asking all the time, to see password managers' marks, and to take pictures as the PNG
//! they already are. Use from one thread.

use std::borrow::Cow;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xfixes::{ConnectionExt as _, SelectionEventMask};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ConnectionExt as _, CreateWindowAux, EventMask, GetPropertyType, Property, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;

use crate::Copied;

x11rb::atom_manager! {
    Atoms: AtomsCookie {
        CLIPBOARD, TARGETS, INCR, UTF8_STRING, KVM_CLIPBOARD,
        HTML: b"text/html",
        PNG: b"image/png",
        FILES: b"text/uri-list",
        PLAIN: b"text/plain;charset=utf-8",
        PASSWORD: b"x-kde-passwordManagerHint",
    }
}

/// How long a program gets to answer, and between pieces of something big.
const ANSWER: Duration = Duration::from_secs(1);
/// More than this isn't shared (the Mac's limit).
const MAX_BYTES: usize = 30 * 1024 * 1024;

pub struct Clipboard {
    board: arboard::Clipboard,
    conn: RustConnection,
    window: Window,
    atoms: Atoms,
    changed: bool,
    /// arboard's window: what it puts there isn't news.
    ours: Window,
}

impl Clipboard {
    pub fn new() -> Result<Self> {
        let board = arboard::Clipboard::new()?;
        let (conn, screen) = RustConnection::connect(None)?;
        let atoms = Atoms::new(&conn)?.reply()?;
        let window = conn.generate_id()?;
        let root = conn.setup().roots[screen].root;
        let events = CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE);
        conn.create_window(0, window, root, 0, 0, 1, 1, 0, WindowClass::INPUT_ONLY, 0, &events)?;
        conn.xfixes_query_version(5, 0)?.reply()?;
        conn.xfixes_select_selection_input(window, atoms.CLIPBOARD, SelectionEventMask::SET_SELECTION_OWNER)?.check()?;
        Ok(Clipboard { board, conn, window, atoms, changed: false, ours: x11rb::NONE })
    }

    /// Whether something was copied here since last asked (not what was set through this).
    pub fn changed(&mut self) -> bool {
        while let Ok(Some(event)) = self.conn.poll_for_event() {
            self.note(&event);
        }
        std::mem::take(&mut self.changed)
    }

    fn note(&mut self, event: &Event) {
        if let Event::XfixesSelectionNotify(e) = event
            && e.owner != x11rb::NONE
        {
            self.changed = e.owner != self.ours;
        }
    }

    /// What was copied, if it may be shared: not what a password manager marked as secret.
    pub fn read(&mut self) -> Option<Copied> {
        let targets = self.fetch(self.atoms.TARGETS).ok()?;
        let targets: Vec<Atom> = targets.chunks_exact(4).map(|b| u32::from_ne_bytes(b.try_into().unwrap())).collect();
        let has = |atom: Atom| targets.contains(&atom);
        if has(self.atoms.PASSWORD) && self.fetch(self.atoms.PASSWORD).is_ok_and(|hint| hint.starts_with(b"secret")) {
            tracing::info!("copied secret not shared");
            return None;
        }
        let files = if has(self.atoms.FILES) { self.files() } else { Vec::new() };
        let mut copied = Copied { files, ..Default::default() };
        if copied.files.is_empty() {
            // Only if offered: some programs answer anything with what they have.
            if [self.atoms.UTF8_STRING, self.atoms.PLAIN, AtomEnum::STRING.into()].into_iter().any(has) {
                copied.text = self.text().filter(|t| !t.is_empty());
            }
            if has(self.atoms.HTML) {
                copied.html = self.fetch(self.atoms.HTML).ok().map(|b| html(&b)).filter(|h| !h.is_empty());
            }
            // Spreadsheets offer a picture of the cells too: only what is just a picture.
            if copied.text.is_none() && has(self.atoms.PNG) {
                copied.png = self
                    .fetch(self.atoms.PNG)
                    .inspect_err(|err| tracing::warn!("reading the copied picture: {err:#}"))
                    .ok()
                    .filter(|png| png.starts_with(b"\x89PNG"));
            }
        }
        (copied != Copied::default()).then_some(copied)
    }

    /// The selection as `target`, waiting for its owner to hand it over.
    fn fetch(&mut self, target: Atom) -> Result<Vec<u8>> {
        let a = self.atoms;
        let property = a.KVM_CLIPBOARD;
        self.conn.delete_property(self.window, property)?;
        self.conn.convert_selection(self.window, a.CLIPBOARD, target, property, x11rb::CURRENT_TIME)?;
        self.conn.flush()?;
        self.wait(|e| match e {
            Event::SelectionNotify(e) if e.target == target => Some(e.property),
            _ => None,
        })
        .and_then(|property| {
            ensure!(property != x11rb::NONE, "not offered");
            Ok(())
        })?;
        let (kind, first) = self.take_property()?;
        if kind != a.INCR {
            return Ok(first);
        }
        // Too big for one go: pieces, each after the last was taken, up to an empty one.
        let mut all = Vec::new();
        loop {
            self.wait(|e| match e {
                Event::PropertyNotify(e) if e.atom == property && e.state == Property::NEW_VALUE => Some(()),
                _ => None,
            })?;
            let (_, piece) = self.take_property()?;
            if piece.is_empty() {
                return Ok(all);
            }
            all.extend(piece);
            ensure!(all.len() <= MAX_BYTES, "too big to share");
        }
    }

    fn take_property(&self) -> Result<(Atom, Vec<u8>)> {
        let property = self.atoms.KVM_CLIPBOARD;
        let reply =
            self.conn.get_property(true, self.window, property, GetPropertyType::ANY, 0, (MAX_BYTES / 4) as u32)?.reply()?;
        ensure!(reply.bytes_after == 0, "too big to share");
        self.conn.flush()?;
        Ok((reply.type_, reply.value))
    }

    fn wait<T>(&mut self, wanted: impl Fn(&Event) -> Option<T>) -> Result<T> {
        let start = Instant::now();
        while start.elapsed() < ANSWER {
            match self.conn.poll_for_event()? {
                Some(event) => {
                    self.note(&event);
                    if let Some(found) = wanted(&event) {
                        return Ok(found);
                    }
                }
                None => std::thread::sleep(Duration::from_millis(1)),
            }
        }
        anyhow::bail!("the program it was copied in doesn't answer")
    }

    pub fn text(&mut self) -> Option<String> {
        if let Ok(bytes) = self.fetch(self.atoms.UTF8_STRING) {
            return String::from_utf8(bytes).ok();
        }
        self.board.get_text().ok() // older types
    }

    /// Files copied in the file manager, if that's what the clipboard holds.
    fn files(&mut self) -> Vec<PathBuf> {
        self.board.get().file_list().unwrap_or_default()
    }

    /// Puts what a peer copied here.
    pub fn set(&mut self, copied: &Copied) {
        let result = if !copied.files.is_empty() {
            self.board.set().file_list(&copied.files).map_err(Into::into)
        } else if let Some(text) = &copied.text {
            match &copied.html {
                Some(html) => self.board.set().html(html, Some(text)).map_err(Into::into),
                None => self.board.set_text(text).map_err(Into::into),
            }
        } else if let Some(png) = &copied.png {
            self.set_picture(png)
        } else if let Some(html) = &copied.html {
            self.board.set().html(html, None::<&String>).map_err(Into::into)
        } else {
            return;
        };
        if let Err(err) = result {
            tracing::warn!("setting the clipboard: {err:#}");
            return;
        }
        // Whose window that was, to tell it from the user's copies.
        let owner = self.conn.get_selection_owner(self.atoms.CLIPBOARD).map(|c| c.reply());
        if let Ok(Ok(owner)) = owner {
            self.ours = owner.owner;
        }
        self.changed();
    }

    fn set_picture(&mut self, png: &[u8]) -> Result<()> {
        let mut decoder = png::Decoder::new(std::io::Cursor::new(png));
        decoder.set_transformations(png::Transformations::normalize_to_color8() | png::Transformations::ALPHA);
        let mut reader = decoder.read_info()?;
        let mut pixels = vec![0; reader.output_buffer_size().context("too big a picture")?];
        let info = reader.next_frame(&mut pixels)?;
        pixels.truncate(info.buffer_size());
        if info.color_type == png::ColorType::GrayscaleAlpha {
            pixels = pixels.chunks_exact(2).flat_map(|p| [p[0], p[0], p[0], p[1]]).collect();
        }
        let image =
            arboard::ImageData { width: info.width as usize, height: info.height as usize, bytes: Cow::Owned(pixels) };
        Ok(self.board.set_image(image)?)
    }
}

/// Firefox hands out UTF-16, others UTF-8.
fn html(bytes: &[u8]) -> String {
    match bytes {
        [0xFF, 0xFE, rest @ ..] => {
            let units: Vec<u16> = rest.as_chunks::<2>().0.iter().map(|p| u16::from_le_bytes(*p)).collect();
            String::from_utf16_lossy(&units)
        }
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
    .trim_end_matches('\0')
    .to_string()
}
