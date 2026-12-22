//! The [`SymbolIndex`] contract, case by case, over views built through [`ViewStore`] and
//! compared with the brute-force [`FactsModel`].
//!
//! [`ViewStore`]: crosscut_contracts::store::ViewStore

use std::collections::BTreeSet;

use crosscut_contracts::graph::{
    DefinitionFact, EdgeKind, ExtractionProfile, FileFacts, Reach, ReferenceFact, SymbolKind,
};
use crosscut_contracts::revision::{FileChange, FileEntry};
use crosscut_contracts::scope::{WorkspaceId, WorkspaceRevision};
use crosscut_contracts::source::{ByteRange, WorkspacePath};
use crosscut_contracts::store::{
    BATCH_LIMIT, GapFile, HitCursor, IndexTarget, NameMatch, PAGE_LIMIT, StoreError, SymbolIndex,
};

use crate::model::{FactsModel, ViewModel};
use crate::support::{
    Scratch, amend, base_key, cx, file, index_all, interrupted, path, profile, register, replace,
    rev, sealed_base,
};

fn x() -> Option<ExtractionProfile> {
    Some(profile("x"))
}

fn range(start: u32) -> ByteRange {
    ByteRange {
        start,
        end: start + 3,
    }
}

/// Facts with these definitions and references; `errors` unreadable ranges.
fn facts(
    definitions: &[(&str, SymbolKind)],
    references: &[(&str, EdgeKind, Option<u32>)],
    errors: usize,
) -> FileFacts {
    FileFacts {
        definitions: (0..)
            .zip(definitions)
            .map(|(i, (name, kind))| DefinitionFact {
                name: (*name).into(),
                kind: kind.clone(),
                name_range: range(i * 10),
                body_range: ByteRange {
                    start: i * 10,
                    end: i * 10 + 9,
                },
                name_line: i * 3 + 1,
                body_lines: crosscut_contracts::source::LineSpan {
                    first: i * 3,
                    last: i * 3 + 2,
                },
                container: i.checked_sub(1),
                signature: Default::default(),
            })
            .collect(),
        references: (0..)
            .zip(references)
            .map(|(i, (name, kind, enclosing))| ReferenceFact {
                name: (*name).into(),
                kind: *kind,
                range: range(1000 + i * 10),
                line: 100 + i,
                enclosing: *enclosing,
                reach: Reach::Any,
                site: Default::default(),
            })
            .collect(),
        error_ranges: (0..errors).map(|i| range(5000 + i as u32)).collect(),
    }
}

/// A store, the facts it holds, and the views the test published.
struct World {
    scratch: Scratch,
    facts: FactsModel,
}

impl World {
    fn new(tag: &str) -> Self {
        Self {
            scratch: Scratch::new(tag),
            facts: FactsModel::default(),
        }
    }

    fn index(&self) -> &dyn SymbolIndex {
        self.scratch.index()
    }

    /// A file at `at` with content `n` whose facts are stored, unless `facts` is `None`.
    fn file(&mut self, at: &str, n: u32, stored: Option<FileFacts>) -> FileEntry {
        let entry = file(at, n, x());
        if let Some(facts) = stored {
            let key = entry.fact_key().unwrap();
            self.scratch
                .facts()
                .put_many(&cx(), vec![(key.clone(), facts.clone())])
                .unwrap();
            self.facts.0.insert(key, facts);
        }
        entry
    }
}

fn upsert(f: &FileEntry) -> FileChange {
    FileChange::Upsert(f.clone())
}

