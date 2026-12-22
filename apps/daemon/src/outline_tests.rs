//! File outlines and coverage reports over the daemon's real parts, as `search_tests`
//! composes them: Git checkouts, the walk, the Tree-sitter extractor with the shipped
//! plugins and the SQLite store. The sources are the structural fixtures of every shipped
//! plugin (`tests/fixtures/structural`), whose `.facts` files record what an outline of each
//! must list. Nothing here names a language.

use std::path::{Path, PathBuf};

use crosscut_contracts::error::DomainError;
use crosscut_contracts::evidence::{Coverage, Cursor, GapReason, Page, PageRequest};
use crosscut_contracts::graph::{
    CoverageReport, GraphResult, StructuralQueries, Symbol, SymbolQuery,
};
use crosscut_contracts::scope::WorkspaceId;
use crosscut_contracts::source::WorkspacePath;
use crosscut_contracts::store::NameMatch;

use crate::indexing_tests::git_scratch::{add_worktree, git, on_one_root};
use crate::indexing_tests::{cx, path};
use crate::search_tests::Harness;
use crate::structural_tests::{position, root, signature};

/// A structural fixture, as the checkout holds it.
struct Source {
    relative: String,
    bytes: Vec<u8>,
    /// The `def` lines of its `.facts` file.
    definitions: Vec<String>,
    /// Whether its `.facts` file records a range the parser could not read.
    broken: bool,
}

/// Every plugin's structural fixtures under `src/`, a file no plugin owns, committed.
fn checkout(to: &Path) -> (PathBuf, Vec<Source>) {
    let mut sources = Vec::new();
    std::fs::create_dir_all(to.join("src")).unwrap();
    for dir in std::fs::read_dir(root()).unwrap() {
        for file in std::fs::read_dir(dir.unwrap().path()).unwrap() {
            let file = file.unwrap().path();
            let ext = file.extension().unwrap().to_str().unwrap();
            if ext == "facts" || ext == "rules" {
                continue;
            }
            let name = file.file_name().unwrap().to_str().unwrap().to_owned();
            let bytes = std::fs::read(&file).unwrap();
            std::fs::write(to.join("src").join(&name), &bytes).unwrap();
            let facts = std::fs::read_to_string(format!("{}.facts", file.display())).unwrap();
            sources.push(Source {
                relative: format!("src/{name}"),
                bytes,
                definitions: facts
                    .lines()
                    .filter(|line| line.starts_with("def "))
                    .map(str::to_owned)
                    .collect(),
                broken: facts.lines().any(|line| line.starts_with("error ")),
            });
        }
    }
    sources.sort_by(|a, b| a.relative.cmp(&b.relative));
    std::fs::write(to.join("NOTES.txt"), "no plugin owns this\n").unwrap();
    git(to, &["init", "-q"]);
    git(to, &["config", "core.autocrlf", "false"]);
    git(to, &["add", "-A"]);
    git(to, &["commit", "-q", "-m", "fixture"]);
    (to.to_path_buf(), sources)
}

fn page(limit: u32, after: Option<Cursor>) -> PageRequest {
    PageRequest { limit, after }
}

fn outline(
    harness: &Harness,
    workspace: WorkspaceId,
    file: &str,
    page: PageRequest,
) -> GraphResult<Page<Symbol>> {
    harness
        .registry
        .file_outline(&cx(), workspace, path(file), page)
}

fn coverage(
    harness: &Harness,
    workspace: WorkspaceId,
    under: Option<&str>,
    page: PageRequest,
) -> GraphResult<CoverageReport> {
    harness
        .registry
        .coverage(&cx(), workspace, under.map(path), page)
}

