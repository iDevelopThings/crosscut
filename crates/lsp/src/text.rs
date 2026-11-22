//! Byte offsets in a file and the line positions a server counts in.

use crosscut_contracts::source::{ByteRange, LineIndex, LinePosition, PositionEncoding};
use serde_json::{Value, json};

const BOM: &str = "\u{feff}";

#[derive(Clone)]
/// A file's text as a server sees it: without a leading byte-order mark. Offsets in the
/// contracts count the file's bytes, the mark included, so positions shift past it.
pub(crate) struct Text {
    body: String,
    shift: u32,
    index: LineIndex,
}

impl Text {
    /// `None` for bytes that are not UTF-8 or a file over 4 GiB.
    pub(crate) fn new(bytes: &[u8]) -> Option<Self> {
        let all = std::str::from_utf8(bytes).ok()?;
        let (body, shift) = match all.strip_prefix(BOM) {
            Some(body) => (body, BOM.len() as u32),
            None => (all, 0),
        };
        Some(Self {
            body: body.to_owned(),
            shift,
            index: LineIndex::new(body)?,
        })
    }

    /// The text as it was made, byte-order mark included: what the offsets count.
    pub(crate) fn whole(&self) -> String {
        if self.shift == 0 {
            self.body.clone()
        } else {
            format!("{BOM}{}", self.body)
        }
    }

    /// The text sent to the server as a document.
    pub(crate) fn body(&self) -> &str {
        &self.body
    }

    pub(crate) fn position(&self, offset: u32, encoding: PositionEncoding) -> Option<Value> {
        let inside = offset.checked_sub(self.shift)?;
        let at = self.index.position(&self.body, inside, encoding)?;
        Some(json!({"line": at.line, "character": at.character}))
    }

    pub(crate) fn offset(&self, position: &Value, encoding: PositionEncoding) -> Option<u32> {
        let at = LinePosition {
            line: u32::try_from(position.get("line")?.as_u64()?).ok()?,
            character: u32::try_from(position.get("character")?.as_u64()?).ok()?,
        };
        Some(self.index.offset(&self.body, at, encoding)? + self.shift)
    }

    pub(crate) fn range(&self, range: &Value, encoding: PositionEncoding) -> Option<ByteRange> {
        ByteRange::new(
            self.offset(range.get("start")?, encoding)?,
            self.offset(range.get("end")?, encoding)?,
        )
    }
}

/// The name LSP gives an encoding.
pub(crate) fn encoding_name(encoding: PositionEncoding) -> &'static str {
    match encoding {
        PositionEncoding::Utf8 => "utf-8",
        PositionEncoding::Utf16 => "utf-16",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_byte_order_mark_shifts_offsets_but_is_not_sent() {
        let bytes = "\u{feff}é x\nb".as_bytes();
        let text = Text::new(bytes).unwrap();
        assert_eq!(text.body(), "é x\nb");
        let x = 3 + 3; // the mark, then "é" (2 bytes) and a space
        let at = text.position(x, PositionEncoding::Utf16).unwrap();
        assert_eq!(at, json!({"line": 0, "character": 2}));
        assert_eq!(text.offset(&at, PositionEncoding::Utf16), Some(x));
        assert_eq!(text.position(1, PositionEncoding::Utf16), None);
        assert!(Text::new(&[0xff, 0xfe]).is_none());
    }
}