/// Every definition hit as `(path, index)`, read in pages of `limit`, checking that the
/// pages repeat nothing and keep each name's hits together.
fn all_definitions(
    index: &dyn SymbolIndex,
    revision: WorkspaceRevision,
    name: &NameMatch,
    kinds: &[SymbolKind],
    under: Option<&WorkspacePath>,
    limit: u32,
) -> Vec<(String, u32)> {
    let mut after: Option<HitCursor> = None;
    let mut hits = Vec::new();
    for _ in 0..100_000 {
        let page = index
            .definitions(&cx(), revision, name, kinds, under, after.as_ref(), limit)
            .unwrap();
        assert!(page.hits.len() <= limit.max(1) as usize);
        hits.extend(page.hits);
        match page.next {
            Some(next) => after = Some(next),
            None => break,
        }
    }
    // The hits of one fold come out together, and within it those of one exact name.
    let groups = |key: &dyn Fn(&str) -> String| {
        let keys: Vec<String> = hits.iter().map(|h| key(&h.definition.name)).collect();
        let mut closed = BTreeSet::new();
        for pair in keys.windows(2) {
            if pair[0] != pair[1] {
                assert!(
                    closed.insert(pair[0].clone()),
                    "hits of {:?} split",
                    pair[0]
                );
                assert!(!closed.contains(&pair[1]), "hits of {:?} split", pair[1]);
            }
        }
    };
    let fold = |name: &str| -> String { name.chars().flat_map(char::to_lowercase).collect() };
    groups(&fold);
    groups(&|name| format!("{}\0{name}", fold(name)));
    let mut keys: Vec<(String, u32)> = hits.iter().map(|h| (h.path.to_string(), h.index)).collect();
    let len = keys.len();
    keys.sort();
    keys.dedup();
    assert_eq!(keys.len(), len, "a hit was repeated");
    keys
}

fn all_references(
    index: &dyn SymbolIndex,
    revision: WorkspaceRevision,
    name: &str,
    kinds: &[EdgeKind],
    limit: u32,
) -> Vec<(String, u32)> {
    let mut after: Option<HitCursor> = None;
    let mut keys = Vec::new();
    for _ in 0..100_000 {
        let page = index
            .references_to(&cx(), revision, name, kinds, after.as_ref(), limit)
            .unwrap();
        keys.extend(page.hits.iter().map(|h| (h.path.to_string(), h.index)));
        match page.next {
            Some(next) => after = Some(next),
            None => break,
        }
    }
    let len = keys.len();
    keys.sort();
    keys.dedup();
    assert_eq!(keys.len(), len, "a hit was repeated");
    keys
}

fn exact(name: &str) -> NameMatch {
    NameMatch::Exact(name.into())
}

fn prefix(text: &str) -> NameMatch {
    NameMatch::Prefix(text.into())
}

/// Workspace 1 on a base whose files share names with an overlay that replaces, removes
/// and adds files. Revision 1 is the first overlay; revision 2 amends it. Returns the
/// views of both.
fn two_streams(world: &mut World) -> [ViewModel; 2] {
    use SymbolKind::{Function, Method, Type, Variable};
    let target = |n: usize| vec![("Target", Function); n];
    let base_files = vec![
        world.file(
            "lib/a",
            1,
            Some(facts(
                &[("Target", Function), ("Other", Type), ("target", Function)],
                &[("Target", EdgeKind::Calls, Some(1))],
                0,
            )),
        ),
        world.file(
            "lib/b",
            2,
            Some(facts(
                &[("Target", Function), ("Target", Method)],
                &[
                    ("Target", EdgeKind::References, None),
                    ("Other", EdgeKind::Calls, None),
                ],
                0,
            )),
        ),
        world.file("lib/c", 3, Some(facts(&target(1), &[], 0))),
        world.file(
            "app/d",
            4,
            Some(facts(
                &[("Helper", Function)],
                &[("Target", EdgeKind::Calls, Some(0))],
                0,
            )),
        ),
        world.file("app/e", 5, None),
    ];
    let views = world.scratch.views();
    sealed_base(views, base_key(1), &base_files);
    index_all(views, IndexTarget::Base(base_key(1)));
    register(&world.scratch, 1, None);
    let base = ViewModel::of(&base_files);

    let first = vec![
        upsert(&world.file("lib/a", 11, Some(facts(&target(2), &[], 0)))),
        FileChange::Remove(path("lib/b")),
        upsert(&world.file(
            "app/f",
            12,
            Some(facts(
                &[("Target", Variable)],
                &[("Target", EdgeKind::Imports, Some(0))],
                0,
            )),
        )),
    ];
    let views = world.scratch.views();
    replace(views, 1, 1, Some(base_key(1)), first.clone()).unwrap();
    index_all(views, IndexTarget::Overlay(WorkspaceId(1)));
    let second = vec![
        upsert(&world.file("app/f", 13, Some(facts(&target(3), &[], 0)))),
        upsert(&world.file("lib/g", 14, Some(facts(&[("target", Function)], &[], 0)))),
    ];
    let views = world.scratch.views();
    amend(views, 1, 1, 2, second.clone()).unwrap();
    index_all(views, IndexTarget::Overlay(WorkspaceId(1)));
    let one = base.applied(&first);
    let two = one.applied(&second);
    [one, two]
}

