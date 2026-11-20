//! The [`HitCursor`] of a lookup: the position of the last candidate examined, in the
//! total order of [`crate::lookup`], with the identity of the call that issued it.
//!
//! A cursor is only a position within one call's candidates, so it is refused, as
//! [`StoreError::Constraint`], by any call that would read it differently: another
//! revision, list, match mode, name or prefix, kinds or directory. Read by another call it
//! would answer an empty page with no `next` (a position past the new seek) or restart
//! (one before it), and a caller could not tell either from a real answer.
//!
//! Layout: version, revision, stream, file, index; then three length-prefixed fields: the
//! [`Call`], the position's key and its name.

use crosscut_contracts::graph::{EdgeKind, SymbolKind};
use crosscut_contracts::scope::WorkspaceRevision;
use crosscut_contracts::source::WorkspacePath;
use crosscut_contracts::store::{HitCursor, NameMatch, StoreError, StoreResult};

use crate::codec::{TextCode, symbol_kind_code};
use crate::postings::fold;

/// The stream a candidate came from; the base's sort first.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Stream {
    Base = 0,
    Overlay = 1,
}

/// The position of a candidate in the total order.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Position {
    pub key: String,
    pub name: String,
    pub stream: Stream,
    pub file: i64,
    pub idx: i64,
}

/// The identity of one lookup call, canonically encoded: the list, the match mode and its
/// text (the exact name, or the prefix's fold, which is what the seek reads), the kinds as
/// a set, and the directory. Two calls with equal identities read the same candidates and
/// keep the same hits.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Call(Vec<u8>);

impl Call {
    fn new(mode: u8, text: &str, kinds: Vec<&str>, under: Option<&WorkspacePath>) -> Self {
        let mut bytes = vec![mode];
        field(&mut bytes, text.as_bytes());
        let mut kinds = kinds;
        kinds.sort_unstable();
        kinds.dedup();
        bytes.extend_from_slice(&len(kinds.len()).to_be_bytes());
        for kind in kinds {
            field(&mut bytes, kind.as_bytes());
        }
        match under {
            Some(dir) => {
                bytes.push(1);
                field(&mut bytes, dir.as_str().as_bytes());
            }
            None => bytes.push(0),
        }
        Self(bytes)
    }

    pub fn definitions(
        name: &NameMatch,
        kinds: &[SymbolKind],
        under: Option<&WorkspacePath>,
    ) -> Self {
        let codes: Vec<_> = kinds.iter().map(symbol_kind_code).collect();
        let codes = codes.iter().map(|c| c.as_ref()).collect();
        match name {
            NameMatch::Exact(name) => Self::new(1, name, codes, under),
            NameMatch::Prefix(prefix) => Self::new(2, &fold(prefix), codes, under),
        }
    }

    pub fn references(name: &str, kinds: &[EdgeKind]) -> Self {
        let codes = kinds
            .iter()
            .map(|kind| {
                EdgeKind::CODES
                    .iter()
                    .find(|(k, _)| k == kind)
                    .map_or("", |(_, code)| *code)
            })
            .collect();
        Self::new(3, name, codes, None)
    }
}

fn len(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

fn field(bytes: &mut Vec<u8>, value: &[u8]) {
    bytes.extend_from_slice(&len(value.len()).to_be_bytes());
    bytes.extend_from_slice(value);
}

const CURSOR_VERSION: u8 = 1;
/// Version, workspace, sequence, stream, file, index.
const CURSOR_HEAD: usize = 1 + 16 + 8 + 1 + 8 + 8;

pub(crate) fn encode_cursor(call: &Call, revision: WorkspaceRevision, at: &Position) -> HitCursor {
    let mut bytes =
        Vec::with_capacity(CURSOR_HEAD + 12 + call.0.len() + at.key.len() + at.name.len());
    bytes.push(CURSOR_VERSION);
    bytes.extend_from_slice(&revision.workspace_id.0.to_be_bytes());
    bytes.extend_from_slice(&revision.sequence.to_be_bytes());
    bytes.push(at.stream as u8);
    bytes.extend_from_slice(&at.file.to_be_bytes());
    bytes.extend_from_slice(&at.idx.to_be_bytes());
    field(&mut bytes, &call.0);
    field(&mut bytes, at.key.as_bytes());
    field(&mut bytes, at.name.as_bytes());
    HitCursor(bytes)
}

/// Reads length-prefixed fields in turn.
struct Fields<'a>(&'a [u8]);

impl<'a> Fields<'a> {
    fn next(&mut self) -> Option<&'a [u8]> {
        let (head, rest) = self.0.split_at_checked(4)?;
        let n = usize::try_from(u32::from_be_bytes(head.try_into().ok()?)).ok()?;
        let (value, rest) = rest.split_at_checked(n)?;
        self.0 = rest;
        Some(value)
    }
}

pub(crate) fn decode_cursor(
    cursor: &HitCursor,
    call: &Call,
    revision: WorkspaceRevision,
) -> StoreResult<Position> {
    let malformed = || StoreError::ForeignCursor("the hit cursor is malformed".into());
    let bytes = &cursor.0;
    if bytes.len() < CURSOR_HEAD || bytes[0] != CURSOR_VERSION {
        return Err(malformed());
    }
    let u128_at =
        |from: usize| u128::from_be_bytes(bytes[from..from + 16].try_into().unwrap_or([0; 16]));
    let u64_at =
        |from: usize| u64::from_be_bytes(bytes[from..from + 8].try_into().unwrap_or([0; 8]));
    if u128_at(1) != revision.workspace_id.0 || u64_at(17) != revision.sequence {
        return Err(StoreError::ForeignCursor(
            "the hit cursor belongs to another revision".into(),
        ));
    }
    let stream = match bytes[25] {
        0 => Stream::Base,
        1 => Stream::Overlay,
        _ => return Err(malformed()),
    };
    let mut fields = Fields(&bytes[CURSOR_HEAD..]);
    let (Some(issued), Some(key), Some(name)) = (fields.next(), fields.next(), fields.next())
    else {
        return Err(malformed());
    };
    if !fields.0.is_empty() {
        return Err(malformed());
    }
    if issued != call.0.as_slice() {
        return Err(StoreError::ForeignCursor(
            "the hit cursor belongs to another lookup".into(),
        ));
    }
    let text = |value: &[u8]| {
        std::str::from_utf8(value)
            .map(str::to_owned)
            .map_err(|_| malformed())
    };
    Ok(Position {
        key: text(key)?,
        name: text(name)?,
        stream,
        file: u64_at(26).cast_signed(),
        idx: u64_at(34).cast_signed(),
    })
}
