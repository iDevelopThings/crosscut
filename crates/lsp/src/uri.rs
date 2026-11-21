//! `file:` URIs as servers send and receive them, and the `crosscut-generated:` URIs of
//! generated documents (ADR 0005 §8).

use std::path::{Path, PathBuf};

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};

/// The scheme of a generated document's URI.
pub(crate) const GENERATED: &str = "crosscut-generated:";

/// What a query value keeps unencoded: the unreserved characters.
const UNRESERVED: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

/// A generated document as its URI names it: the project file's server path, the
/// generator, and the hint name.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct GeneratedUri {
    pub project: PathBuf,
    pub generator: String,
    pub hint_name: String,
}

impl GeneratedUri {
    /// `crosscut-generated:/<project path>?generator=<generator>&hint=<hint name>`: the
    /// path encoded as a file URI's path, the values keeping only unreserved characters.
    pub(crate) fn encode(&self) -> String {
        let file = file_uri(&self.project);
        let path = file.strip_prefix("file://").unwrap_or(&file);
        format!(
            "{GENERATED}{path}?generator={}&hint={}",
            utf8_percent_encode(&self.generator, UNRESERVED),
            utf8_percent_encode(&self.hint_name, UNRESERVED),
        )
    }

    /// The parts of a generated document's URI, or `None` for another scheme or a URI
    /// missing a part.
    pub(crate) fn decode(uri: &str) -> Option<Self> {
        let rest = uri.strip_prefix(GENERATED)?;
        let (path, query) = rest.split_once('?')?;
        let project = uri_path(&format!("file://{path}"))?;
        let (mut generator, mut hint_name) = (None, None);
        for pair in query.split('&') {
            let (name, value) = pair.split_once('=')?;
            let value = percent_decode_str(value).decode_utf8().ok()?.into_owned();
            match name {
                "generator" => generator = Some(value),
                "hint" => hint_name = Some(value),
                _ => {}
            }
        }
        Some(Self {
            project,
            generator: generator?,
            hint_name: hint_name?,
        })
    }
}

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