#[test]
fn definition_names_list_each_name_of_the_view_once_in_fold_order_in_pages_of_any_limit() {
    let mut world = World::new("lookup-names");
    let views = two_streams(&mut world);
    let index = world.index();
    let fold = |name: &str| {
        name.chars()
            .flat_map(char::to_lowercase)
            .collect::<String>()
    };
    // Every name either stream holds: the base's, though the overlay replaced some of its
    // files, and each overlay version's.
    let posted = ["Helper", "Other", "Target", "target"];
    for (n, view) in views.iter().enumerate() {
        let revision = rev(1, n as u64 + 1);
        let named = std::cell::RefCell::new(BTreeSet::new());
        world
            .facts
            .definitions(view, |d| named.borrow_mut().insert(d.name.clone()));
        for limit in [0, 1, 2, PAGE_LIMIT] {
            let mut listed: Vec<String> = Vec::new();
            loop {
                let page = index
                    .definition_names(&cx(), revision, listed.last().map(String::as_str), limit)
                    .unwrap();
                assert!(page.len() <= limit.max(1) as usize);
                let done = page.len() < limit.max(1) as usize;
                listed.extend(page);
                if done {
                    break;
                }
            }
            let mut ordered = listed.clone();
            ordered.sort_by_key(|name| (fold(name), name.clone()));
            ordered.dedup();
            assert_eq!(listed, ordered, "in fold order, each once (limit {limit})");
            for name in named.borrow().iter() {
                assert!(listed.contains(name), "{name} is missing (limit {limit})");
            }
            assert!(listed.iter().all(|name| posted.contains(&name.as_str())));
        }
    }
}

#[test]
fn paging_through_a_name_in_both_streams_with_any_limit_yields_exactly_the_models_hits() {
    let mut world = World::new("lookup-paging");
    let views = two_streams(&mut world);
    let index = world.index();
    for (n, view) in views.iter().enumerate() {
        let revision = rev(1, n as u64 + 1);
        let model = &world.facts;
        let cases: Vec<(NameMatch, Vec<(String, u32)>)> = vec![
            (
                exact("Target"),
                model.definitions(view, |d| d.name == "Target"),
            ),
            (
                exact("target"),
                model.definitions(view, |d| d.name == "target"),
            ),
            (
                prefix("TAR"),
                model.definitions(view, |d| d.name.to_lowercase().starts_with("tar")),
            ),
            (prefix(""), model.definitions(view, |_| true)),
            (exact("Missing"), Vec::new()),
        ];
        for (name, expected) in &cases {
            for limit in [1, 2, 3, PAGE_LIMIT] {
                assert_eq!(
                    all_definitions(index, revision, name, &[], None, limit),
                    *expected,
                    "revision {revision:?}, {name:?}, pages of {limit}"
                );
            }
        }
        let expected = model.references(view, |r| r.name == "Target");
        assert!(!expected.is_empty());
        for limit in [1, 2, PAGE_LIMIT] {
            assert_eq!(
                all_references(index, revision, "Target", &[], limit),
                expected,
                "references, pages of {limit}"
            );
        }
    }
}