/// An outline's symbols as a `.facts` file's `def` lines, checking that each name is the
/// text at its range.
fn render(bytes: &[u8], symbols: &[Symbol]) -> Vec<String> {
    symbols
        .iter()
        .map(|symbol| {
            let range = symbol.handle.name_range;
            assert_eq!(
                &bytes[range.start as usize..range.end as usize],
                symbol.name.as_bytes()
            );
            format!(
                "def {:?} {} at {} lines {}-{} in {}{}",
                symbol.kind,
                symbol.name,
                position(bytes, range.start),
                symbol.body_lines.first + 1,
                symbol.body_lines.last + 1,
                symbol.containers.last().map_or("-", String::as_str),
                signature(&symbol.signature)
            )
        })
        .collect()
}

/// Each file's outline lists its definitions with their kinds, ranges, lines and containers,
/// as its facts record them, at the latest revision. A file that did not parse throughout
/// keeps the definitions it has and is a gap that names it, never an empty, complete
/// outline.
#[test]
fn an_outline_lists_each_files_declarations_and_a_file_that_does_not_parse_is_a_gap() {
    on_one_root("outline-fixtures", |scratch| {
        let harness = Harness::new(scratch);
        let (root, sources) = checkout(&scratch.join("a"));
        let a = harness.open(&root);
        assert!(sources.iter().filter(|s| s.broken).count() >= 3);
        for source in &sources {
            let answer = outline(&harness, a, &source.relative, page(1024, None)).unwrap();
            assert_eq!(answer.revision.sequence, harness.latest(a));
            assert_eq!(answer.provenance.provider.name, "tree-sitter");
            assert_eq!(
                render(&source.bytes, &answer.value.items),
                source.definitions,
                "{}",
                source.relative
            );
            assert!(answer.value.next.is_none());
            if source.broken {
                assert!(!answer.value.items.is_empty(), "{}", source.relative);
                let Coverage::Partial(gaps) = &answer.coverage else {
                    panic!("{}: {:?}", source.relative, answer.coverage);
                };
                assert_eq!(gaps.len(), 1, "{gaps:?}");
                assert_eq!(gaps[0].reason, GapReason::ParseError);
                assert_eq!(gaps[0].path, Some(path(&source.relative)));
            } else {
                assert_eq!(answer.coverage, Coverage::Complete, "{}", source.relative);
            }
        }

        // A file no rules index has no outline to give, and says so.
        let notes = outline(&harness, a, "NOTES.txt", page(10, None)).unwrap();
        assert!(notes.value.items.is_empty());
        let Coverage::Partial(gaps) = &notes.coverage else {
            panic!("{:?}", notes.coverage);
        };
        assert_eq!(gaps[0].path, Some(path("NOTES.txt")));
        // A path the revision does not hold is refused, not answered as an empty file.
        assert!(matches!(
            outline(&harness, a, "src/none", page(10, None)).unwrap_err(),
            DomainError::InvalidArgument(_)
        ));
    });
}

