//! `file:` URIs as servers send and receive them.

use std::path::{Path, PathBuf};

/// A `file:` URI for an absolute Windows or Unix path, percent-encoding what a URI path may
/// not hold. Servers receive the checkout root and project files this way.
pub fn file_uri(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    let mut out = String::from("file://");
    if !text.starts_with('/') {
        out.push('/');
    }
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'.' | b'_' | b'~' | b':' => {
                out.push(byte as char)
            }
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

/// The path a `file:` URI names, in the forms servers send: an encoded or plain drive colon,
/// either case of drive letter, `localhost` or an empty authority, and a UNC host. `None`
/// for another scheme or a malformed escape.
pub fn uri_path(uri: &str) -> Option<PathBuf> {
    let (scheme, rest) = uri.split_once(':')?;
    if !scheme.eq_ignore_ascii_case("file") {
        return None;
    }
    let rest = rest.strip_prefix("//")?;
    let (authority, path) = match rest.find('/') {
        Some(at) => rest.split_at(at),
        None => (rest, ""),
    };
    let path = decode(path)?;
    if !authority.is_empty() && !authority.eq_ignore_ascii_case("localhost") {
        // A UNC path: \\host\share\...
        return Some(PathBuf::from(format!(
            r"\\{}{}",
            decode(authority)?,
            path.replace('/', "\\")
        )));
    }
    let bytes = path.as_bytes();
    if bytes.len() >= 3 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() && bytes[2] == b':' {
        // /c:/x -> C:\x. The drive letter's case is not significant.
        let drive = (bytes[1] as char).to_ascii_uppercase();
        let tail = path[3..].replace('/', "\\");
        let tail = if tail.is_empty() {
            "\\".to_owned()
        } else {
            tail
        };
        return Some(PathBuf::from(format!("{drive}:{tail}")));
    }
    Some(PathBuf::from(path))
}

fn decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = std::str::from_utf8(bytes.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_uris_encode_drive_paths_spaces_and_unicode() {
        assert_eq!(
            file_uri(Path::new(r"F:\Game Dev\Engine\.lsp\workspace.toyproj")),
            "file:///F:/Game%20Dev/Engine/.lsp/workspace.toyproj"
        );
        assert_eq!(file_uri(Path::new("/srv/é")), "file:///srv/%C3%A9");
    }

    #[test]
    fn uris_in_every_form_servers_send_decode_to_one_path() {
        let expected = PathBuf::from(r"F:\Game Dev\é.toy");
        for uri in [
            "file:///F:/Game%20Dev/%C3%A9.toy",
            "file:///f%3A/Game%20Dev/%C3%A9.toy",
            "file:///f:/Game Dev/é.toy",
            "FILE://localhost/F:/Game%20Dev/%C3%A9.toy",
        ] {
            assert_eq!(uri_path(uri), Some(expected.clone()), "{uri}");
        }
        assert_eq!(
            uri_path("file://server/share/a%20b.toy"),
            Some(PathBuf::from(r"\\server\share\a b.toy"))
        );
        assert_eq!(uri_path("untitled:Untitled-1"), None);
        assert_eq!(uri_path("file:///F:/bad%G1"), None);
        let round = Path::new(r"C:\Users\x\AppData\Local\Temp\a b\é.toy");
        assert_eq!(uri_path(&file_uri(round)).as_deref(), Some(round));
    }
}
