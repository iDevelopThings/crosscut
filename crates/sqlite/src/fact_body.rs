//! The stored form of [`FileFacts`]: one compact, versioned BLOB per record (`facts.body`).
//!
//! ```text
//! body       = version:u8  count definition*  count reference*  count range*
//! definition = string symbol-kind range range varint lines option signature
//!                                         (name, kind, name, body, name line, body lines, container)
//! reference  = string edge-kind range varint option reach site
//!                                         (name, kind, range, line, enclosing, reach)
//! signature  = varint flags, then what they say is there: varint least, varint most, string type
//!                                         (1 declares, 2 least, 4 most, 8 type, 16 overriding,
//!                                         32 qualifiers, 64 parameter types: a count, then
//!                                         each one's text, name (empty for none) and 1 for a
//!                                         pointer,
//!                                         128 gives the object it is called on, 256 a pointer)
//! site       = varint flags, then what they say is there: varint arguments, string through
//!                                         (1 arguments, then the through code times 2, 16
//!                                         argument types: a count, then each a code and its own);
//!                                         a given through is its name, for code 7 how many
//!                                         arguments, then code and own through
//! range      = varint start  varint length                   (end = start + length)
//! lines      = varint first  varint count                    (last = first + count)
//! option     = varint 0 for None, n + 1 for Some(n)
//! string     = varint byte-length, UTF-8 bytes
//! symbol-kind = varint code; code OTHER is followed by a string
//! edge-kind  = varint code
//! reach      = varint code
//! ```
//!
//! Varints are unsigned LEB128 in their shortest form. A range is stored as start and length,
//! so an end before its start cannot be written; its stored analogue, an end beyond
//! `u32::MAX`, is rejected. Decoding rejects every malformed input as
//! [`StoreError::Corrupt`] and never panics, and never reserves memory from a count before
//! checking that the remaining bytes can hold that many elements. The codes are part of the
//! format: a change to them, or to the layout, is a new version. Version 5 lacks the flags from
//! 16 on, so it reads as version 6 does. Version 4 has no signatures
//! and sites, which are then their defaults: what its rules gave.
//!
//! The `signature` and `site` columns of a posting hold the same encodings, or `NULL` for a
//! default.

use crosscut_contracts::graph::{
    Arity, DefinitionFact, EdgeKind, FileFacts, ParameterType, Reach, ReferenceFact, Signature,
    SiteFacts, SymbolKind, Through,
};
use crosscut_contracts::source::{ByteRange, LineSpan};
use crosscut_contracts::store::{FACT_ROW_LIMIT, StoreError, StoreResult};

/// The layout this build writes.
pub(crate) const VERSION: u8 = 6;

/// The oldest layout it reads: the first a release wrote.
const OLDEST: u8 = 4;

/// Code of [`SymbolKind::Other`]; the built-in kinds are 0 to 9.
const OTHER: u64 = 10;

/// Fewest bytes each element can occupy in any version read, which bounds how many a body of a given length can
/// hold: a definition is an empty name, a kind, two ranges, a line, lines and an option.
const MIN_DEFINITION: usize = 1 + 1 + 2 + 2 + 1 + 2 + 1;
/// An empty name, a kind, a range, a line, an option and a reach.
const MIN_REFERENCE: usize = 1 + 1 + 2 + 1 + 1 + 1;
const MIN_RANGE: usize = 2;

fn symbol_code(kind: &SymbolKind) -> u64 {
    match kind {
        SymbolKind::Namespace => 0,
        SymbolKind::Module => 1,
        SymbolKind::Type => 2,
        SymbolKind::Interface => 3,
        SymbolKind::Function => 4,
        SymbolKind::Method => 5,
        SymbolKind::Field => 6,
        SymbolKind::Property => 7,
        SymbolKind::Variable => 8,
        SymbolKind::Constant => 9,
        SymbolKind::Other(_) => OTHER,
    }
}

fn edge_code(kind: EdgeKind) -> u64 {
    match kind {
        EdgeKind::Calls => 0,
        EdgeKind::References => 1,
        EdgeKind::Imports => 2,
        EdgeKind::Inherits => 3,
        EdgeKind::Implements => 4,
        EdgeKind::Contains => 5,
    }
}