/// An unstaged edit made just before the call is in the outline, at a later revision, in
/// every file of every language.
#[test]
fn an_outline_reflects_an_unstaged_edit_made_just_before_the_call() {
    on_one_root("outline-edit", |scratch| {
        let harness = Harness::new(scratch);
        let (root, sources) = checkout(&scratch.join("a"));
        let a = harness.open(&root);
        let mut edited = 0;
        for source in sources.iter().filter(|s| !s.broken) {
            let before = outline(&harness, a, &source.relative, page(1024, None)).unwrap();
            let items = &before.value.items;
            // Where each line starts, so a definition is copied as the whole lines it spans:
            // its body may leave out a keyword before it.
            let starts: Vec<usize> = std::iter::once(0)
                .chain(
                    (source.bytes.iter().enumerate())
                        .filter(|(_, b)| **b == b'\n')
                        .map(|(at, _)| at + 1),
                )
                .collect();
            // The last definition whose lines hold no other's name but its own members', so
            // a copy of them beside it, renamed, is valid in whatever language the file is.
            let members = |of: &Symbol| {
                items
                    .iter()
                    .filter(|other| other.containers.ends_with(std::slice::from_ref(&of.name)))
                    .count()
            };
            let Some(copied) = items.iter().rev().find(|symbol| {
                let lines = symbol.body_lines;
                items
                    .iter()
                    .filter(|other| (lines.first..=lines.last).contains(&other.name_line))
                    .count()
                    == 1 + members(symbol)
            }) else {
                continue;
            };
            let from = starts[copied.body_lines.first as usize];
            let to = starts
                .get(copied.body_lines.last as usize + 1)
                .copied()
                .unwrap_or(source.bytes.len());
            let renamed = format!("{}Added", copied.name);
            let mut bytes = source.bytes[..to].to_vec();
            if !bytes.ends_with(b"\n") {
                bytes.push(b'\n');
            }
            bytes.extend_from_slice(&source.bytes[from..copied.handle.name_range.start as usize]);
            bytes.extend_from_slice(renamed.as_bytes());
            bytes.extend_from_slice(&source.bytes[copied.handle.name_range.end as usize..to]);
            bytes.extend_from_slice(b"\n");
            bytes.extend_from_slice(&source.bytes[to..]);
            std::fs::write(root.join(&source.relative), &bytes).unwrap();

            let after = outline(&harness, a, &source.relative, page(1024, None)).unwrap();
            assert!(after.revision.sequence > before.revision.sequence);
            assert_eq!(after.coverage, Coverage::Complete, "{}", source.relative);
            let added = (after.value.items.iter())
                .find(|symbol| symbol.name == renamed)
                .unwrap_or_else(|| panic!("{}: no {renamed}", source.relative));
            assert_eq!(added.kind, copied.kind);
            assert_eq!(added.containers, copied.containers);
            assert_eq!(
                after.value.items.len(),
                items.len() + 1 + members(copied),
                "{}",
                source.relative
            );
            edited += 1;
        }
        assert_eq!(edited, sources.iter().filter(|s| !s.broken).count());
    });
}

/// Pages continue by cursor at the first page's revision. A cursor is refused by another
/// workspace, another file and another operation, never answered with a restarted list.
#[test]
fn an_outline_pages_by_cursor_and_refuses_one_of_another_workspace_file_or_operation() {
    on_one_root("outline-pages", |scratch| {
        let harness = Harness::new(scratch);
        let (root, sources) = checkout(&scratch.join("a"));
        add_worktree(&root, &scratch.join("feature"), "feature");
        let a = harness.open(&root);
        let feature = harness.open(&scratch.join("feature"));
        let longest = sources.iter().max_by_key(|s| s.definitions.len()).unwrap();
        let other = sources
            .iter()
            .find(|s| s.relative != longest.relative && !s.definitions.is_empty())
            .unwrap();

        let whole = outline(&harness, a, &longest.relative, page(1024, None)).unwrap();
        let mut paged = Vec::new();
        let mut after = None;
        loop {
            let answer = outline(&harness, a, &longest.relative, page(2, after)).unwrap();
            assert_eq!(answer.revision, whole.revision);
            assert!(answer.value.items.len() <= 2);
            paged.extend(answer.value.items);
            match answer.value.next {
                Some(next) => after = Some(next),
                None => break,
            }
        }
        assert_eq!(paged, whole.value.items);

        let first = outline(&harness, a, &longest.relative, page(2, None)).unwrap();
        let cursor = first.value.next.unwrap();
        assert_eq!(
            outline(
                &harness,
                feature,
                &longest.relative,
                page(2, Some(cursor.clone()))
            )
            .unwrap_err(),
            DomainError::WrongScope {
                expected: feature,
                actual: a,
            }
        );
        assert!(matches!(
            outline(&harness, a, &other.relative, page(2, Some(cursor.clone()))).unwrap_err(),
            DomainError::InvalidArgument(_)
        ));
        assert!(matches!(
            coverage(&harness, a, None, page(2, Some(cursor))).unwrap_err(),
            DomainError::InvalidArgument(_)
        ));
        let search = harness
            .registry
            .search_symbols(
                &cx(),
                a,
                SymbolQuery {
                    name: NameMatch::Prefix(String::new()),
                    kinds: Vec::new(),
                    under: None,
                    page: page(1, None),
                },
            )
            .unwrap();
        assert!(matches!(
            outline(&harness, a, &longest.relative, page(2, search.value.next)).unwrap_err(),
            DomainError::InvalidArgument(_)
        ));
    });
}