#[test]
fn an_exact_lookup_matches_the_name_exactly_and_not_a_case_variant() {
    let mut world = World::new("lookup-exact");
    let f = world.file(
        "a",
        1,
        Some(facts(
            &[
                ("Foo", SymbolKind::Function),
                ("foo", SymbolKind::Function),
                ("FOO", SymbolKind::Function),
                ("food", SymbolKind::Function),
            ],
            &[],
            0,
        )),
    );
    publish_alone(&world, &[f]);
    let index = world.index();
    for (name, wanted) in [
        ("foo", vec![1]),
        ("Foo", vec![0]),
        ("FOO", vec![2]),
        ("fo", vec![]),
    ] {
        let got: Vec<u32> = all_definitions(index, rev(1, 1), &exact(name), &[], None, 10)
            .into_iter()
            .map(|(_, i)| i)
            .collect();
        assert_eq!(got, wanted, "{name}");
    }
    let refs = all_references(index, rev(1, 1), "foo", &[], 10);
    assert!(refs.is_empty());
}

/// A hit is the fact as stored, lines included, with the names of the definitions it is
/// inside, whatever characters they hold.
#[test]
fn a_definition_hit_carries_its_lines_and_containers() {
    let mut world = World::new("lookup-containers");
    let stored = facts(
        &[
            ("Outer", SymbolKind::Type),
            ("1:x", SymbolKind::Type),
            ("ß", SymbolKind::Type),
            ("Leaf", SymbolKind::Method),
        ],
        &[],
        0,
    );
    let f = world.file("a", 1, Some(stored.clone()));
    publish_alone(&world, &[f]);
    let index = world.index();
    let hit = |name: &str| {
        let page = index
            .definitions(&cx(), rev(1, 1), &exact(name), &[], None, None, 10)
            .unwrap();
        assert_eq!(page.hits.len(), 1, "{name}");
        page.hits.into_iter().next().unwrap()
    };
    let leaf = hit("Leaf");
    assert_eq!(leaf.definition, stored.definitions[3]);
    assert_eq!(leaf.containers, ["Outer", "1:x", "ß"]);
    assert!(hit("Outer").containers.is_empty());
}

/// Publishes `files` as workspace 1's revision 1 with no base, all posted.
fn publish_alone(world: &World, files: &[FileEntry]) {
    let views = world.scratch.views();
    register(&world.scratch, 1, None);
    replace(views, 1, 1, None, files.iter().map(upsert).collect()).unwrap();
    index_all(views, IndexTarget::Overlay(WorkspaceId(1)));
}

#[test]
fn a_prefix_lookup_ignores_case_including_non_ascii_names_and_a_maximal_last_character() {
    let mut world = World::new("lookup-prefix");
    let max = char::MAX;
    let names = [
        "Ärger".to_owned(),
        "ärgerlich".to_owned(),
        "ÄRA".to_owned(),
        "arg".to_owned(),
        "Straße".to_owned(),
        format!("a{max}"),
        format!("a{max}x"),
        "b".to_owned(),
        format!("{max}{max}z"),
        "zeta".to_owned(),
        "ΣΑΣ".to_owned(),
        "ΣΑΣΑ".to_owned(),
    ];
    let defs: Vec<(&str, SymbolKind)> = names
        .iter()
        .map(|n| (n.as_str(), SymbolKind::Function))
        .collect();
    let f = world.file("a", 1, Some(facts(&defs, &[], 0)));
    publish_alone(&world, std::slice::from_ref(&f));
    let view = ViewModel::of(&[f]);
    let index = world.index();
    let probes = [
        "är".to_owned(),
        "ÄR".to_owned(),
        "STRA".to_owned(),
        format!("a{max}"),
        format!("{max}"),
        format!("{max}{max}"),
        String::new(),
        "zz".to_owned(),
        "ΣΑΣ".to_owned(),
    ];
    // Case is ignored character by character: lower-casing whole strings would make
    // `ΣΑΣ` end in a final sigma, `σας`, which is no prefix of `σασα`.
    let per_char = |text: &str| -> String { text.chars().flat_map(char::to_lowercase).collect() };
    for probe in probes {
        let fold = per_char(&probe);
        let expected = world
            .facts
            .definitions(&view, |d| per_char(&d.name).starts_with(&fold));
        let got = all_definitions(index, rev(1, 1), &prefix(&probe), &[], None, 2);
        assert_eq!(got, expected, "prefix {probe:?}");
    }
    // `a` + the maximum character is not a prefix of `b`, though `b` follows it.
    let got = all_definitions(index, rev(1, 1), &prefix(&format!("a{max}")), &[], None, 10);
    assert_eq!(got.len(), 2);
    // `ΣΑΣ` is a prefix of both `ΣΑΣ` and `ΣΑΣΑ`.
    let got = all_definitions(index, rev(1, 1), &prefix("ΣΑΣ"), &[], None, 10);
    assert_eq!(got.len(), 2);
}