/// Encodes `facts`. Refuses, as [`StoreError::Unrepresentable`], a record that is not well
/// formed: a range whose end is before its start, which [`ByteRange::new`] never builds but
/// its public fields allow, a `container` that is not the index of a definition before its
/// own, or an `enclosing` that is not the index of one of the record's definitions.
pub(crate) fn encode(facts: &FileFacts) -> StoreResult<Vec<u8>> {
    if let Some(problem) = misplaced(&facts.definitions, &facts.references) {
        return Err(StoreError::Unrepresentable(problem));
    }
    let mut out = Writer(Vec::with_capacity(estimate(facts)));
    out.0.push(VERSION);
    out.count(facts.definitions.len());
    for definition in &facts.definitions {
        out.string(&definition.name);
        out.varint(symbol_code(&definition.kind));
        if let SymbolKind::Other(text) = &definition.kind {
            out.string(text);
        }
        out.range(definition.name_range)?;
        out.range(definition.body_range)?;
        out.varint(u64::from(definition.name_line));
        out.lines(definition.body_lines)?;
        out.option(definition.container);
        out.signature(&definition.signature);
    }
    out.count(facts.references.len());
    for reference in &facts.references {
        out.string(&reference.name);
        out.varint(edge_code(reference.kind));
        out.range(reference.range)?;
        out.varint(u64::from(reference.line));
        out.option(reference.enclosing);
        out.varint(reach_code(reference.reach));
        out.site(&reference.site);
    }
    out.count(facts.error_ranges.len());
    for range in &facts.error_ranges {
        out.range(*range)?;
    }
    Ok(out.0)
}

/// A capacity close to the encoded size, so encoding a large record does not reallocate
/// repeatedly.
fn estimate(facts: &FileFacts) -> usize {
    let names: usize = facts
        .definitions
        .iter()
        .map(|d| d.name.len())
        .sum::<usize>()
        + facts.references.iter().map(|r| r.name.len()).sum::<usize>();
    16 + names
        + facts.definitions.len() * 16
        + facts.references.len() * 9
        + facts.error_ranges.len() * 4
}

/// Whether `index` names one of the first `definitions` definitions.
fn is_definition(index: u32, definitions: usize) -> bool {
    usize::try_from(index).is_ok_and(|index| index < definitions)
}

/// What is wrong with the record's indexes, if anything. A container comes before what it
/// holds, so every chain of containers ends and can be followed in one pass.
fn misplaced(definitions: &[DefinitionFact], references: &[ReferenceFact]) -> Option<String> {
    let container = definitions.iter().enumerate().find_map(|(at, d)| {
        d.container
            .filter(|&c| !is_definition(c, at))
            .map(|c| (at, c))
    });
    if let Some((at, container)) = container {
        return Some(format!(
            "definition {at} has container {container}, which is not before it"
        ));
    }
    references
        .iter()
        .filter_map(|reference| reference.enclosing)
        .find(|&i| !is_definition(i, definitions.len()))
        .map(|index| {
            format!(
                "definition index {index} in a record of {} definitions",
                definitions.len()
            )
        })
}

/// Decodes a body written by [`encode`]. Any other input is `Corrupt`, so what it returns
/// can be indexed by `container` and `enclosing` without checking.
pub(crate) fn decode(bytes: &[u8]) -> StoreResult<FileFacts> {
    let mut input = Reader { bytes, at: 0 };
    let version = input.byte()?;
    if !(OLDEST..=VERSION).contains(&version) {
        return Err(corrupt(format!("unknown fact body version {version}")));
    }
    let count = input.count(MIN_DEFINITION)?;
    if count > FACT_ROW_LIMIT {
        return Err(corrupt(format!("{count} definitions exceed the row limit")));
    }
    let mut definitions = Vec::with_capacity(count);
    for _ in 0..count {
        let name = input.string()?;
        let kind = match input.varint()? {
            OTHER => SymbolKind::Other(input.string()?),
            code => symbol_kind(code)?,
        };
        definitions.push(DefinitionFact {
            name,
            kind,
            name_range: input.range()?,
            body_range: input.range()?,
            name_line: input.u32()?,
            body_lines: input.lines()?,
            container: input.option()?,
            signature: if version == OLDEST {
                Signature::default()
            } else {
                input.signature()?
            },
        });
    }
    let count = input.count(MIN_REFERENCE)?;
    if definitions.len() + count > FACT_ROW_LIMIT {
        return Err(corrupt(format!(
            "{} definitions and {count} references exceed the row limit",
            definitions.len()
        )));
    }
    let mut references = Vec::with_capacity(count);
    for _ in 0..count {
        references.push(ReferenceFact {
            name: input.string()?,
            kind: edge_kind(input.varint()?)?,
            range: input.range()?,
            line: input.u32()?,
            enclosing: input.option()?,
            reach: reach(input.varint()?)?,
            site: if version == OLDEST {
                SiteFacts::default()
            } else {
                input.site()?
            },
        });
    }
    let count = input.count(MIN_RANGE)?;
    if definitions.len() + references.len() + count > FACT_ROW_LIMIT {
        return Err(corrupt(format!(
            "{count} unreadable ranges take the record past the row limit"
        )));
    }
    let mut error_ranges = Vec::with_capacity(count);
    for _ in 0..count {
        error_ranges.push(input.range()?);
    }
    if let Some(problem) = misplaced(&definitions, &references) {
        return Err(corrupt(problem));
    }
    if input.at != bytes.len() {
        return Err(corrupt(format!(
            "{} trailing bytes after the fact body",
            bytes.len() - input.at
        )));
    }
    Ok(FileFacts {
        definitions,
        references,
        error_ranges,
    })
}

