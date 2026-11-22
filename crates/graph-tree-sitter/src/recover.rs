//! Error recovery past a broken declaration.
//!
//! Tree-sitter's own recovery can let a half-typed declaration swallow every declaration
//! after it: a parameter list that never closes takes the next method in as parameters. So
//! a tree with errors is parsed again with a region of whole lines blanked, spaces for every
//! byte but line breaks, so every offset and line stays where it was. The candidates come
//! from the first error, looking inside an error node to the first broken thing it holds,
//! and the nodes holding that ([`candidates`]). The least damaged candidate is kept when it
//! is less damaged than the tree before it, and the next round starts from its first error.
//! What a blanked region held is read from the original tree, so blanking a region never
//! loses more than the original parse had there. Damage
//! is the bytes the parser could not read: an error node's, and for a token it had to supply,
//! the node it supplied it to. All of this reads only lines and the tree's error nodes, so it
//! holds for every grammar.

use crosscut_contracts::graph::ExtractError;
use crosscut_contracts::source::ByteRange;
use tree_sitter::{Node, Tree};

use crate::facts::error_nodes;

/// Rounds of blanking, each one more region, and the nodes whose lines are tried in each
/// round. A broken file costs at most `ROUNDS * 2 * CHAIN` more parses; a file without
/// errors costs none.
const ROUNDS: usize = 8;
const CHAIN: usize = 3;

/// A parse with some regions blanked.
pub(crate) struct Recovered {
    pub(crate) tree: Tree,
    /// The blanked regions, whole lines without the last one's line break, in position
    /// order, none inside another.
    pub(crate) blanked: Vec<ByteRange>,
    pub(crate) parses: u64,
}

/// A better parse of `bytes`, whose tree `original` has errors; `blanked` is empty when
/// blanking lessened no damage, and the tree is then `original`'s.
pub(crate) fn recover(
    bytes: &[u8],
    original: &Tree,
    mut parse: impl FnMut(&[u8]) -> Result<Tree, ExtractError>,
) -> Result<Recovered, ExtractError> {
    let mut text = bytes.to_vec();
    let mut blanked: Vec<ByteRange> = Vec::new();
    let mut current = original.clone();
    let mut harm = damage(current.root_node());
    let mut parses = 0;
    for _ in 0..ROUNDS {
        if !current.root_node().has_error() {
            break;
        }
        // The best trial so far: its tree, region and damage.
        let mut best: Option<(Tree, ByteRange, usize)> = None;
        for region in candidates(&text, &current) {
            let mut trial = text.clone();
            blank(&mut trial, region);
            let tree = parse(&trial)?;
            parses += 1;
            let left = damage(tree.root_node());
            let clean = !tree.root_node().has_error();
            if left < best.as_ref().map_or(harm, |(_, _, b)| *b) {
                best = Some((tree, region, left));
            }
            if clean {
                break;
            }
        }
        let Some((tree, region, left)) = best else {
            break;
        };
        blank(&mut text, region);
        blanked.retain(|inner| !contains(region, *inner));
        blanked.push(region);
        current = tree;
        harm = left;
    }
    blanked.sort_by_key(|region| region.start);
    Ok(Recovered {
        tree: current,
        blanked,
        parses,
    })
}

/// The bytes the parser could not read: each error node's, and for a missing token the
/// node holding it, which the parser closed where it could.
fn damage(root: Node<'_>) -> usize {
    error_nodes(root)
        .into_iter()
        .map(|node| match node.parent() {
            Some(parent) if node.is_missing() => parent.byte_range().len(),
            _ => node.byte_range().len(),
        })
        .sum()
}

/// The regions of `text` to try blanking for the first error of `tree`, whose nodes are the
/// first broken thing it holds and the nodes holding that, nearest first: each one's first
/// line, then each one's lines. A single line is tried first, since a broken construct's
/// own line is usually where it opens; all its lines when its body is what cannot be read.
/// None is tried twice, none is blank already, and the whole file is not tried.
fn candidates(text: &[u8], tree: &Tree) -> Vec<ByteRange> {
    let Some(mut node) = error_nodes(tree.root_node()).into_iter().next() else {
        return Vec::new();
    };
    // An error node can hold well-formed nodes before the one that broke.
    while let Some(inner) = first_broken_child(node) {
        node = inner;
    }
    let mut chain = Vec::new();
    let mut at = Some(node);
    while let Some(holder) = at.filter(|holder| holder.parent().is_some()) {
        chain.push(holder);
        at = holder.parent();
    }
    let mut regions: Vec<ByteRange> = Vec::new();
    let add = |region: ByteRange, regions: &mut Vec<ByteRange>| {
        let blank_already = text[region.start as usize..region.end as usize]
            .iter()
            .all(u8::is_ascii_whitespace);
        if !blank_already && !regions.contains(&region) {
            regions.push(region);
        }
    };
    for holder in chain.iter().take(CHAIN) {
        add(line_at(text, holder.start_byte()), &mut regions);
    }
    for holder in chain.iter().take(CHAIN) {
        let first = line_at(text, holder.start_byte());
        let last = line_at(
            text,
            holder.end_byte().saturating_sub(1).max(holder.start_byte()),
        );
        add(
            ByteRange::new(first.start, last.end).expect("a node ends where it starts or later"),
            &mut regions,
        );
    }
    regions
}

fn contains(outer: ByteRange, inner: ByteRange) -> bool {
    outer.start <= inner.start && inner.end <= outer.end
}

fn first_broken_child(node: Node<'_>) -> Option<Node<'_>> {
    let mut cursor = node.walk();
    node.children(&mut cursor)
        .find(|child| child.is_error() || child.is_missing() || child.has_error())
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
    let offset = |n: usize| u32::try_from(n).expect("the extractor refuses larger files");
    ByteRange::new(offset(start), offset(end)).expect("a line ends where it starts or later")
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