#[test]
fn kinds_and_under_filter_the_definitions_found() {
    let mut world = World::new("lookup-filters");
    let views = two_streams(&mut world);
    let index = world.index();
    let view = &views[1];
    let kinds = [SymbolKind::Function, SymbolKind::Type];
    let expected = world.facts.definitions(view, |d| {
        d.name.to_lowercase().starts_with('t') && kinds.contains(&d.kind)
    });
    assert_eq!(
        all_definitions(index, rev(1, 2), &prefix("t"), &kinds, None, 1),
        expected
    );
    for dir in ["lib", "app", "li"] {
        let dir = path(dir);
        let mut expected = world.facts.definitions(view, |d| d.name == "Target");
        expected.retain(|(p, _)| p.starts_with(&format!("{dir}/")));
        assert_eq!(
            all_definitions(index, rev(1, 2), &exact("Target"), &[], Some(&dir), 1),
            expected,
            "under {dir}"
        );
    }
    let calls = world
        .facts
        .references(view, |r| r.name == "Target" && r.kind == EdgeKind::Calls);
    assert_eq!(
        all_references(index, rev(1, 2), "Target", &[EdgeKind::Calls], 1),
        calls
    );
}

#[test]
fn a_reference_hit_carries_its_enclosing_definition_and_every_hit_its_language() {
    let mut world = World::new("lookup-enclosing");
    two_streams(&mut world);
    let index = world.index();
    let page = index
        .references_to(&cx(), rev(1, 1), "Target", &[], None, 100)
        .unwrap();
    assert_eq!(page.next, None);
    let by_path = |p: &str| page.hits.iter().find(|h| h.path.as_str() == p).unwrap();
    // `lib/a` is replaced at revision 1, so its reference is gone; `app/d`'s is in the base.
    assert!(page.hits.iter().all(|h| h.path.as_str() != "lib/a"));
    let d = by_path("app/d");
    assert_eq!(d.enclosing.as_ref().unwrap().name, "Helper");
    assert_eq!(d.language, profile("x").language);
    let f = by_path("app/f");
    assert_eq!(f.reference.kind, EdgeKind::Imports);
    assert_eq!(f.enclosing.as_ref().unwrap().name, "Target");
    let defs = index
        .definitions(&cx(), rev(1, 1), &exact("Helper"), &[], None, None, 10)
        .unwrap();
    assert_eq!(defs.hits.len(), 1);
    assert_eq!(defs.hits[0].language, profile("x").language);
    assert_eq!(defs.hits[0].content, file("app/d", 4, None).content);
}

#[test]
fn an_old_retained_revision_still_answers_for_its_own_files() {
    let mut world = World::new("lookup-history");
    let views = two_streams(&mut world);
    let index = world.index();
    let expected = world.facts.definitions(&views[0], |d| d.name == "Target");
    assert_ne!(
        expected,
        world.facts.definitions(&views[1], |d| d.name == "Target")
    );
    assert_eq!(
        all_definitions(index, rev(1, 1), &exact("Target"), &[], None, 1),
        expected
    );
}

