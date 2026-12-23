//! Files dragged from a file manager onto the viewer (the XDND protocol, version 5).

use std::path::PathBuf;

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ClientMessageEvent, ConnectionExt as _, EventMask, PropMode, SelectionNotifyEvent, Window,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

pub struct DropTarget {
    window: Window,
    atoms: Atoms,
    /// Where the files being dropped come from.
    source: Window,
}

struct Atoms {
    enter: u32,
    position: u32,
    status: u32,
    leave: u32,
    dropped: u32,
    finished: u32,
    copy: u32,
    selection: u32,
    uri_list: u32,
    property: u32,
}

impl DropTarget {
    pub fn new(conn: &RustConnection, window: Window) -> anyhow::Result<DropTarget> {
        let atom = |name: &str| -> anyhow::Result<u32> { Ok(conn.intern_atom(false, name.as_bytes())?.reply()?.atom) };
        let atoms = Atoms {
            enter: atom("XdndEnter")?,
            position: atom("XdndPosition")?,
            status: atom("XdndStatus")?,
            leave: atom("XdndLeave")?,
            dropped: atom("XdndDrop")?,
            finished: atom("XdndFinished")?,
            copy: atom("XdndActionCopy")?,
            selection: atom("XdndSelection")?,
            uri_list: atom("text/uri-list")?,
            property: atom("KVM_DROPPED")?,
        };
        conn.change_property32(PropMode::REPLACE, window, atom("XdndAware")?, AtomEnum::ATOM, &[5])?;
        Ok(DropTarget { window, atoms, source: 0 })
    }

    /// A client message, if it is about dragging.
    pub fn message(&mut self, conn: &RustConnection, e: &ClientMessageEvent) {
        let a = &self.atoms;
        let data = e.data.as_data32();
        let reply = |to: Window, type_: u32, data: [u32; 5]| {
            let _ = conn.send_event(false, to, EventMask::NO_EVENT, ClientMessageEvent::new(32, to, type_, data));
            let _ = conn.flush();
        };
        if e.type_ == a.enter {
            self.source = data[0];
        } else if e.type_ == a.position {
            // Yes, anywhere on the window; copied. (What isn't files gives none on dropping.)
            reply(data[0], a.status, [self.window, 1, 0, 0, a.copy]);
        } else if e.type_ == a.leave {
            self.source = 0;
        } else if e.type_ == a.dropped {
            self.source = data[0];
            let _ = conn.convert_selection(self.window, a.selection, a.uri_list, a.property, data[2]);
            let _ = conn.flush();
        }
    }

    /// The dropped files' names arrived.
    pub fn arrived(&mut self, conn: &RustConnection, e: &SelectionNotifyEvent) -> Vec<PathBuf> {
        let a = &self.atoms;
        if e.selection != a.selection {
            return Vec::new();
        }
        let list = (e.property != x11rb::NONE)
            .then(|| conn.get_property(true, self.window, a.property, AtomEnum::ANY, 0, 1 << 20).ok()?.reply().ok())
            .flatten()
            .map(|r| r.value)
            .unwrap_or_default();
        let files = files_in(&String::from_utf8_lossy(&list));
        let source = std::mem::take(&mut self.source);
        let done = [self.window, !files.is_empty() as u32, a.copy, 0, 0];
        let _ = conn.send_event(false, source, EventMask::NO_EVENT, ClientMessageEvent::new(32, source, a.finished, done));
        let _ = conn.flush();
        files
    }
}

/// The files on this computer in a text/uri-list.
fn files_in(list: &str) -> Vec<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    list.lines()
        .filter_map(|line| {
            let path = line.trim().strip_prefix("file://")?;
            let path = &path[path.find('/')?..]; // a host name may come first
            let (mut bytes, mut rest) = (Vec::new(), path.as_bytes());
            while let Some((&b, after)) = rest.split_first() {
                let coded = (b == b'%').then(|| std::str::from_utf8(after.get(..2)?).ok()).flatten();
                match coded.and_then(|hex| u8::from_str_radix(hex, 16).ok()) {
                    Some(byte) => {
                        bytes.push(byte);
                        rest = &after[2..];
                    }
                    None => {
                        bytes.push(b);
                        rest = after;
                    }
                }
            }
            Some(PathBuf::from(std::ffi::OsString::from_vec(bytes)))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_file_names() {
        let list = "# from a file manager\r\nfile:///home/a/Foto%20di%20Perch%C3%A9.png\r\nfile://pc/tmp/100%\r\nhttps://example.com/x\r\n";
        assert_eq!(files_in(list), [PathBuf::from("/home/a/Foto di Perché.png"), PathBuf::from("/tmp/100%")]);
    }
}
