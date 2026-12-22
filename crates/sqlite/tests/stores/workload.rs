//! The scale run's generated facts: names drawn from a skewed vocabulary, each file with
//! `DEFS` definitions and `REFS` references. Shared by `scale.rs` and by the daemon's ranked
//! search measurement (`apps/daemon/src/rank_scale_tests.rs`), which includes this file by
//! path because the service's ranking and this crate's store meet only in the daemon.

use crosscut_contracts::graph::{
    DefinitionFact, EdgeKind, FileFacts, Reach, ReferenceFact, SymbolKind,
};
use crosscut_contracts::source::ByteRange;

pub const DEFS: u32 = 40;
pub const REFS: u32 = 150;
pub const VOCABULARY: f64 = 50_000.0;

/// A deterministic xorshift generator.
pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    /// A rank in `0..VOCABULARY`, log-uniform, so rank 0 is about 6% of all draws.
    pub fn rank(&mut self) -> u64 {
        let u = (self.next() >> 11) as f64 / (1u64 << 53) as f64;
        (VOCABULARY.powf(u) - 1.0) as u64
    }
}

/// The name of rank `rank`: mixed-case letters scrambled from the rank, so prefixes spread.
pub fn name(rank: u64) -> String {
    let mut x = rank.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let mut out = String::new();
    for i in 0..8 {
        let letter = b'a' + (x % 26) as u8;
        out.push(if i == 0 && x.is_multiple_of(3) {
            letter.to_ascii_uppercase() as char
        } else {
            letter as char
        });
        x /= 26;
    }
    out.push_str(&rank.to_string());
    out
}

pub fn facts(rng: &mut Rng) -> FileFacts {
    let r = |start: u32| ByteRange {
        start,
        end: start + 4,
    };
    FileFacts {
        definitions: (0..DEFS)
            .map(|i| DefinitionFact {
                name: name(rng.rank()),
                kind: if i % 4 == 0 {
                    SymbolKind::Type
                } else {
                    SymbolKind::Function
                },
                name_range: r(i * 100),
                body_range: ByteRange {
                    start: i * 100,
                    end: i * 100 + 90,
                },
                name_line: i * 5,
                body_lines: crosscut_contracts::source::LineSpan {
                    first: i * 5,
                    last: i * 5 + 4,
                },
                container: None,
                signature: Default::default(),
            })
            .collect(),
        references: (0..REFS)
            .map(|i| ReferenceFact {
                name: name(rng.rank()),
                kind: EdgeKind::Calls,
                range: r(i * 20 + 5),
                line: i,
                enclosing: Some(i % DEFS),
                reach: Reach::Any,
                site: Default::default(),
            })
            .collect(),
        error_ranges: Vec::new(),
    }
}