#[test]
fn definitions_named_answers_one_list_per_name_within_limit_each_and_refuses_past_the_batch_limit()
{
    let mut world = World::new("lookup-named");
    let views = two_streams(&mut world);
    let index = world.index();
    let names: Vec<String> = ["Target", "Other", "Missing", "target"]
        .map(String::from)
        .to_vec();
    let lists = index
        .definitions_named(&cx(), rev(1, 2), &names, 2)
        .unwrap();
    assert_eq!(lists.len(), 4);
    let check = |lists: &[Vec<_>], each: usize| -> Vec<usize> {
        names
            .iter()
            .zip(lists)
            .map(
                |(name, list): (&String, &Vec<crosscut_contracts::store::DefinitionHit>)| {
                    let all = world.facts.definitions(&views[1], |d| d.name == *name);
                    assert!(list.len() <= each.min(all.len()), "{name}");
                    for hit in list {
                        assert_eq!(hit.definition.name, *name);
                        assert!(all.contains(&(hit.path.to_string(), hit.index)));
                    }
                    list.len()
                },
            )
            .collect()
    };
    // `target` shares its fold with ten `Target` candidates ahead of it, which an exact
    // lookup never reads, so its one definition is found within the cap.
    assert_eq!(check(&lists, 2), [2, 0, 0, 1]);
    let wider = index
        .definitions_named(&cx(), rev(1, 2), &names, 3)
        .unwrap();
    assert_eq!(check(&wider, 3), [3, 0, 0, 1]);
    let many: Vec<String> = (0..BATCH_LIMIT + 1).map(|i| format!("n{i}")).collect();
    assert_eq!(
        index
            .definitions_named(&cx(), rev(1, 2), &many[..BATCH_LIMIT / 4], 4)
            .unwrap()
            .len(),
        BATCH_LIMIT / 4
    );
    assert_eq!(
        index.definitions_named(&cx(), rev(1, 2), &many[..BATCH_LIMIT / 4 + 1], 4),
        Err(StoreError::BatchTooLarge {
            items: BATCH_LIMIT + 4
        })
    );
    assert_eq!(
        index.definitions_named(&cx(), rev(1, 2), &many, 0),
        Err(StoreError::BatchTooLarge {
            items: BATCH_LIMIT + 1
        })
    );
}

