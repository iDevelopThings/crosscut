//! Error recovery past a broken declaration.
//!
//! Tree-sitter's own recovery can let a half-typed declaration swallow every declaration
//! after it: a parameter list that never closes takes the next method in as parameters. So
//! a tree with errors is parsed again with one line blanked, spaces for every byte but line
//! breaks, so every offset and line stays where it was. The candidates are the line where the
//! first error starts and the lines where the nodes holding it start, nearest first, since a
//! broken construct's own line is usually where it opens. A candidate is kept when its tree
//! has fewer errors than the tree before it, the fewest of the candidates tried, and the next
//! round starts from its first error. All of this reads only lines and the tree's error
//! nodes, so it holds for every grammar.

use crosscut_contracts::graph::ExtractError;
use crosscut_contracts::source::ByteRange;
use tree_sitter::Tree;

use crate::facts::error_ranges;

/// Rounds of blanking, each one more line, and candidate lines tried in each round. A broken
/// file costs at most `ROUNDS * CANDIDATES` more parses; a file without errors costs none.
const ROUNDS: usize = 4;
const CANDIDATES: usize = 3;

/// A parse with some lines blanked.
pub(crate) struct Recovered {
    pub(crate) tree: Tree,
    /// The blanked lines, each without its line break, in position order.
    pub(crate) blanked: Vec<ByteRange>,
    pub(crate) parses: u64,
}

/// A better parse of `bytes`, whose tree `original` has errors; `blanked` is empty when
/// blanking no line removed an error, and the tree is then `original`'s.
pub(crate) fn recover(
    bytes: &[u8],
    original: &Tree,
    mut parse: impl FnMut(&[u8]) -> Result<Tree, ExtractError>,
) -> Result<Recovered, ExtractError> {
    let mut text = bytes.to_vec();
    let mut blanked: Vec<ByteRange> = Vec::new();
    let mut current = original.clone();
    let mut errors = error_ranges(current.root_node());
    let mut parses = 0;
    for _ in 0..ROUNDS {
        let Some(&first) = errors.first() else { break };
        let mut best: Option<(Tree, ByteRange, Vec<ByteRange>)> = None;
        for line in candidates(bytes, &current, first, &blanked) {
            let mut trial = text.clone();
            blank(&mut trial, line);
            let tree = parse(&trial)?;
            parses += 1;
            let left = error_ranges(tree.root_node());
            let bound = best.as_ref().map_or(errors.len(), |(_, _, b)| b.len());
            if left.len() < bound {
                let clean = left.is_empty();
                best = Some((tree, line, left));
                if clean {
                    break;
                }
            }
        }
        let Some((tree, line, left)) = best else {
            break;
        };
        blank(&mut text, line);
        blanked.push(line);
        current = tree;
        errors = left;
    }
    blanked.sort_by_key(|line| line.start);
    Ok(Recovered {
        tree: current,
        blanked,
        parses,
    })
}

/// The lines to try blanking for the error at `first`: its own line, then the line each node
/// holding it starts on, nearest first, none twice and none blanked already.
fn candidates(
    bytes: &[u8],
    tree: &Tree,
    first: ByteRange,
    blanked: &[ByteRange],
) -> Vec<ByteRange> {
    let mut lines: Vec<ByteRange> = Vec::new();
    let mut node = tree
        .root_node()
        .descendant_for_byte_range(first.start as usize, first.end as usize);
    let mut starts = vec![first.start as usize];
    while let Some(at) = node {
        starts.push(at.start_byte());
        node = at.parent();
    }
    for start in starts {
        let line = line_at(bytes, start);
        let blank_already = bytes[line.start as usize..line.end as usize]
            .iter()
            .all(u8::is_ascii_whitespace);
        if blank_already || lines.contains(&line) || blanked.contains(&line) {
            continue;
        }
        lines.push(line);
        if lines.len() == CANDIDATES {
            break;
        }
    }
    lines
}

/// The line holding byte `at`, without its line break.
fn line_at(bytes: &[u8], at: usize) -> ByteRange {
    let at = at.min(bytes.len());
    let start = bytes[..at]
        .iter()
        .rposition(|&b| b == b'\n')
        .map_or(0, |n| n + 1);
    let mut end = bytes[at..]
        .iter()
        .position(|&b| b == b'\n')
        .map_or(bytes.len(), |n| at + n);
    if end > start && bytes[end - 1] == b'\r' {
        end -= 1;
    }
    let range = |n: usize| u32::try_from(n).expect("the extractor refuses larger files");
    ByteRange::new(range(start), range(end)).expect("a line ends where it starts or later")
}

fn blank(text: &mut [u8], line: ByteRange) {
    for byte in &mut text[line.start as usize..line.end as usize] {
        if *byte != b'\n' && *byte != b'\r' {
            *byte = b' ';
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_is_found_without_its_break_and_blanked_keeping_every_offset() {
        let bytes = b"one\r\ntwo\nthree";
        assert_eq!(line_at(bytes, 0), ByteRange::new(0, 3).unwrap());
        assert_eq!(line_at(bytes, 6), ByteRange::new(5, 8).unwrap());
        assert_eq!(line_at(bytes, 14), ByteRange::new(9, 14).unwrap());
        let mut text = bytes.to_vec();
        blank(&mut text, line_at(bytes, 6));
        assert_eq!(&text, b"one\r\n   \nthree");
    }
}
