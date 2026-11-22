//! Byte offsets in a file and the line positions a server counts in.

use std::borrow::Cow;

use crosscut_contracts::source::{ByteRange, LineIndex, LinePosition, PositionEncoding};
use serde_json::{Value, json};

use crate::ByteOrderMark;

const BOM: &str = "\u{feff}";

/// How one session counts positions: in its negotiated encoding, with or without a leading
/// byte-order mark as a character of the first line.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Counting {
    pub encoding: PositionEncoding,
    pub mark: ByteOrderMark,
}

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

    /// The text without its byte-order mark.
    pub(crate) fn body(&self) -> &str {
        &self.body
    }

    /// The text sent to the server as a document: with the mark for a server that counts it,
    /// so a document reads as the server reads a file it was not sent.
    pub(crate) fn document(&self, counting: Counting) -> Cow<'_, str> {
        if self.mark_units(counting) > 0 {
            Cow::Owned(self.whole())
        } else {
            Cow::Borrowed(&self.body)
        }
    }

    /// The units the mark takes on the first line, for a server that counts it.
    fn mark_units(&self, counting: Counting) -> u32 {
        if counting.mark == ByteOrderMark::Stripped || self.shift == 0 {
            return 0;
        }
        match counting.encoding {
            PositionEncoding::Utf8 => self.shift,
            PositionEncoding::Utf16 => 1,
        }
    }

    pub(crate) fn position(&self, offset: u32, counting: Counting) -> Option<Value> {
        let marked = self.mark_units(counting);
        let Some(inside) = offset.checked_sub(self.shift) else {
            // Inside the mark: only its start, for a server that counts it.
            return (marked > 0 && offset == 0).then(|| json!({"line": 0, "character": 0}));
        };
        let mut at = self.index.position(&self.body, inside, counting.encoding)?;
        if at.line == 0 {
            at.character += marked;
        }
        Some(json!({"line": at.line, "character": at.character}))
    }

    pub(crate) fn offset(&self, position: &Value, counting: Counting) -> Option<u32> {
        let mut at = LinePosition {
            line: u32::try_from(position.get("line")?.as_u64()?).ok()?,
            character: u32::try_from(position.get("character")?.as_u64()?).ok()?,
        };
        if at.line == 0 {
            let marked = self.mark_units(counting);
            if at.character < marked {
                return (at.character == 0).then_some(0);
            }
            at.character -= marked;
        }
        Some(self.index.offset(&self.body, at, counting.encoding)? + self.shift)
    }

    pub(crate) fn range(&self, range: &Value, counting: Counting) -> Option<ByteRange> {
        ByteRange::new(
            self.offset(range.get("start")?, counting)?,
            self.offset(range.get("end")?, counting)?,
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

    const STRIPPED: Counting = Counting {
        encoding: PositionEncoding::Utf16,
        mark: ByteOrderMark::Stripped,
    };

    #[test]
    fn a_byte_order_mark_shifts_offsets_but_is_not_sent() {
        let bytes = "\u{feff}é x\nb".as_bytes();
        let text = Text::new(bytes).unwrap();
        assert_eq!(text.document(STRIPPED), "é x\nb");
        let x = 3 + 3; // the mark, then "é" (2 bytes) and a space
        let at = text.position(x, STRIPPED).unwrap();
        assert_eq!(at, json!({"line": 0, "character": 2}));
        assert_eq!(text.offset(&at, STRIPPED), Some(x));
        assert_eq!(text.position(1, STRIPPED), None);
        assert!(Text::new(&[0xff, 0xfe]).is_none());
    }

    /// gopls counts the mark of a file it reads as a character, so a server that does is
    /// sent the mark, and its first line's positions, and only those, count it.
    #[test]
    fn a_server_that_counts_the_mark_is_sent_it_and_counts_it_on_the_first_line_only() {
        let bytes = "\u{feff}é x\nb".as_bytes();
        let text = Text::new(bytes).unwrap();
        // The mark's units, and the units of "é " before x.
        for (encoding, mark, before) in [
            (PositionEncoding::Utf16, 1, 2),
            (PositionEncoding::Utf8, 3, 3),
        ] {
            let counting = Counting {
                encoding,
                mark: ByteOrderMark::Counted,
            };
            assert_eq!(text.document(counting), "\u{feff}é x\nb");
            let x = 3 + 3;
            let at = text.position(x, counting).unwrap();
            assert_eq!(at, json!({"line": 0, "character": mark + before}));
            assert_eq!(text.offset(&at, counting), Some(x));
            let start = json!({"line": 0, "character": 0});
            assert_eq!(text.position(0, counting), Some(start.clone()));
            assert_eq!(text.offset(&start, counting), Some(0));
            let b = bytes.len() as u32 - 1;
            let second = json!({"line": 1, "character": 0});
            assert_eq!(text.position(b, counting), Some(second.clone()));
            assert_eq!(text.offset(&second, counting), Some(b));
        }
    }
}
