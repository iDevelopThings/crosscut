//! The [`HitCursor`] of a lookup: the position of the last candidate examined, in the
//! total order of [`crate::lookup`], with the list and revision it belongs to.

use crosscut_contracts::scope::WorkspaceRevision;
use crosscut_contracts::store::{HitCursor, StoreError, StoreResult};

/// The stream a candidate came from; the base's sort first.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Stream {
    Base = 0,
    Overlay = 1,
}

/// Which list a cursor belongs to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum List {
    Definitions = 1,
    References = 2,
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

const CURSOR_VERSION: u8 = 1;
/// Version, list, workspace, sequence, stream, file, index, the key's length; the key and
/// then the name follow.
const CURSOR_HEAD: usize = 1 + 1 + 16 + 8 + 1 + 8 + 8 + 4;

pub(crate) fn encode_cursor(list: List, revision: WorkspaceRevision, at: &Position) -> HitCursor {
    let mut bytes = Vec::with_capacity(CURSOR_HEAD + at.key.len() + at.name.len());
    bytes.push(CURSOR_VERSION);
    bytes.push(list as u8);
    bytes.extend_from_slice(&revision.workspace_id.0.to_be_bytes());
    bytes.extend_from_slice(&revision.sequence.to_be_bytes());
    bytes.push(at.stream as u8);
    bytes.extend_from_slice(&at.file.to_be_bytes());
    bytes.extend_from_slice(&at.idx.to_be_bytes());
    let key_len = u32::try_from(at.key.len()).unwrap_or(u32::MAX);
    bytes.extend_from_slice(&key_len.to_be_bytes());
    bytes.extend_from_slice(at.key.as_bytes());
    bytes.extend_from_slice(at.name.as_bytes());
    HitCursor(bytes)
}

pub(crate) fn decode_cursor(
    cursor: &HitCursor,
    list: List,
    revision: WorkspaceRevision,
) -> StoreResult<Position> {
    let malformed = || StoreError::Constraint("the hit cursor is malformed".into());
    let bytes = &cursor.0;
    if bytes.len() < CURSOR_HEAD || bytes[0] != CURSOR_VERSION {
        return Err(malformed());
    }
    let field = |from: usize, to: usize| &bytes[from..to];
    let u128_at = |from| u128::from_be_bytes(field(from, from + 16).try_into().unwrap_or([0; 16]));
    let u64_at = |from| u64::from_be_bytes(field(from, from + 8).try_into().unwrap_or([0; 8]));
    if bytes[1] != list as u8 {
        return Err(StoreError::Constraint(
            "the hit cursor belongs to another list".into(),
        ));
    }
    if u128_at(2) != revision.workspace_id.0 || u64_at(18) != revision.sequence {
        return Err(StoreError::Constraint(
            "the hit cursor belongs to another revision".into(),
        ));
    }
    let stream = match bytes[26] {
        0 => Stream::Base,
        1 => Stream::Overlay,
        _ => return Err(malformed()),
    };
    let key_len = u32::from_be_bytes(field(43, 47).try_into().unwrap_or([0; 4]));
    let split = usize::try_from(key_len)
        .ok()
        .and_then(|len| CURSOR_HEAD.checked_add(len))
        .filter(|&split| split <= bytes.len())
        .ok_or_else(malformed)?;
    let text = |range: &[u8]| {
        std::str::from_utf8(range)
            .map(str::to_owned)
            .map_err(|_| malformed())
    };
    Ok(Position {
        key: text(&bytes[CURSOR_HEAD..split])?,
        name: text(&bytes[split..])?,
        stream,
        file: u64_at(27).cast_signed(),
        idx: u64_at(35).cast_signed(),
    })
}