#[test]
fn a_cursor_of_another_revision_or_list_or_a_malformed_one_is_refused() {
    let mut world = World::new("lookup-cursor");
    two_streams(&mut world);
    let index = world.index();
    let r = rev(1, 2);
    let lib = path("lib");
    let definitions = |name: &NameMatch,
                       kinds: &[SymbolKind],
                       under: Option<&WorkspacePath>,
                       after: Option<&HitCursor>| {
        index.definitions(&cx(), r, name, kinds, under, after, 1)
    };
    let refused = |outcome: Result<(), StoreError>, case: &str| {
        assert!(
            matches!(outcome, Err(StoreError::ForeignCursor(_))),
            "{case}: {outcome:?}"
        );
    };
    let exact_cursor = definitions(&exact("Target"), &[], None, None)
        .unwrap()
        .next
        .unwrap();
    let prefix_cursor = definitions(&prefix("ta"), &[], None, None)
        .unwrap()
        .next
        .unwrap();
    // The call that issued a cursor continues with it, and so does the same prefix
    // written in another case, whose fold is the same.
    assert_eq!(
        definitions(&exact("Target"), &[], None, Some(&exact_cursor))
            .unwrap()
            .hits
            .len(),
        1
    );
    definitions(&prefix("TA"), &[], None, Some(&prefix_cursor)).unwrap();
    // `Helper` sorts before `Target`'s position and has hits, which a cursor read by
    // position would skip; `Zeta` sorts after it.
    assert!(
        !definitions(&exact("Helper"), &[], None, None)
            .unwrap()
            .hits
            .is_empty()
    );
    let other_calls: Vec<(&str, Result<(), StoreError>)> = vec![
        (
            "another revision",
            index
                .definitions(
                    &cx(),
                    rev(1, 1),
                    &exact("Target"),
                    &[],
                    None,
                    Some(&exact_cursor),
                    1,
                )
                .map(drop),
        ),
        (
            "another list",
            index
                .references_to(&cx(), r, "Target", &[], Some(&exact_cursor), 1)
                .map(drop),
        ),
        (
            "another exact name sorting before",
            definitions(&exact("Helper"), &[], None, Some(&exact_cursor)).map(drop),
        ),
        (
            "another exact name sorting after",
            definitions(&exact("Zeta"), &[], None, Some(&exact_cursor)).map(drop),
        ),
        (
            "a case variant of the exact name",
            definitions(&exact("target"), &[], None, Some(&exact_cursor)).map(drop),
        ),
        (
            "another prefix",
            definitions(&prefix("t"), &[], None, Some(&prefix_cursor)).map(drop),
        ),
        (
            "an exact cursor given to a prefix",
            definitions(&prefix("target"), &[], None, Some(&exact_cursor)).map(drop),
        ),
        (
            "a prefix cursor given to an exact name",
            definitions(&exact("ta"), &[], None, Some(&prefix_cursor)).map(drop),
        ),
        (
            "other kinds",
            definitions(
                &exact("Target"),
                &[SymbolKind::Function],
                None,
                Some(&exact_cursor),
            )
            .map(drop),
        ),
        (
            "another directory",
            definitions(&exact("Target"), &[], Some(&lib), Some(&exact_cursor)).map(drop),
        ),
    ];
    for (case, outcome) in other_calls {
        refused(outcome, case);
    }
    // References, at revision 1 where `Target` has two: another name, other kinds.
    let r = rev(1, 1);
    let ref_cursor = index
        .references_to(&cx(), r, "Target", &[], None, 1)
        .unwrap()
        .next
        .unwrap();
    refused(
        index
            .references_to(&cx(), r, "Other", &[], Some(&ref_cursor), 1)
            .map(drop),
        "references of another name",
    );
    refused(
        index
            .references_to(&cx(), r, "Target", &[EdgeKind::Calls], Some(&ref_cursor), 1)
            .map(drop),
        "references of other kinds",
    );
    // Malformed: empty, garbage, truncated, a stream that does not exist, trailing bytes.
    let mut bad_stream = exact_cursor.0.clone();
    bad_stream[25] = 7;
    let mut trailing = exact_cursor.0.clone();
    trailing.push(0);
    let malformed = [
        Vec::new(),
        vec![9; 60],
        exact_cursor.0[..20].to_vec(),
        exact_cursor.0[..exact_cursor.0.len() - 1].to_vec(),
        bad_stream,
        trailing,
    ];
    for bad in malformed {
        refused(
            definitions(&exact("Target"), &[], None, Some(&HitCursor(bad))).map(drop),
            "malformed",
        );
    }
}

#[test]
fn counts_and_gaps_match_the_model_with_errors_files_without_a_profile_and_a_hidden_base_gap() {
    let mut world = World::new("lookup-coverage");
    let plain = |at: &str, n: u32| file(at, n, None);
    let ok = |_: u32| Some(facts(&[("x", SymbolKind::Function)], &[], 0));
    let broken = Some(facts(&[("x", SymbolKind::Function)], &[], 2));
    let base_files = vec![
        world.file("d/f1", 1, ok(1)),
        world.file("d/f2", 2, broken.clone()),
        plain("d/f3", 3),
        world.file("e/f4", 4, None),
        world.file("e/f5", 5, ok(5)),
    ];
    let views = world.scratch.views();
    sealed_base(views, base_key(1), &base_files);
    index_all(views, IndexTarget::Base(base_key(1)));
    register(&world.scratch, 1, None);
    let base = ViewModel::of(&base_files);
    let changes = vec![
        // An indexed file replaces the base gap e/f4.
        upsert(&world.file("e/f4", 14, ok(14))),
        upsert(&world.file("d/f1", 11, broken.clone())),
        FileChange::Remove(path("d/f2")),
        upsert(&plain("d/f6", 6)),
        upsert(&world.file("e/f7", 7, None)),
    ];
    let views = world.scratch.views();
    replace(views, 1, 1, Some(base_key(1)), changes.clone()).unwrap();
    index_all(views, IndexTarget::Overlay(WorkspaceId(1)));
    let view = base.applied(&changes);
    let index = world.index();
    assert_eq!(
        index.counts(&cx(), rev(1, 1)).unwrap(),
        world.facts.counts(&view)
    );
    for under in [None, Some(path("d")), Some(path("e"))] {
        let expected = world.facts.gaps(&view, under.as_ref());
        for limit in [1, 2, 100] {
            let mut got: Vec<GapFile> = Vec::new();
            loop {
                let after = got.last().map(|g| g.file.path.clone());
                let page = index
                    .gaps(&cx(), rev(1, 1), under.as_ref(), after.as_ref(), limit)
                    .unwrap();
                let done = page.len() < limit as usize;
                got.extend(page);
                if done {
                    break;
                }
            }
            assert_eq!(got, expected, "gaps under {under:?} in pages of {limit}");
        }
    }
    assert!(
        !world
            .facts
            .gaps(&view, None)
            .iter()
            .any(|g| g.file.path.as_str() == "e/f4")
    );
}