fn corrupt(message: String) -> StoreError {
    StoreError::Corrupt(message)
}

fn symbol_kind(code: u64) -> StoreResult<SymbolKind> {
    Ok(match code {
        0 => SymbolKind::Namespace,
        1 => SymbolKind::Module,
        2 => SymbolKind::Type,
        3 => SymbolKind::Interface,
        4 => SymbolKind::Function,
        5 => SymbolKind::Method,
        6 => SymbolKind::Field,
        7 => SymbolKind::Property,
        8 => SymbolKind::Variable,
        9 => SymbolKind::Constant,
        other => return Err(corrupt(format!("unknown symbol kind code {other}"))),
    })
}

fn edge_kind(code: u64) -> StoreResult<EdgeKind> {
    Ok(match code {
        0 => EdgeKind::Calls,
        1 => EdgeKind::References,
        2 => EdgeKind::Imports,
        3 => EdgeKind::Inherits,
        4 => EdgeKind::Implements,
        5 => EdgeKind::Contains,
        other => return Err(corrupt(format!("unknown edge kind code {other}"))),
    })
}

fn through_code(through: &Through) -> u64 {
    match through {
        Through::Unknown => 0,
        Through::Bare => 1,
        Through::Own => 2,
        Through::Named(_) => 3,
        Through::Value(_) => 4,
        Through::Untyped => 5,
        Through::Given(_, None, _) => 6,
        Through::Given(_, Some(_), _) => 7,
        Through::Pointer(_) => 8,
        Through::Pointee(_) => 9,
    }
}

fn reach_code(reach: Reach) -> u64 {
    match reach {
        Reach::Any => 0,
        Reach::Member => 1,
        Reach::Type => 2,
    }
}

fn reach(code: u64) -> StoreResult<Reach> {
    Ok(match code {
        0 => Reach::Any,
        1 => Reach::Member,
        2 => Reach::Type,
        other => return Err(corrupt(format!("unknown reach code {other}"))),
    })
}

/// The stored form of a posting's signature: `None` for the default.
pub(crate) fn encode_signature(signature: &Signature) -> Option<Vec<u8>> {
    (*signature != Signature::default()).then(|| {
        let mut out = Writer(Vec::new());
        out.signature(signature);
        out.0
    })
}

/// The stored form of a posting's site: `None` for the default.
pub(crate) fn encode_site(site: &SiteFacts) -> Option<Vec<u8>> {
    (*site != SiteFacts::default()).then(|| {
        let mut out = Writer(Vec::new());
        out.site(site);
        out.0
    })
}

