//! Source bytes, paths, ranges and position mapping.

use std::fmt;

/// BLAKE3 hash of a file's on-disk bytes. Never derived from a Git blob ID.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct ContentId(pub [u8; 32]);

/// A path relative to a workspace root: forward slashes, no empty, `.` or `..` segments. One
/// of a file of a linked checkout ([`WorkspacePath::reaching`]) alone may start with `..`
/// segments or a drive.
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

    /// A path that may name a file of a checkout the workspace links (ADR 0009 §2): as
    /// [`WorkspacePath::new`], but it may be absolute or climb out of the root before it
    /// descends. For the graph's reads only: nothing is read or written at such a path but
    /// through the link holding it.
    pub fn reaching(raw: &str) -> Result<Self, PathError> {
        if let Ok(inside) = Self::new(raw) {
            return Ok(inside);
        }
        let mut parts: Vec<&str> = Vec::new();
        for part in raw.split(['/', '\\']) {
            match part {
                "" | "." => {}
                ".." if parts.last().is_some_and(|last| *last != "..") => {
                    parts.pop();
                }
                other => parts.push(other),
            }
        }
        if parts.is_empty() {
            return Err(PathError::Empty);
        }
        let absolute = if raw.starts_with(['/', '\\']) {
            "/"
        } else {
            ""
        };
        Ok(Self(format!("{absolute}{}", parts.join("/"))))
    }

    /// `inner` of the checkout at `prefix`, itself a path from this workspace's root.
    pub fn within(prefix: &str, inner: &WorkspacePath) -> Self {
        Self(format!("{prefix}/{}", inner.0))
    }

    /// The rest of the path beneath the directory `prefix`: `None` outside it, and
    /// `Some(None)` for the directory itself.
    pub fn beneath(&self, prefix: &str) -> Option<Option<Self>> {
        let rest = self.0.strip_prefix(prefix)?;
        if rest.is_empty() {
            return Some(None);
        }
        Some(Some(Self(rest.strip_prefix('/')?.to_owned())))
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

/// Zero-based line and column as a reader counts them: the column is the number of
/// characters (Unicode scalar values) before the position on its line. A leading byte-order
/// mark is not a character, and a byte that is not UTF-8 counts as one.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct CharPosition {
    pub line: u32,
    pub column: u32,
}

/// Where a range starts and ends, as [`CharPosition`]s.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct CharSpan {
    pub start: CharPosition,
    pub end: CharPosition,
}

const BOM_BYTES: &[u8] = "\u{feff}".as_bytes();

/// The characters of `bytes`, each with its length in bytes: a byte that is not UTF-8 is one.
fn char_lengths(bytes: &[u8]) -> impl Iterator<Item = usize> + '_ {
    bytes.utf8_chunks().flat_map(|chunk| {
        chunk
            .valid()
            .chars()
            .map(char::len_utf8)
            .chain(std::iter::repeat_n(1, chunk.invalid().len()))
    })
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

    /// Where the first byte of `line` that a reader sees is: past a leading byte-order mark.
    fn visible_start(&self, bytes: &[u8], line: usize) -> usize {
        let start = self.starts[line] as usize;
        if start == 0 && bytes.starts_with(BOM_BYTES) {
            BOM_BYTES.len()
        } else {
            start
        }
    }

    /// The [`CharPosition`] of a byte offset of `bytes`. `None` past the end or inside a
    /// character; an offset inside a leading byte-order mark is column 0.
    pub fn char_position(&self, bytes: &[u8], offset: u32) -> Option<CharPosition> {
        let at = offset as usize;
        if at > bytes.len() {
            return None;
        }
        let line = self.starts.partition_point(|&start| start <= offset) - 1;
        let start = self.visible_start(bytes, line);
        if at <= start {
            return Some(CharPosition {
                line: line as u32,
                column: 0,
            });
        }
        let mut walked = start;
        let mut column = 0u32;
        for len in char_lengths(&bytes[start..]) {
            if walked == at {
                break;
            }
            walked += len;
            column += 1;
            if walked > at {
                return None;
            }
        }
        Some(CharPosition {
            line: line as u32,
            column,
        })
    }

    /// The [`CharSpan`] of `range` in `bytes`; `None` when either end is not a position.
    pub fn char_span(&self, bytes: &[u8], range: ByteRange) -> Option<CharSpan> {
        Some(CharSpan {
            start: self.char_position(bytes, range.start)?,
            end: self.char_position(bytes, range.end)?,
        })
    }

    /// The byte offset of a [`CharPosition`] of `bytes`. A column past the line's end is its
    /// end; `None` for a line past the last.
    pub fn char_offset(&self, bytes: &[u8], at: CharPosition) -> Option<u32> {
        let line = at.line as usize;
        let (_, next) = self.line_bounds(at.line, u32::try_from(bytes.len()).ok()?)?;
        let start = self.visible_start(bytes, line);
        let text = &bytes[start..next as usize];
        let body = text.len()
            - text
                .iter()
                .rev()
                .take_while(|b| matches!(b, b'\r' | b'\n'))
                .count();
        let within: usize = char_lengths(&text[..body]).take(at.column as usize).sum();
        Some((start + within) as u32)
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

    /// Columns count characters: a surrogate pair and a combining mark are one each, a
    /// leading byte-order mark is none, and a byte that is not UTF-8 is one.
    #[test]
    fn character_columns_skip_a_byte_order_mark_and_count_scalar_values() {
        let bytes = "\u{feff}e\u{301}😀x\r\n😀e\u{301}y\r\n".as_bytes();
        let index = LineIndex::of_bytes(bytes).unwrap();
        let find = |needle: &str| {
            let text = std::str::from_utf8(bytes).unwrap();
            text.find(needle).unwrap() as u32
        };
        let at = |line, column| CharPosition { line, column };
        for (offset, position) in [(find("x"), at(0, 3)), (find("y"), at(1, 3)), (3, at(0, 0))] {
            assert_eq!(index.char_position(bytes, offset), Some(position));
            assert_eq!(index.char_offset(bytes, position), Some(offset));
        }
        assert_eq!(index.char_position(bytes, 0), Some(at(0, 0)));
        assert_eq!(index.char_position(bytes, find("x") - 1), None);
        // Past the line's end is its end, before the CRLF.
        assert_eq!(index.char_offset(bytes, at(1, 99)), Some(find("y") + 1));
        assert_eq!(index.char_offset(bytes, at(3, 0)), None);

        let invalid = b"\xffa";
        let index = LineIndex::of_bytes(invalid).unwrap();
        assert_eq!(index.char_position(invalid, 1), Some(at(0, 1)));
        assert_eq!(index.char_offset(invalid, at(0, 1)), Some(1));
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
