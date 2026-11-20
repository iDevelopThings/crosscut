//! The edits that turn one version of a file into the next, as Tree-sitter needs them to
//! reuse the old tree.
//!
//! Lines are diffed with `imara-diff`, then each changed hunk is narrowed to the bytes that
//! actually differ, so a one-character change is a one-character edit and two distant changes
//! are two edits with everything between them reusable. The edits come last first: applying
//! them in that order, each is described in coordinates that the edits already applied have
//! not moved.

use imara_diff::{Algorithm, Diff, InternedInput};
use tree_sitter::{InputEdit, Point};

/// Where each row starts, as Tree-sitter counts rows: at zero and after every newline.
fn line_starts(text: &[u8]) -> Vec<usize> {
    let mut starts = vec![0];
    starts.extend(
        text.iter()
            .enumerate()
            .filter(|&(_, &byte)| byte == b'\n')
            .map(|(at, _)| at + 1),
    );
    starts
}

/// The boundaries of the non-empty lines, so line `i` is `bounds[i]..bounds[i + 1]`.
fn line_bounds(text: &[u8], starts: &[usize]) -> Vec<usize> {
    let mut bounds = starts.to_vec();
    if *bounds.last().expect("never empty") != text.len() {
        bounds.push(text.len());
    }
    bounds
}

fn lines<'t>(text: &'t [u8], bounds: &[usize]) -> impl Iterator<Item = &'t [u8]> {
    bounds.windows(2).map(|pair| &text[pair[0]..pair[1]])
}

/// The row and byte column of `byte`, given the text's line starts.
fn point(starts: &[usize], byte: usize) -> Point {
    let row = starts.partition_point(|&start| start <= byte) - 1;
    Point::new(row, byte - starts[row])
}

/// Where `start` moves to once `inserted` follows it.
fn advance(start: Point, inserted: &[u8]) -> Point {
    match inserted.iter().rposition(|&byte| byte == b'\n') {
        Some(last) => Point::new(
            start.row + inserted.iter().filter(|&&byte| byte == b'\n').count(),
            inserted.len() - last - 1,
        ),
        None => Point::new(start.row, start.column + inserted.len()),
    }
}

/// The edits from `old` to `new`, last first. Empty when they are equal.
pub(crate) fn edits(old: &[u8], new: &[u8]) -> Vec<InputEdit> {
    changes(old, new)
        .into_iter()
        .map(|(edit, _)| edit)
        .collect()
}

/// Each edit with the range of `new` it inserts.
fn changes(old: &[u8], new: &[u8]) -> Vec<(InputEdit, std::ops::Range<usize>)> {
    let old_starts = line_starts(old);
    let old_bounds = line_bounds(old, &old_starts);
    let new_bounds = line_bounds(new, &line_starts(new));
    let mut input = InternedInput::default();
    input.update_before(lines(old, &old_bounds));
    input.update_after(lines(new, &new_bounds));
    let diff = Diff::compute(Algorithm::Histogram, &input);

    let mut edits = Vec::new();
    for hunk in diff.hunks() {
        let mut start = old_bounds[hunk.before.start as usize];
        let mut old_end = old_bounds[hunk.before.end as usize];
        let new_start = new_bounds[hunk.after.start as usize];
        let mut new_end = new_bounds[hunk.after.end as usize];
        // Narrow the hunk to the bytes that differ, from both ends.
        let mut delta_start = new_start;
        while start < old_end && delta_start < new_end && old[start] == new[delta_start] {
            start += 1;
            delta_start += 1;
        }
        while old_end > start && new_end > delta_start && old[old_end - 1] == new[new_end - 1] {
            old_end -= 1;
            new_end -= 1;
        }
        if start == old_end && delta_start == new_end {
            continue;
        }
        edits.push((start, old_end, delta_start, new_end));
    }

    edits
        .into_iter()
        .rev()
        .map(|(start, old_end, new_start, new_end)| {
            // Everything before `start` is still the old text when this edit applies.
            let start_position = point(&old_starts, start);
            let edit = InputEdit {
                start_byte: start,
                old_end_byte: old_end,
                new_end_byte: start + (new_end - new_start),
                start_position,
                old_end_position: point(&old_starts, old_end),
                new_end_position: advance(start_position, &new[new_start..new_end]),
            };
            (edit, new_start..new_end)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Applies `edits` to `old` the way Tree-sitter applies them to a tree, checking each
    /// against the text it is applied to.
    fn apply(old: &[u8], new: &[u8]) -> Vec<u8> {
        let mut text = old.to_vec();
        let mut previous_start = usize::MAX;
        for (edit, inserted) in changes(old, new) {
            assert!(edit.start_byte < previous_start, "not last first");
            previous_start = edit.start_byte;
            let starts = line_starts(&text);
            assert_eq!(point(&starts, edit.start_byte), edit.start_position);
            assert_eq!(point(&starts, edit.old_end_byte), edit.old_end_position);
            let inserted = &new[inserted];
            assert_eq!(edit.new_end_byte, edit.start_byte + inserted.len());
            text.splice(edit.start_byte..edit.old_end_byte, inserted.iter().copied());
            let starts = line_starts(&text);
            assert_eq!(point(&starts, edit.new_end_byte), edit.new_end_position);
        }
        text
    }

    #[test]
    fn edits_turn_the_old_text_into_the_new_one_with_exact_positions() {
        let cases: &[(&str, &str)] = &[
            ("", ""),
            ("", "a\nb\n"),
            ("a\nb\n", ""),
            ("fn a() {}\n", "fn b() {}\n"),
            ("one\ntwo\nthree\n", "one\n2\nthree\nfour"),
            ("x = 1;\r\ny = 2;\r\n", "x = 10;\r\ny = 2;\r\nz = 3;\r\n"),
            ("no newline", "no newline at all"),
            ("a\nb\nc\nd\ne\n", "A\nb\nc\nd\nE\n"),
            ("é\nü\n", "é\nüß\n"),
            ("same\n", "same\n"),
        ];
        for (old, new) in cases {
            assert_eq!(
                apply(old.as_bytes(), new.as_bytes()),
                new.as_bytes(),
                "{old:?} -> {new:?}: {:?}",
                edits(old.as_bytes(), new.as_bytes())
            );
        }
    }

    #[test]
    fn distant_changes_are_separate_edits_narrowed_to_the_bytes_that_differ() {
        let old = "a\nkeep\nkeep\nkeep\nvalue = 1\n";
        let new = "b\nkeep\nkeep\nkeep\nvalue = 2\n";
        let edits = edits(old.as_bytes(), new.as_bytes());
        assert_eq!(edits.len(), 2, "{edits:?}");
        // Last first, each one byte wide.
        assert_eq!(
            (edits[0].start_byte, edits[0].old_end_byte),
            (old.len() - 2, old.len() - 1)
        );
        assert_eq!((edits[1].start_byte, edits[1].old_end_byte), (0, 1));
        assert!(edits.iter().all(|e| e.new_end_byte - e.start_byte == 1));
        assert!(super::edits(old.as_bytes(), old.as_bytes()).is_empty());
    }
}