/// Reads what [`encode_signature`] or [`encode_site`] wrote with `read`.
fn whole<T>(bytes: &[u8], read: fn(&mut Reader<'_>) -> StoreResult<T>) -> StoreResult<T> {
    let mut input = Reader { bytes, at: 0 };
    let value = read(&mut input)?;
    if input.at != bytes.len() {
        return Err(corrupt("trailing bytes after a posting's facts".into()));
    }
    Ok(value)
}

pub(crate) fn decode_signature(bytes: &[u8]) -> StoreResult<Signature> {
    whole(bytes, |input| input.signature())
}

pub(crate) fn decode_site(bytes: &[u8]) -> StoreResult<SiteFacts> {
    whole(bytes, |input| input.site())
}

struct Writer(Vec<u8>);

impl Writer {
    fn varint(&mut self, mut value: u64) {
        loop {
            let low = (value & 0x7f) as u8;
            value >>= 7;
            if value == 0 {
                self.0.push(low);
                return;
            }
            self.0.push(low | 0x80);
        }
    }

    fn count(&mut self, n: usize) {
        // usize is at most 64 bits on every supported target.
        self.varint(n as u64);
    }

    fn string(&mut self, text: &str) {
        self.count(text.len());
        self.0.extend_from_slice(text.as_bytes());
    }

    fn range(&mut self, range: ByteRange) -> StoreResult<()> {
        let length = range.end.checked_sub(range.start).ok_or_else(|| {
            StoreError::Unrepresentable(format!(
                "byte range ends at {} before it starts at {}",
                range.end, range.start
            ))
        })?;
        self.varint(u64::from(range.start));
        self.varint(u64::from(length));
        Ok(())
    }

    fn lines(&mut self, lines: LineSpan) -> StoreResult<()> {
        let count = lines.last.checked_sub(lines.first).ok_or_else(|| {
            StoreError::Unrepresentable(format!(
                "lines end at {} before they start at {}",
                lines.last, lines.first
            ))
        })?;
        self.varint(u64::from(lines.first));
        self.varint(u64::from(count));
        Ok(())
    }

    fn option(&mut self, value: Option<u32>) {
        self.varint(value.map_or(0, |n| u64::from(n) + 1));
    }

    fn signature(&mut self, signature: &Signature) {
        let most = signature.parameters.and_then(|arity| arity.most);
        self.varint(
            u64::from(signature.declares)
                | u64::from(signature.parameters.is_some()) << 1
                | u64::from(most.is_some()) << 2
                | u64::from(signature.of_type.is_some()) << 3
                | u64::from(signature.overriding) << 4
                | u64::from(!signature.qualifiers.is_empty()) << 5
                | u64::from(signature.types.is_some()) << 6
                | u64::from(signature.gives_object) << 7
                | u64::from(signature.points) << 8,
        );
        if let Some(arity) = signature.parameters {
            self.varint(u64::from(arity.least));
        }
        if let Some(most) = most {
            self.varint(u64::from(most));
        }
        if let Some(name) = &signature.of_type {
            self.string(name);
        }
        if !signature.qualifiers.is_empty() {
            self.string(&signature.qualifiers);
        }
        if let Some(types) = &signature.types {
            self.count(types.len());
            for each in types {
                self.string(&each.text);
                self.string(each.name.as_deref().unwrap_or_default());
                self.varint(u64::from(each.points));
            }
        }
    }

    fn site(&mut self, site: &SiteFacts) {
        self.varint(
            u64::from(site.arguments.is_some())
                | through_code(&site.through) << 1
                | u64::from(!site.types.is_empty()) << 4,
        );
        if let Some(arguments) = site.arguments {
            self.varint(u64::from(arguments));
        }
        self.through(&site.through);
        if !site.types.is_empty() {
            self.count(site.types.len());
            for each in &site.types {
                self.varint(through_code(each));
                self.through(each);
            }
        }
    }

    /// What follows a through's code.
    fn through(&mut self, through: &Through) {
        match through {
            Through::Unknown | Through::Bare | Through::Own | Through::Untyped => {}
            Through::Named(name) | Through::Value(name) => self.string(name),
            Through::Given(name, arguments, of) => {
                self.string(name);
                if let Some(count) = arguments {
                    self.varint(u64::from(*count));
                }
                self.varint(through_code(of));
                self.through(of);
            }
            Through::Pointer(of) | Through::Pointee(of) => {
                self.varint(through_code(of));
                self.through(of);
            }
        }
    }
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Reader<'_> {
    fn remaining(&self) -> usize {
        self.bytes.len() - self.at
    }

    fn byte(&mut self) -> StoreResult<u8> {
        let byte = *self
            .bytes
            .get(self.at)
            .ok_or_else(|| corrupt("the fact body is truncated".into()))?;
        self.at += 1;
        Ok(byte)
    }

    /// An unsigned LEB128 value of at most 64 bits in its shortest form.
    fn varint(&mut self) -> StoreResult<u64> {
        let mut value = 0u64;
        for shift in (0..64).step_by(7) {
            let byte = self.byte()?;
            let bits = u64::from(byte & 0x7f);
            if shift == 63 && bits > 1 {
                return Err(corrupt("a varint overflows 64 bits".into()));
            }
            value |= bits << shift;
            if byte & 0x80 == 0 {
                if byte == 0 && shift > 0 {
                    return Err(corrupt("a varint is not in its shortest form".into()));
                }
                return Ok(value);
            }
        }
        Err(corrupt("a varint is longer than ten bytes".into()))
    }

    fn u32(&mut self) -> StoreResult<u32> {
        let value = self.varint()?;
        u32::try_from(value).map_err(|_| corrupt(format!("{value} does not fit 32 bits")))
    }

    /// A count of elements of at least `min_size` bytes each, refused when the remaining
    /// bytes cannot hold that many, so no allocation is sized by an untrusted count.
    fn count(&mut self, min_size: usize) -> StoreResult<usize> {
        let value = self.varint()?;
        let fits = usize::try_from(value).ok().filter(|n| {
            n.checked_mul(min_size)
                .is_some_and(|b| b <= self.remaining())
        });
        fits.ok_or_else(|| {
            corrupt(format!(
                "a count of {value} exceeds the {} bytes left",
                self.remaining()
            ))
        })
    }

    fn string(&mut self) -> StoreResult<String> {
        let length = self.count(1)?;
        let bytes = &self.bytes[self.at..self.at + length];
        self.at += length;
        String::from_utf8(bytes.to_vec())
            .map_err(|error| corrupt(format!("a name is not UTF-8: {error}")))
    }

    fn range(&mut self) -> StoreResult<ByteRange> {
        let start = self.u32()?;
        let length = self.u32()?;
        let end = start
            .checked_add(length)
            .ok_or_else(|| corrupt(format!("a range from {start} of {length} bytes overflows")))?;
        Ok(ByteRange { start, end })
    }

    fn lines(&mut self) -> StoreResult<LineSpan> {
        let first = self.u32()?;
        let count = self.u32()?;
        let last = first
            .checked_add(count)
            .ok_or_else(|| corrupt(format!("lines from {first} for {count} overflow")))?;
        Ok(LineSpan { first, last })
    }

    fn option(&mut self) -> StoreResult<Option<u32>> {
        match self.varint()? {
            0 => Ok(None),
            n => u32::try_from(n - 1)
                .map(Some)
                .map_err(|_| corrupt(format!("an index of {} does not fit 32 bits", n - 1))),
        }
    }

    fn signature(&mut self) -> StoreResult<Signature> {
        let flags = self.varint()?;
        if flags > 511 || flags & 6 == 4 {
            return Err(corrupt(format!("unknown signature flags {flags}")));
        }
        let parameters = if flags & 2 == 0 {
            None
        } else {
            Some(Arity {
                least: self.u32()?,
                most: if flags & 4 == 0 {
                    None
                } else {
                    Some(self.u32()?)
                },
            })
        };
        Ok(Signature {
            declares: flags & 1 != 0,
            parameters,
            of_type: if flags & 8 == 0 {
                None
            } else {
                Some(self.string()?)
            },
            overriding: flags & 16 != 0,
            gives_object: flags & 128 != 0,
            points: flags & 256 != 0,
            qualifiers: if flags & 32 == 0 {
                String::new()
            } else {
                self.string()?
            },
            types: if flags & 64 == 0 {
                None
            } else {
                let count = self.count(3)?;
                let mut types = Vec::with_capacity(count);
                for _ in 0..count {
                    let text = self.string()?;
                    let name = Some(self.string()?).filter(|name| !name.is_empty());
                    let points = match self.varint()? {
                        0 => false,
                        1 => true,
                        other => return Err(corrupt(format!("unknown pointer code {other}"))),
                    };
                    types.push(ParameterType { text, points, name });
                }
                Some(types)
            },
        })
    }

    fn site(&mut self) -> StoreResult<SiteFacts> {
        let flags = self.varint()?;
        if flags > 31 {
            return Err(corrupt(format!("unknown site flags {flags}")));
        }
        let arguments = if flags & 1 == 0 {
            None
        } else {
            Some(self.u32()?)
        };
        Ok(SiteFacts {
            arguments,
            through: self.through(flags >> 1 & 7)?,
            types: if flags & 16 == 0 {
                Vec::new()
            } else {
                let count = self.count(1)?;
                let mut types = Vec::with_capacity(count);
                for _ in 0..count {
                    let code = self.varint()?;
                    types.push(self.through(code)?);
                }
                types
            },
        })
    }

    fn through(&mut self, code: u64) -> StoreResult<Through> {
        Ok(match code {
            0 => Through::Unknown,
            1 => Through::Bare,
            2 => Through::Own,
            3 => Through::Named(self.string()?),
            4 => Through::Value(self.string()?),
            5 => Through::Untyped,
            6 | 7 => {
                let name = self.string()?;
                let arguments = if code == 7 {
                    let count = u32::try_from(self.varint()?);
                    Some(count.map_err(|_| corrupt("too many arguments".into()))?)
                } else {
                    None
                };
                let of = self.varint()?;
                Through::Given(name, arguments, Box::new(self.through(of)?))
            }
            8 | 9 => {
                let of = self.varint()?;
                let of = Box::new(self.through(of)?);
                if code == 8 {
                    Through::Pointer(of)
                } else {
                    Through::Pointee(of)
                }
            }
            other => return Err(corrupt(format!("unknown through code {other}"))),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn range(start: u32, end: u32) -> ByteRange {
        ByteRange { start, end }
    }

    fn definition(name: &str, kind: SymbolKind, container: Option<u32>) -> DefinitionFact {
        DefinitionFact {
            name: name.into(),
            kind,
            name_range: range(3, 7),
            body_range: range(0, 40),
            name_line: 1,
            body_lines: LineSpan { first: 0, last: 3 },
            container,
            signature: Signature::default(),
        }
    }

    fn reference(name: &str, kind: EdgeKind, enclosing: Option<u32>) -> ReferenceFact {
        ReferenceFact {
            name: name.into(),
            kind,
            range: range(10, 12),
            line: 1,
            enclosing,
            reach: Reach::Any,
            site: SiteFacts::default(),
        }
    }

    fn round_trip(facts: &FileFacts) {
        let bytes = encode(facts).unwrap();
        assert_eq!(bytes[0], VERSION);
        assert_eq!(&decode(&bytes).unwrap(), facts);
    }

    fn every_kind() -> FileFacts {
        let mut definitions: Vec<_> = crate::codec::BUILT_IN_SYMBOL_KINDS
            .into_iter()
            .enumerate()
            .map(|(n, kind)| definition(&format!("d{n}"), kind, n.checked_sub(1).map(|p| p as u32)))
            .collect();
        definitions.push(definition("empty", SymbolKind::Other(String::new()), None));
        definitions.push(definition(
            "über",
            SymbolKind::Other("Ünïcödé 種類 🦀".into()),
            Some(0),
        ));
        definitions.push(definition("", SymbolKind::Function, Some(11)));
        let references = [
            EdgeKind::Calls,
            EdgeKind::References,
            EdgeKind::Imports,
            EdgeKind::Inherits,
            EdgeKind::Implements,
            EdgeKind::Contains,
        ]
        .into_iter()
        .enumerate()
        .map(|(n, kind)| reference(&format!("r{n}"), kind, Some(n as u32)))
        .chain([reference("none", EdgeKind::Calls, None)])
        .collect();
        FileFacts {
            definitions,
            references,
            error_ranges: vec![range(0, 0), range(5, 9)],
        }
    }

    #[test]
    fn a_version_5_body_still_reads() {
        let mut declared = definition("Draw", SymbolKind::Method, None);
        declared.signature = Signature {
            declares: true,
            of_type: Some("Box".into()),
            ..Signature::default()
        };
        let mut call = reference("Close", EdgeKind::Calls, Some(0));
        call.site = SiteFacts {
            arguments: Some(2),
            through: Through::Given("Lid".into(), None, Box::new(Through::Named("Box".into()))),
            types: Vec::new(),
        };
        let facts = FileFacts {
            definitions: vec![declared],
            references: vec![call],
            ..FileFacts::default()
        };
        // Nothing here has a flag or code later than version 5, which it was written as.
        let mut body = encode(&facts).unwrap();
        body[0] = 5;
        assert_eq!(decode(&body).unwrap(), facts);
    }

    #[test]
    fn empty_facts_round_trip_in_four_bytes() {
        let empty = FileFacts::default();
        assert_eq!(encode(&empty).unwrap(), [VERSION, 0, 0, 0]);
        round_trip(&empty);
    }

    #[test]
    fn every_kind_other_with_empty_and_non_ascii_text_and_none_versus_zero_round_trip() {
        let facts = every_kind();
        round_trip(&facts);
        // `Some(0)` and `None` are told apart.
        let decoded = decode(&encode(&facts).unwrap()).unwrap();
        assert_eq!(decoded.definitions[0].container, None);
        assert_eq!(decoded.definitions[1].container, Some(0));
    }

    #[test]
    fn every_signature_and_site_round_trips_in_a_body_and_in_a_posting() {
        let mut facts = FileFacts::default();
        for declares in [false, true] {
            for parameters in [
                None,
                Some(Arity {
                    least: 0,
                    most: Some(0),
                }),
                Some(Arity {
                    least: 2,
                    most: None,
                }),
                Some(Arity {
                    least: 1,
                    most: Some(u32::MAX),
                }),
            ] {
                for of_type in [None, Some("Größe".to_owned())] {
                    let signature = Signature {
                        declares,
                        parameters,
                        types: of_type.is_some().then(|| {
                            vec![
                                ParameterType {
                                    text: "const Box &".into(),
                                    points: true,
                                    name: Some("Box".into()),
                                },
                                ParameterType::default(),
                            ]
                        }),
                        qualifiers: if declares {
                            "const".into()
                        } else {
                            String::new()
                        },
                        overriding: declares,
                        gives_object: declares,
                        points: declares,
                        of_type,
                    };
                    let stored = encode_signature(&signature);
                    assert_eq!(stored.is_none(), signature == Signature::default());
                    if let Some(stored) = stored {
                        assert_eq!(decode_signature(&stored).unwrap(), signature);
                    }
                    let mut own = definition("d", SymbolKind::Method, None);
                    own.signature = signature;
                    facts.definitions.push(own);
                }
            }
        }
        for arguments in [None, Some(0), Some(u32::MAX)] {
            for through in [
                Through::Unknown,
                Through::Bare,
                Through::Own,
                Through::Untyped,
                Through::Named("Box".into()),
                Through::Value("lid_".into()),
                Through::Given("Lid".into(), Some(3), Box::new(Through::Untyped)),
                Through::Given(
                    "Lid".into(),
                    None,
                    Box::new(Through::Given(
                        "Box".into(),
                        Some(0),
                        Box::new(Through::Named("ui".into())),
                    )),
                ),
            ] {
                let site = SiteFacts {
                    arguments,
                    types: arguments.map_or(Vec::new(), |_| {
                        let to = || Box::new(through.clone());
                        vec![
                            Through::Unknown,
                            through.clone(),
                            Through::Pointer(to()),
                            Through::Pointee(to()),
                        ]
                    }),
                    through,
                };
                let stored = encode_site(&site);
                assert_eq!(stored.is_none(), site == SiteFacts::default());
                if let Some(stored) = stored {
                    assert_eq!(decode_site(&stored).unwrap(), site);
                }
                let mut own = reference("r", EdgeKind::Calls, None);
                own.site = site;
                facts.references.push(own);
            }
        }
        round_trip(&facts);
        for bad in [&[0x80, 4][..], &[4, 1], &[2], &[0, 0]] {
            assert!(
                matches!(decode_signature(bad), Err(StoreError::Corrupt(_))),
                "{bad:?}"
            );
        }
        for bad in [&[14][..], &[6], &[32], &[0, 0]] {
            assert!(
                matches!(decode_site(bad), Err(StoreError::Corrupt(_))),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn extreme_ranges_round_trip() {
        let facts = FileFacts {
            definitions: vec![DefinitionFact {
                name: "x".into(),
                kind: SymbolKind::Type,
                name_range: range(u32::MAX, u32::MAX),
                body_range: range(0, u32::MAX),
                name_line: u32::MAX,
                body_lines: LineSpan {
                    first: 0,
                    last: u32::MAX,
                },
                container: None,
                signature: Signature::default(),
            }],
            references: vec![ReferenceFact {
                name: "y".into(),
                kind: EdgeKind::Contains,
                range: range(u32::MAX - 1, u32::MAX),
                line: u32::MAX,
                enclosing: Some(0),
                reach: Reach::Member,
                site: SiteFacts::default(),
            }],
            error_ranges: vec![range(u32::MAX, u32::MAX), range(0, u32::MAX)],
        };
        round_trip(&facts);
    }

    #[test]
    fn a_record_of_exactly_the_row_limit_round_trips() {
        let half = FACT_ROW_LIMIT / 2;
        let facts = FileFacts {
            definitions: (0..half)
                .map(|n| {
                    let container = (n as u32).checked_sub(1);
                    definition(&format!("name{n}"), SymbolKind::Method, container)
                })
                .collect(),
            references: (0..FACT_ROW_LIMIT - half)
                .map(|n| reference(&format!("ref{n}"), EdgeKind::Calls, None))
                .collect(),
            error_ranges: Vec::new(),
        };
        round_trip(&facts);
    }

    #[test]
    fn a_backwards_range_or_lines_are_unrepresentable() {
        let range = FileFacts {
            error_ranges: vec![range(5, 4)],
            ..FileFacts::default()
        };
        let mut backwards = definition("a", SymbolKind::Type, None);
        backwards.body_lines = LineSpan { first: 4, last: 3 };
        let lines = FileFacts {
            definitions: vec![backwards],
            ..FileFacts::default()
        };
        for facts in [range, lines] {
            assert!(matches!(
                encode(&facts),
                Err(StoreError::Unrepresentable(_))
            ));
        }
    }

    #[test]
    fn an_index_that_names_no_definition_or_a_container_not_before_it_is_unrepresentable() {
        // A container one past the last definition, its own, and a later one, which would
        // let a chain of containers loop; and an enclosing in a record of none.
        let containers = |of: &[Option<u32>]| FileFacts {
            definitions: of
                .iter()
                .map(|&c| definition("a", SymbolKind::Type, c))
                .collect(),
            ..FileFacts::default()
        };
        let enclosing = FileFacts {
            references: vec![reference("r", EdgeKind::Calls, Some(0))],
            ..FileFacts::default()
        };
        for facts in [
            containers(&[Some(1)]),
            containers(&[Some(0)]),
            containers(&[Some(1), None]),
            enclosing,
        ] {
            let outcome = encode(&facts);
            assert!(
                matches!(outcome, Err(StoreError::Unrepresentable(_))),
                "{outcome:?}"
            );
        }
        // A container just before, and an enclosing of the last definition, are accepted.
        round_trip(&FileFacts {
            definitions: vec![
                definition("a", SymbolKind::Type, None),
                definition("b", SymbolKind::Type, Some(0)),
            ],
            references: vec![reference("r", EdgeKind::Calls, Some(1))],
            error_ranges: Vec::new(),
        });
    }

    /// A body with one definition named `name`, kind `kind_bytes`, two ranges and lines.
    fn one_definition(name: &[u8], kind_bytes: &[u8]) -> Vec<u8> {
        let mut bytes = vec![VERSION, 1, name.len() as u8];
        bytes.extend_from_slice(name);
        bytes.extend_from_slice(kind_bytes);
        bytes.extend_from_slice(&[0, 1, 0, 1, 0, 0, 0, 0]);
        // No container, no signature, no references, no error ranges.
        bytes.extend_from_slice(&[0, 0, 0]);
        bytes
    }

    #[test]
    fn every_malformed_input_is_corrupt_and_never_panics() {
        let valid = encode(&every_kind()).unwrap();
        let mut trailing = valid.clone();
        trailing.push(0);
        // The well-formed control decodes.
        assert!(decode(&one_definition(b"ok", &[4])).is_ok());
        // Minimal definitions and references, so every count fits the bytes and only the
        // row bound rejects the body.
        let minimal = |definitions: usize, references: usize| {
            let mut w = Writer(vec![VERSION]);
            w.count(definitions);
            for _ in 0..definitions {
                w.0.extend_from_slice(&[0, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
            }
            w.count(references);
            for _ in 0..references {
                w.0.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0]);
            }
            w.count(0);
            w.0
        };
        assert!(decode(&minimal(1, FACT_ROW_LIMIT - 1)).is_ok());
        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("empty input", vec![]),
            ("unknown version", vec![VERSION + 1, 0, 0, 0]),
            ("version zero", vec![0, 0, 0, 0]),
            ("missing counts", vec![VERSION]),
            ("missing the last count", vec![VERSION, 0, 0]),
            ("truncated mid-record", valid[..valid.len() / 2].to_vec()),
            ("truncated by one byte", valid[..valid.len() - 1].to_vec()),
            ("trailing bytes", trailing),
            ("unterminated varint", vec![VERSION, 0x80]),
            (
                "varint over ten bytes",
                vec![
                    VERSION, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0,
                ],
            ),
            (
                "varint over 64 bits",
                vec![
                    VERSION, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x02,
                ],
            ),
            (
                "varint not in shortest form",
                vec![VERSION, 0x80, 0x00, 0, 0],
            ),
            (
                "count beyond the remaining bytes",
                vec![VERSION, 0xff, 0xff, 0xff, 0xff, 0x0f, 0, 0],
            ),
            ("count of u64::MAX", {
                let mut b = vec![VERSION];
                let mut w = Writer(Vec::new());
                w.varint(u64::MAX);
                b.extend_from_slice(&w.0);
                b
            }),
            (
                "name longer than the input",
                vec![VERSION, 1, 0x20, b'a', b'b', b'c', b'd', b'e', b'f'],
            ),
            ("name not UTF-8", one_definition(&[0xff, 0xfe], &[4])),
            ("unknown symbol kind", one_definition(b"ok", &[11])),
            (
                "other kind text longer than the input",
                vec![VERSION, 1, 0, 10, 0x7f, 0, 0, 0, 0],
            ),
            ("unknown edge kind", vec![VERSION, 0, 1, 0, 6, 0, 0, 0, 0]),
            ("unknown reach", vec![VERSION, 0, 1, 0, 1, 0, 0, 0, 0, 2, 0]),
            (
                "range end beyond u32::MAX",
                vec![VERSION, 0, 0, 1, 0xff, 0xff, 0xff, 0xff, 0x0f, 1],
            ),
            (
                "range start beyond u32::MAX",
                vec![VERSION, 0, 0, 1, 0x80, 0x80, 0x80, 0x80, 0x10, 0],
            ),
            (
                "last line beyond u32::MAX",
                vec![
                    VERSION, 1, 0, 4, 0, 0, 0, 0, 0, 0xff, 0xff, 0xff, 0xff, 0x0f, 1, 0, 0, 0,
                ],
            ),
            (
                "index beyond u32::MAX",
                vec![
                    VERSION, 0, 1, 0, 0, 0, 0, 0, 0x81, 0x80, 0x80, 0x80, 0x10, 0,
                ],
            ),
            (
                "reference line beyond u32::MAX",
                vec![
                    VERSION, 0, 1, 0, 0, 0, 0, 0x80, 0x80, 0x80, 0x80, 0x10, 0, 0, 0,
                ],
            ),
            (
                "container that names no definition",
                vec![VERSION, 1, 0, 4, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0],
            ),
            (
                "container that is the definition itself",
                vec![VERSION, 1, 0, 4, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0],
            ),
            (
                "enclosing that names no definition",
                vec![VERSION, 0, 1, 0, 0, 0, 0, 0, 1, 0, 0],
            ),
            ("unreadable ranges past the row limit", {
                let mut w = Writer(vec![VERSION, 0, 0]);
                w.count(FACT_ROW_LIMIT + 1);
                w.0.extend(std::iter::repeat_n(0, 2 * (FACT_ROW_LIMIT + 1)));
                w.0
            }),
            (
                "more definitions than the row limit",
                minimal(FACT_ROW_LIMIT + 1, 0),
            ),
            (
                "more definitions and references than the row limit",
                minimal(1, FACT_ROW_LIMIT),
            ),
        ];
        for (what, bytes) in cases {
            let outcome = std::panic::catch_unwind(|| decode(&bytes));
            match outcome {
                Ok(Err(StoreError::Corrupt(_))) => {}
                other => panic!("{what}: expected Corrupt, got {other:?}"),
            }
        }
    }
}
