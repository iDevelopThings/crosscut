//! Source bytes, paths, ranges and position mapping.

use std::fmt;

/// BLAKE3 hash of a file's on-disk bytes. Never derived from a Git blob ID.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct ContentId(pub [u8; 32]);

/// A path relative to a workspace root: forward slashes, no empty, `.` or `..` segments.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct WorkspacePath(String);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PathError {
    Empty,
    Absolute,
    EscapesRoot,
}

impl WorkspacePath {
    /// Normalizes separators and rejects anything that could leave the root.
    pub fn new(raw: &str) -> Result<Self, PathError> {
        if raw.starts_with(['/', '\\']) || raw.contains(':') {
            return Err(PathError::Absolute);
        }
        let mut parts = Vec::new();
        for part in raw.split(['/', '\\']) {
            match part {
                "" | "." => {}
                ".." => return Err(PathError::EscapesRoot),
                other => parts.push(other),
            }
        }
        if parts.is_empty() {
            return Err(PathError::Empty);
        }
        Ok(Self(parts.join("/")))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Key for comparing paths on a case-insensitive filesystem. The stored path keeps its case.
    pub fn comparison_key(&self) -> String {
        self.0.to_lowercase()
    }
}

impl fmt::Display for WorkspacePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Half-open byte offsets into the UTF-8 text a parser saw.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct ByteRange {
    pub start: u32,
    pub end: u32,
}

impl ByteRange {
    pub fn new(start: u32, end: u32) -> Option<Self> {
        (start <= end).then_some(Self { start, end })
    }

    pub fn len(&self) -> u32 {
        self.end - self.start
    }

    pub fn is_empty(&self) -> bool {
        self.start == self.end
    }
}

/// A range in one workspace file.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct SourceLocation {
    pub path: WorkspacePath,
    pub range: ByteRange,
}

/// A single offset in one workspace file.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct SourcePosition {
    pub path: WorkspacePath,
    pub offset: u32,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum TextEncoding {
    Utf8,
    Utf8Bom,
    Utf16Le,
    Utf16Be,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum LineEnding {
    Lf,
    CrLf,
    Mixed,
    /// The file has no line terminator.
    None,
}

/// What an edit must preserve when it rewrites a file.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct TextFormat {
    pub encoding: TextEncoding,
    pub line_ending: LineEnding,
}

/// The unit a backend counts columns in.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum PositionEncoding {
    Utf8,
    Utf16,
}

/// Zero-based line and column in a backend's position encoding.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct LinePosition {
    pub line: u32,
    pub character: u32,
}

/// Zero-based lines of a range, as [`LineIndex`] counts them: the line its first byte is
/// on and the line its last byte is on. An empty range is on one line.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct LineSpan {
    pub first: u32,
    pub last: u32,
}

/// Maps between byte offsets and line/column positions for one text.
///
/// Lines end at `\n`, `\r\n` or a lone `\r`, as language servers define them.
#[derive(Clone, Debug)]
pub struct LineIndex {
    starts: Vec<u32>,
}

impl LineIndex {
    /// Returns `None` for text longer than `u32::MAX` bytes.
    pub fn new(text: &str) -> Option<Self> {
        Self::of_bytes(text.as_bytes())
    }

    /// The lines of bytes that need not be UTF-8: the terminators are ASCII, so they are
    /// found alike. Returns `None` for more than `u32::MAX` bytes.
    pub fn of_bytes(bytes: &[u8]) -> Option<Self> {
        u32::try_from(bytes.len()).ok()?;
        let mut starts = vec![0u32];
        let mut i = 0;
        while i < bytes.len() {
            let terminated = match bytes[i] {
                b'\n' => true,
                b'\r' => {
                    if bytes.get(i + 1) == Some(&b'\n') {
                        i += 1;
                    }
                    true
                }
                _ => false,
            };
            i += 1;
            if terminated {
                starts.push(i as u32);
            }
        }
        Some(Self { starts })
    }

    /// The byte offsets where zero-based `line` starts and where the next line starts (or
    /// the text ends, given as `len`). `None` for a line past the last.
    pub fn line_bounds(&self, line: u32, len: u32) -> Option<(u32, u32)> {
        let start = *self.starts.get(line as usize)?;
        let end = self.starts.get(line as usize + 1).copied().unwrap_or(len);
        Some((start, end))
    }

    /// Zero-based line of a byte offset. An offset past the end is on the last line.
    pub fn line(&self, offset: u32) -> u32 {
        (self.starts.partition_point(|&start| start <= offset) - 1) as u32
    }

    /// The lines `range` spans.
    pub fn span(&self, range: ByteRange) -> LineSpan {
        LineSpan {
            first: self.line(range.start),
            last: self.line(range.end.saturating_sub(1).max(range.start)),
        }
    }

