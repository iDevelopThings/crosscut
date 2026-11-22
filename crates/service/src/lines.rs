//! Two versions of a file compared by line (`imara-diff`, histogram), for change impact and
//! anchors: which lines each side changed, and where each unchanged line went.

use std::ops::Range;

use imara_diff::{Algorithm, Diff, InternedInput};

/// The lines, numbered from 0, that each side of a file changed: removed or replaced
/// before, inserted or replacing after; where each unchanged line before is after; and each
/// hunk as its lines on both sides. A line is its bytes through its newline.
pub(crate) struct Lines {
    pub(crate) before: Vec<u32>,
    pub(crate) after: Vec<u32>,
    pub(crate) kept: Vec<Option<u32>>,
    pub(crate) hunks: Vec<(Range<u32>, Range<u32>)>,
    /// How many lines the after side has.
    pub(crate) after_count: u32,
}

pub(crate) fn changed_lines(before: &[u8], after: &[u8]) -> Lines {
    let input = InternedInput::new(before, after);
    let diff = Diff::compute(Algorithm::Histogram, &input);
    let mut lines = Lines {
        before: Vec::new(),
        after: Vec::new(),
        kept: vec![None; input.before.len()],
        hunks: Vec::new(),
        after_count: input.after.len() as u32,
    };
    let (mut b, mut a) = (0u32, 0u32);
    for hunk in diff.hunks() {
        while b < hunk.before.start {
            lines.kept[b as usize] = Some(a);
            b += 1;
            a += 1;
        }
        lines.before.extend(hunk.before.clone());
        lines.after.extend(hunk.after.clone());
        lines.hunks.push((hunk.before.clone(), hunk.after.clone()));
        b = hunk.before.end;
        a = hunk.after.end;
    }
    while (b as usize) < lines.kept.len() {
        lines.kept[b as usize] = Some(a);
        b += 1;
        a += 1;
    }
    lines
}

impl Lines {
    /// Where line `line` before is after: `Ok` with its line when unchanged (the line just
    /// past the end maps to the one past the after side's end), else `Err` with the lines
    /// that replaced the hunk holding it, which are empty for a deletion.
    pub(crate) fn map(&self, line: u32) -> Result<u32, Range<u32>> {
        if line as usize >= self.kept.len() {
            return Ok(self.after_count);
        }
        if let Some(after) = self.kept[line as usize] {
            return Ok(after);
        }
        let hunk = self
            .hunks
            .iter()
            .find(|(before, _)| before.contains(&line))
            .map_or(0..0, |(_, after)| after.clone());
        Err(hunk)
    }

    /// The share of both sides' lines left unchanged, from 0 to 1, as a rename's similarity.
    pub(crate) fn similarity(&self) -> f64 {
        let kept = self.kept.iter().flatten().count();
        let total = self.kept.len() + self.after_count as usize;
        if total == 0 {
            return 1.0;
        }
        (2 * kept) as f64 / total as f64
    }
}
