//! The bounds on one page of a graph read, set low over the daemon's real parts as
//! `search_tests` composes them: a text search page that stops at its file or byte bound and
//! continues, a ranked search over more distinct names than it may score, and a ranked page
//! that stops after the names it may look up. The source is the `repo-a` indexing fixture: a
//! text file, then two files each defining `Widget` with a `Size` or `size` member, one of
//! them inside a `Shop` namespace: four distinct names, `Shop` matching no query here. Nothing
//! here names a language. The shipped bounds are [`ReadLimits::default`].

use crosscut_contracts::evidence::{Coverage, Cursor, GapReason, PageRequest};
use crosscut_contracts::graph::{RankQuery, StructuralQueries, TextQuery};
use crosscut_service::graph::ReadLimits;

use crate::indexing_tests::git_scratch::on_one_root;
use crate::indexing_tests::{committed, cx};
use crate::search_tests::Harness;

fn text(after: Option<Cursor>) -> TextQuery {
    TextQuery {
        pattern: "Widget".into(),
        regex: false,
        case_sensitive: true,
        under: None,
        page: PageRequest { limit: 100, after },
    }
}

fn rank(after: Option<Cursor>) -> RankQuery {
    RankQuery {
        name: "i".into(),
        kinds: Vec::new(),
        under: None,
        page: PageRequest { limit: 100, after },
    }
}

/// A text search page that reaches its file or byte bound ends there, even with no match
/// yet, and its cursor continues after the last file it read, so the pages walk to the end
/// and together hold every match.
#[test]
fn a_text_search_page_stops_at_its_file_or_byte_bound_and_its_cursor_walks_on_to_the_end() {
    for (label, limits) in [
        (
            "read-bounds-files",
            ReadLimits {
                text_files: 1,
                ..ReadLimits::default()
            },
        ),
        (
            "read-bounds-bytes",
            ReadLimits {
                text_bytes: 1,
                ..ReadLimits::default()
            },
        ),
    ] {
        on_one_root(label, |scratch| {
            let harness = Harness::with_read_limits(scratch, limits);
            let a = harness.open(&committed("repo-a", &scratch.join("a")));
            let (mut pages, mut after) = (Vec::new(), None);
            loop {
                let answer = harness.registry.search_text(&cx(), a, text(after)).unwrap();
                assert_eq!(answer.coverage, Coverage::Complete, "{label}");
                let paths: Vec<String> = answer
                    .value
                    .items
                    .iter()
                    .map(|found| found.path.as_str().to_owned())
                    .collect();
                pages.push(paths);
                match answer.value.next {
                    Some(next) => after = Some(next),
                    None => break,
                }
            }
            assert_eq!(
                pages,
                [vec![], vec!["src/Widget.cs"], vec!["web/widget.ts"]],
                "{label}: one file a page, the first without a match"
            );
        });
    }
}

/// A ranked search scores at most its bound of distinct names, the first in name order, and
/// says so with a `limit_reached` gap; exactly that many names is complete.
#[test]
fn a_ranked_search_over_more_names_than_its_bound_ranks_the_first_and_says_so() {
    for (cap, names) in [
        (3, vec!["Size", "size"]),
        (4, vec!["Size", "size", "Widget", "Widget"]),
    ] {
        on_one_root(&format!("read-bounds-names-{cap}"), |scratch| {
            let limits = ReadLimits {
                ranked_names: cap,
                ..ReadLimits::default()
            };
            let harness = Harness::with_read_limits(scratch, limits);
            let a = harness.open(&committed("repo-a", &scratch.join("a")));
            let answer = harness.registry.rank_symbols(&cx(), a, rank(None)).unwrap();
            let got: Vec<&str> = answer
                .value
                .items
                .iter()
                .map(|ranked| ranked.symbol.name.as_str())
                .collect();
            assert_eq!(got, names, "cap {cap}");
            assert_eq!(answer.value.next, None, "cap {cap}");
            match (&answer.coverage, cap) {
                (Coverage::Complete, 4) => {}
                (Coverage::Partial(gaps), 3) => {
                    assert_eq!(gaps.len(), 1, "{gaps:?}");
                    assert_eq!(gaps[0].reason, GapReason::LimitReached);
                }
                (coverage, _) => panic!("cap {cap}: {coverage:?}"),
            }
        });
    }
}

/// A ranked page stops after the names it may look up, and its cursor continues with the
/// next name: one name a page here, so three pages for the fixture's three names, together
/// holding every symbol in rank order.
#[test]
fn a_ranked_page_stops_after_its_bound_of_names_and_its_cursor_walks_on_to_the_end() {
    on_one_root("read-bounds-probes", |scratch| {
        let limits = ReadLimits {
            probes: 1,
            ..ReadLimits::default()
        };
        let harness = Harness::with_read_limits(scratch, limits);
        let a = harness.open(&committed("repo-a", &scratch.join("a")));
        let (mut pages, mut after) = (Vec::new(), None);
        loop {
            let answer = harness
                .registry
                .rank_symbols(&cx(), a, rank(after))
                .unwrap();
            assert_eq!(answer.coverage, Coverage::Complete);
            let found: Vec<String> = answer
                .value
                .items
                .iter()
                .map(|ranked| format!("{} {}", ranked.symbol.name, ranked.symbol.handle.path))
                .collect();
            pages.push(found);
            match answer.value.next {
                Some(next) => after = Some(next),
                None => break,
            }
        }
        assert_eq!(
            pages,
            [
                vec!["Size src/Widget.cs"],
                vec!["size web/widget.ts"],
                vec!["Widget src/Widget.cs", "Widget web/widget.ts"],
            ]
        );
    });
}