/// A workspace's coverage counts its files, those indexed and those that did not parse,
/// lists the latter as gaps in path order beneath a directory, at the latest revision, pages
/// by cursor, refuses another workspace's cursor and follows an edit made just before.
#[test]
fn index_coverage_reports_what_is_indexed_its_revision_and_its_gaps() {
    on_one_root("coverage-report", |scratch| {
        let harness = Harness::new(scratch);
        let (root, sources) = checkout(&scratch.join("a"));
        add_worktree(&root, &scratch.join("feature"), "feature");
        let a = harness.open(&root);
        let feature = harness.open(&scratch.join("feature"));
        let broken: Vec<WorkspacePath> = sources
            .iter()
            .filter(|s| s.broken)
            .map(|s| path(&s.relative))
            .collect();

        let report = coverage(&harness, a, None, page(100, None)).unwrap();
        assert_eq!(report.revision.sequence, harness.latest(a));
        assert_eq!(report.provenance.provider.name, "tree-sitter");
        // Every language here has rules and nothing is pending, so the answer is complete.
        assert_eq!(report.coverage, Coverage::Complete);
        assert_eq!(report.value.files, sources.len() as u64 + 1);
        assert_eq!(report.value.files_indexed, sources.len() as u64);
        assert_eq!(report.value.files_with_parse_errors, broken.len() as u64);
        let gaps = &report.value.gaps;
        assert!(gaps.next.is_none());
        assert_eq!(
            gaps.items
                .iter()
                .map(|g| g.path.clone().unwrap())
                .collect::<Vec<_>>(),
            broken
        );
        assert!(gaps.items.iter().all(|g| g.reason == GapReason::ParseError));
        // The totals stay the workspace's; `under` narrows the gaps.
        let narrowed = coverage(&harness, a, Some("lib"), page(100, None)).unwrap();
        assert!(narrowed.value.gaps.items.is_empty());
        assert_eq!(narrowed.value.files, report.value.files);

        // One gap a page, each continuing at the first page's revision.
        let mut paged = Vec::new();
        let mut after = None;
        loop {
            let answer = coverage(&harness, a, None, page(1, after)).unwrap();
            assert_eq!(answer.revision, report.revision);
            paged.extend(answer.value.gaps.items);
            match answer.value.gaps.next {
                Some(next) => after = Some(next),
                None => break,
            }
        }
        assert_eq!(paged, gaps.items);
        let first = coverage(&harness, a, None, page(1, None)).unwrap();
        let cursor = first.value.gaps.next.unwrap();
        assert_eq!(
            coverage(&harness, feature, None, page(1, Some(cursor.clone()))).unwrap_err(),
            DomainError::WrongScope {
                expected: feature,
                actual: a,
            }
        );
        assert!(matches!(
            outline(&harness, a, broken[0].as_str(), page(1, Some(cursor))).unwrap_err(),
            DomainError::InvalidArgument(_)
        ));

        // A broken file given a whole one's bytes just before the call is no longer a gap.
        // The same extension as the broken file, so the same rules apply.
        let fixed = sources
            .iter()
            .find(|s| {
                !s.broken
                    && Path::new(&s.relative).extension()
                        == Path::new(broken[0].as_str()).extension()
            })
            .unwrap();
        std::fs::write(root.join(broken[0].as_str()), &fixed.bytes).unwrap();
        let after = coverage(&harness, a, None, page(100, None)).unwrap();
        assert!(after.revision.sequence > report.revision.sequence);
        assert_eq!(after.value.files_with_parse_errors, broken.len() as u64 - 1);
        assert_eq!(
            after
                .value
                .gaps
                .items
                .iter()
                .map(|g| g.path.clone().unwrap())
                .collect::<Vec<_>>(),
            broken[1..]
        );
    });
}