#[test]
fn file_facts_returns_the_views_entry_and_its_stored_facts() {
    let mut world = World::new("lookup-file-facts");
    two_streams(&mut world);
    let index = world.index();
    let (entry, facts) = index
        .file_facts(&cx(), rev(1, 2), &path("app/f"))
        .unwrap()
        .unwrap();
    assert_eq!(entry.content, file("app/f", 13, None).content);
    assert_eq!(facts.unwrap().definitions.len(), 3);
    let (_, none) = index
        .file_facts(&cx(), rev(1, 2), &path("app/e"))
        .unwrap()
        .unwrap();
    assert_eq!(none, None, "facts never stored");
    assert_eq!(
        index.file_facts(&cx(), rev(1, 2), &path("lib/b")).unwrap(),
        None
    );
    assert_eq!(
        index
            .file_facts(&cx(), rev(1, 2), &path("nowhere"))
            .unwrap(),
        None
    );
    let (old, _) = index
        .file_facts(&cx(), rev(1, 1), &path("app/f"))
        .unwrap()
        .unwrap();
    assert_eq!(old.content, file("app/f", 12, None).content);
}

#[test]
fn a_prefix_whose_candidates_kinds_all_reject_returns_empty_pages_that_end() {
    let mut world = World::new("lookup-cap");
    let names: Vec<String> = (0..PAGE_LIMIT as usize + 300)
        .map(|i| format!("p{i:05}"))
        .collect();
    let defs: Vec<(&str, SymbolKind)> = names
        .iter()
        .map(|n| (n.as_str(), SymbolKind::Function))
        .collect();
    let f = world.file("a", 1, Some(facts(&defs, &[], 0)));
    publish_alone(&world, &[f]);
    let index = world.index();
    let kinds = [SymbolKind::Type];
    let first = index
        .definitions(&cx(), rev(1, 1), &prefix("p"), &kinds, None, None, 10)
        .unwrap();
    assert!(first.hits.is_empty());
    let next = first.next.expect("the cap stopped the call before the end");
    let second = index
        .definitions(
            &cx(),
            rev(1, 1),
            &prefix("p"),
            &kinds,
            None,
            Some(&next),
            10,
        )
        .unwrap();
    assert!(second.hits.is_empty());
    assert_eq!(second.next, None);
}

#[test]
fn lookups_with_an_interrupted_context_run_nothing() {
    let mut world = World::new("lookup-interrupted");
    two_streams(&mut world);
    let index = world.index();
    for context in interrupted() {
        let refused = |outcome: Result<(), StoreError>| {
            assert!(
                matches!(outcome, Err(StoreError::Interrupted(_))),
                "{outcome:?}"
            );
        };
        let r = rev(1, 1);
        refused(
            index
                .definitions(&context, r, &exact("Target"), &[], None, None, 5)
                .map(drop),
        );
        refused(
            index
                .definitions_named(&context, r, &["Target".into()], 2)
                .map(drop),
        );
        refused(
            index
                .references_to(&context, r, "Target", &[], None, 5)
                .map(drop),
        );
        refused(index.file_facts(&context, r, &path("lib/a")).map(drop));
        refused(index.counts(&context, r).map(drop));
        refused(index.gaps(&context, r, None, None, 5).map(drop));
    }
}
