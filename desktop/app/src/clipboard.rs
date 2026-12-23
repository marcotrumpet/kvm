//! Clipboard sharing, in the apps' payload format (docs/protocol.md): `count: u16 BE`, then
//! per entry `type_len: u16 BE | MIME type | len: u32 BE | bytes`. Used here: `text/plain`,
//! `text/html`, `image/png`, and copied files (`application/x-kvm-files`: JSON `{"transfer",
//! "names"}`, the files themselves sent ahead into the receiver's clipboard cache). The Mac's
//! RTF is skipped: it sends the same as HTML.

use kvm_platform::Copied;

pub const FILES: &str = "application/x-kvm-files";
pub const FILES_TOO_LARGE: &str = "application/x-kvm-files-too-large";

pub fn encode(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = (entries.len() as u16).to_be_bytes().to_vec();
    for (mime, bytes) in entries {
        out.extend_from_slice(&(mime.len() as u16).to_be_bytes());
        out.extend_from_slice(mime.as_bytes());
        out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
        out.extend_from_slice(bytes);
    }
    out
}

/// The most shared of contents other than files (the Mac's limit).
const MAX_BYTES: usize = 30 * 1024 * 1024;

/// What was copied, other than files. None if there is nothing, or too much.
pub fn encode_contents(copied: &Copied) -> Option<Vec<u8>> {
    let entries: Vec<(&str, &[u8])> = [
        ("text/plain", copied.text.as_deref().map(str::as_bytes)),
        ("text/html", copied.html.as_deref().map(str::as_bytes)),
        ("image/png", copied.png.as_deref()),
    ]
    .into_iter()
    .filter_map(|(mime, bytes)| Some((mime, bytes.filter(|b| !b.is_empty())?)))
    .collect();
    let size: usize = entries.iter().map(|e| e.1.len()).sum();
    if size > MAX_BYTES {
        tracing::info!("copied contents not shared: {size} bytes is too large");
        return None;
    }
    (!entries.is_empty()).then(|| encode(&entries))
}

/// Contents copied on a peer, if there is anything in them for this computer.
pub fn decode_contents(payload: &[u8]) -> Option<Copied> {
    let text = |mime| entry(payload, mime).and_then(|b| String::from_utf8(b).ok());
    let copied = Copied { text: text("text/plain"), html: text("text/html"), png: entry(payload, "image/png"), ..Default::default() };
    (copied != Copied::default()).then_some(copied)
}

/// Copied files: the transfer carrying them and their top-level names.
pub fn encode_files(transfer: u64, names: &[String]) -> Vec<u8> {
    let json = serde_json::json!({ "transfer": transfer.to_string(), "names": names }).to_string();
    let text = names.join("\n");
    encode(&[(FILES, json.as_bytes()), ("text/plain", text.as_bytes())])
}

/// Copied files over the size limit: named, not sent.
pub fn encode_files_too_large(names: &[String], bytes: u64) -> Vec<u8> {
    let json = serde_json::json!({ "names": names, "bytes": bytes }).to_string();
    encode(&[(FILES_TOO_LARGE, json.as_bytes())])
}

/// Files copied on the peer, announced in a payload.
pub fn decode_files(payload: &[u8]) -> Option<(u64, Vec<String>)> {
    let json = entry(payload, FILES)?;
    let value: serde_json::Value = serde_json::from_slice(&json).ok()?;
    let transfer = value.get("transfer")?.as_str()?.parse().ok()?;
    let names = value.get("names")?.as_array()?.iter().filter_map(|n| n.as_str().map(String::from)).collect();
    Some((transfer, names))
}

/// Files copied on the peer that were too big to send: what to say about them.
pub fn decode_files_too_large(payload: &[u8]) -> Option<String> {
    let value: serde_json::Value = serde_json::from_slice(&entry(payload, FILES_TOO_LARGE)?).ok()?;
    let names = value.get("names")?.as_array()?;
    let what = match names.as_slice() {
        [one] => one.as_str()?.to_string(),
        many => format!("{} items", many.len()),
    };
    let mb = value.get("bytes")?.as_f64()? / 1e6;
    Some(format!("{what} ({mb:.0} MB) too large to paste here: use Send Files"))
}

/// The bytes of the first entry of type `wanted`.
fn entry(payload: &[u8], wanted: &str) -> Option<Vec<u8>> {
    let mut rest = payload;
    let mut take = |n: usize| -> Option<&[u8]> {
        if rest.len() < n {
            return None;
        }
        let (head, tail) = rest.split_at(n);
        rest = tail;
        Some(head)
    };
    let count = u16::from_be_bytes(take(2)?.try_into().ok()?);
    for _ in 0..count {
        let type_len = u16::from_be_bytes(take(2)?.try_into().ok()?) as usize;
        let mime = take(type_len)?.to_vec();
        let len = u32::from_be_bytes(take(4)?.try_into().ok()?) as usize;
        let bytes = take(len)?;
        if mime == wanted.as_bytes() {
            return Some(bytes.to_vec());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_text(payload: &[u8]) -> Option<String> {
        decode_contents(payload)?.text
    }

    #[test]
    fn round_trip() {
        let copied = Copied { text: Some("héllo".into()), html: Some("<b>héllo</b>".into()), ..Default::default() };
        assert_eq!(decode_contents(&encode_contents(&copied).unwrap()), Some(copied));
        let copied = Copied { png: Some(vec![0x89, 0, 255]), ..Default::default() };
        assert_eq!(decode_contents(&encode_contents(&copied).unwrap()), Some(copied));
        assert_eq!(encode_contents(&Copied::default()), None);
        assert_eq!(encode_contents(&Copied { png: Some(vec![1; MAX_BYTES + 1]), ..Default::default() }), None);
    }

    #[test]
    fn says_what_was_too_large() {
        let payload = encode_files_too_large(&["Film.mov".into()], 1_500_000_000);
        assert_eq!(decode_files_too_large(&payload).unwrap(), "Film.mov (1500 MB) too large to paste here: use Send Files");
        assert_eq!(decode_contents(&payload), None);
    }

    #[test]
    fn finds_text_after_other_entries() {
        let mut payload = 2u16.to_be_bytes().to_vec();
        for (mime, bytes) in [(&b"text/html"[..], &b"<b>x</b>"[..]), (b"text/plain", b"x")] {
            payload.extend_from_slice(&(mime.len() as u16).to_be_bytes());
            payload.extend_from_slice(mime);
            payload.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
            payload.extend_from_slice(bytes);
        }
        assert_eq!(decode_text(&payload).as_deref(), Some("x"));
    }

    #[test]
    fn files_round_trip() {
        let names = vec!["a.txt".to_string(), "Folder".to_string()];
        let payload = encode_files(42, &names);
        assert_eq!(decode_files(&payload), Some((42, names)));
        assert_eq!(decode_text(&payload).as_deref(), Some("a.txt\nFolder"));
    }

    #[test]
    fn reads_the_macs_files_entry() {
        let json = br#"{"transfer":"7","names":["Photo.jpg"]}"#;
        let payload = encode(&[(FILES, json), ("text/plain", b"Photo.jpg")]);
        assert_eq!(decode_files(&payload), Some((7, vec!["Photo.jpg".to_string()])));
    }

    #[test]
    fn rejects_truncated() {
        assert_eq!(decode_text(&encode(&[("text/plain", b"hello")])[..10]), None);
    }
}