    /// Position of a byte offset. `None` when the offset is past the end or inside a character.
    pub fn position(
        &self,
        text: &str,
        offset: u32,
        encoding: PositionEncoding,
    ) -> Option<LinePosition> {
        let at = offset as usize;
        if !text.is_char_boundary(at) {
            return None;
        }
        let line = self.starts.partition_point(|&start| start <= offset) - 1;
        let prefix = &text[self.starts[line] as usize..at];
        let character = match encoding {
            PositionEncoding::Utf8 => prefix.len(),
            PositionEncoding::Utf16 => prefix.encode_utf16().count(),
        };
        Some(LinePosition {
            line: line as u32,
            character: character as u32,
        })
    }

    /// Byte offset of a position. A column past the line end clamps to the line end.
    /// `None` when the line does not exist or the column falls inside a character.
    pub fn offset(
        &self,
        text: &str,
        position: LinePosition,
        encoding: PositionEncoding,
    ) -> Option<u32> {
        let start = *self.starts.get(position.line as usize)? as usize;
        let next = self
            .starts
            .get(position.line as usize + 1)
            .map_or(text.len(), |&next| next as usize);
        let line = text[start..next].trim_end_matches(['\r', '\n']);
        let mut units = 0u32;
        for (index, ch) in line.char_indices() {
            if units == position.character {
                return Some((start + index) as u32);
            }
            if units > position.character {
                return None;
            }
            units += match encoding {
                PositionEncoding::Utf8 => ch.len_utf8(),
                PositionEncoding::Utf16 => ch.len_utf16(),
            } as u32;
        }
        // At or past the line end clamps to it. Overshooting means the last character
        // straddles the column.
        (units <= position.character).then_some((start + line.len()) as u32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_path_normalizes_and_rejects_escapes() {
        assert_eq!(
            WorkspacePath::new("src\\.\\a//b.rs").unwrap().as_str(),
            "src/a/b.rs"
        );
        assert_eq!(WorkspacePath::new("../x"), Err(PathError::EscapesRoot));
        assert_eq!(WorkspacePath::new("a/../../x"), Err(PathError::EscapesRoot));
        assert_eq!(WorkspacePath::new("C:\\x"), Err(PathError::Absolute));
        assert_eq!(WorkspacePath::new("/x"), Err(PathError::Absolute));
        assert_eq!(WorkspacePath::new("./"), Err(PathError::Empty));
    }

    #[test]
    fn positions_after_non_ascii_text_differ_by_encoding_and_round_trip() {
        // "é" is 2 UTF-8 bytes and 1 UTF-16 unit. "😀" is 4 bytes and 2 units.
        let text = "a\r\né😀x = 1\nlast";
        let index = LineIndex::new(text).unwrap();
        let x = text.find('x').unwrap() as u32;

        let utf8 = index.position(text, x, PositionEncoding::Utf8).unwrap();
        let utf16 = index.position(text, x, PositionEncoding::Utf16).unwrap();
        assert_eq!((utf8.line, utf8.character), (1, 6));
        assert_eq!((utf16.line, utf16.character), (1, 3));

        assert_eq!(index.offset(text, utf8, PositionEncoding::Utf8), Some(x));
        assert_eq!(index.offset(text, utf16, PositionEncoding::Utf16), Some(x));
    }

    /// A range's lines are those of its first and last bytes, under every terminator, in
    /// bytes that are not UTF-8.
    #[test]
    fn a_span_is_the_lines_of_its_first_and_last_bytes() {
        let bytes = b"a\rb\r\nc\xff\nd";
        let index = LineIndex::of_bytes(bytes).unwrap();
        let at = |byte: u8| bytes.iter().position(|&b| b == byte).unwrap() as u32;
        let span = |start, end| index.span(ByteRange::new(start, end).unwrap());
        assert_eq!(index.line(at(b'b')), 1, "a lone CR ends a line");
        assert_eq!(index.line(at(b'd')), 3);
        // `b` through its CRLF ends on b's line, not the next.
        assert_eq!(span(at(b'b'), at(b'c')), LineSpan { first: 1, last: 1 });
        assert_eq!(span(at(b'a'), at(b'd') + 1), LineSpan { first: 0, last: 3 });
        assert_eq!(span(at(b'c'), at(b'c')), LineSpan { first: 2, last: 2 });
    }

    #[test]
    fn positions_inside_a_character_are_rejected_and_long_columns_clamp() {
        let text = "é😀\nb";
        let index = LineIndex::new(text).unwrap();

        assert_eq!(index.position(text, 1, PositionEncoding::Utf8), None);
        let inside_surrogate_pair = LinePosition {
            line: 0,
            character: 2,
        };
        assert_eq!(
            index.offset(text, inside_surrogate_pair, PositionEncoding::Utf16),
            None
        );
        let past_end = LinePosition {
            line: 0,
            character: 99,
        };
        assert_eq!(
            index.offset(text, past_end, PositionEncoding::Utf16),
            Some(6)
        );
        let missing_line = LinePosition {
            line: 5,
            character: 0,
        };
        assert_eq!(
            index.offset(text, missing_line, PositionEncoding::Utf8),
            None
        );
    }
}
