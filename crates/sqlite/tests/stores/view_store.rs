//! The [`ViewStore`] contract, case by case, with [`SymbolIndex::counts`] for file totals
//! and [`FactStore`] for the facts postings derive from.
//!
//! [`SymbolIndex::counts`]: crosscut_contracts::store::SymbolIndex::counts
//! [`FactStore`]: crosscut_contracts::store::FactStore

use crosscut_contracts::graph::{DefinitionFact, FileFacts, SymbolKind};
use crosscut_contracts::revision::{FileChange, FileEntry};
use crosscut_contracts::scope::{Timestamp, WorkspaceId};
use crosscut_contracts::source::ByteRange;
use crosscut_contracts::store::{
    BATCH_LIMIT, BaseMapState, FACT_ROW_LIMIT, GapFile, GapKind, IndexCounts, IndexTarget,
    POSTING_ROW_BATCH, PublishedRevision, StoreError, ViewStore,
};

use crate::model::{FactsModel, ViewModel, assert_view};
use crate::support::{
    START, Scratch, amend, base_key, cx, file, index_all, interrupted, path, profile, register,
    replace, rev, sealed_base,
};

pub(crate) fn upsert(f: FileEntry) -> FileChange {
    FileChange::Upsert(f)
}

pub(crate) fn remove(at: &str) -> FileChange {
    FileChange::Remove(path(at))
}

pub(crate) fn x() -> Option<crosscut_contracts::graph::ExtractionProfile> {
    Some(profile("x"))
}

/// Facts of `n` definitions, all named `name`.
pub(crate) fn defs(name: &str, n: usize) -> FileFacts {
    let range = ByteRange { start: 0, end: 4 };
    FileFacts {
        definitions: (0..n)
            .map(|_| DefinitionFact {
                name: name.into(),
                kind: SymbolKind::Function,
                name_range: range,
                body_range: range,
                name_line: 0,
                body_lines: crosscut_contracts::source::LineSpan { first: 0, last: 0 },
                container: None,
                signature: Default::default(),
            })
            .collect(),
        references: Vec::new(),
        error_ranges: Vec::new(),
    }
}

pub(crate) fn store_facts(scratch: &Scratch, records: Vec<(&FileEntry, FileFacts)>) {
    for (f, facts) in records {
        scratch
            .facts()
            .put_many(&cx(), vec![(f.fact_key().unwrap(), facts)])
            .unwrap();
    }
}

pub(crate) fn latest(views: &dyn ViewStore, workspace: u128) -> Option<PublishedRevision> {
    views.latest(&cx(), WorkspaceId(workspace)).unwrap()
}

pub(crate) fn constraint<T: std::fmt::Debug>(outcome: Result<T, StoreError>) {
    assert!(
        matches!(outcome, Err(StoreError::Constraint(_))),
        "{outcome:?}"
    );
}

fn foreign<T: std::fmt::Debug>(outcome: Result<T, StoreError>) {
    assert!(
        matches!(outcome, Err(StoreError::ForeignCursor(_))),
        "{outcome:?}"
    );
}

pub(crate) fn the_base() -> Vec<FileEntry> {
    vec![
        file("src/a/f1", 1, x()),
        file("src/a/f2", 2, x()),
        file("src/b/f3", 3, None),
        file("src/f4", 4, None),
        file("docs/r1", 5, x()),
        file("top", 6, x()),
    ]
}

#[test]
fn a_base_is_building_until_sealed_and_sealing_twice_is_fine() {
    let scratch = Scratch::new("views-base-states");
    let views = scratch.views();
    let key = base_key(1);
    assert_eq!(views.base_state(&cx(), key).unwrap(), None);
    views
        .extend_base(
            &cx(),
            key,
            &crate::support::listing(),
            the_base()[..3].to_vec(),
        )
        .unwrap();
    assert_eq!(
        views.base_state(&cx(), key).unwrap(),
        Some(BaseMapState::Building)
    );
    views
        .extend_base(
            &cx(),
            key,
            &crate::support::listing(),
            the_base()[3..].to_vec(),
        )
        .unwrap();
    views.seal_base(&cx(), key).unwrap();
    views.seal_base(&cx(), key).unwrap();
    assert_eq!(
        views.base_state(&cx(), key).unwrap(),
        Some(BaseMapState::Sealed)
    );
    constraint(views.extend_base(
        &cx(),
        key,
        &crate::support::listing(),
        vec![file("new", 9, None)],
    ));
    constraint(views.seal_base(&cx(), base_key(2)));
}

#[test]
fn extending_a_base_with_a_path_it_has_is_refused_and_the_batch_writes_nothing() {
    let scratch = Scratch::new("views-base-dup");
    let views = scratch.views();
    let key = base_key(1);
    views
        .extend_base(
            &cx(),
            key,
            &crate::support::listing(),
            vec![file("a", 1, None)],
        )
        .unwrap();
    constraint(views.extend_base(
        &cx(),
        key,
        &crate::support::listing(),
        vec![file("b", 2, None), file("a", 3, None)],
    ));
    constraint(views.extend_base(
        &cx(),
        key,
        &crate::support::listing(),
        vec![file("c", 2, None), file("c", 3, None)],
    ));
    constraint(views.extend_base(
        &cx(),
        key,
        &crate::support::listing(),
        vec![file("a", 1, x())],
    ));
    views.seal_base(&cx(), key).unwrap();
    register(&scratch, 1, None);
    replace(views, 1, 1, Some(key), Vec::new()).unwrap();
    let view = ViewModel::of(&[file("a", 1, None)]);
    assert_view(views, scratch.index(), rev(1, 1), &view, &view);
}

/// A base's key determines its entries, so a build stopped part-way is finished by running
/// it again whole: entries equal to the stored ones are accepted and counted once.
#[test]
fn extending_a_base_with_entries_equal_to_its_own_adds_only_the_new_ones() {
    let scratch = Scratch::new("views-base-again");
    let views = scratch.views();
    let key = base_key(1);
    views
        .extend_base(
            &cx(),
            key,
            &crate::support::listing(),
            the_base()[..4].to_vec(),
        )
        .unwrap();
    views
        .extend_base(&cx(), key, &crate::support::listing(), the_base())
        .unwrap();
    let mut doubled = the_base()[4..].to_vec();
    doubled.extend(the_base()[4..].to_vec());
    views
        .extend_base(&cx(), key, &crate::support::listing(), doubled)
        .unwrap();
    views.seal_base(&cx(), key).unwrap();
    register(&scratch, 1, None);
    replace(views, 1, 1, Some(key), Vec::new()).unwrap();
    let view = ViewModel::of(&the_base());
    assert_view(views, scratch.index(), rev(1, 1), &view, &view);
    assert_eq!(latest(views, 1).unwrap().files, the_base().len() as u64);
}

/// A base's own entries, building or sealed, in path order and in pages: not merged with
/// the overlay of any revision that uses it.
#[test]
fn a_base_lists_its_own_entries_in_pages_whatever_uses_it() {
    let scratch = Scratch::new("views-base-entries");
    let views = scratch.views();
    let key = base_key(1);
    assert_eq!(
        views.base_entries(&cx(), key, None, 10).unwrap(),
        Vec::new()
    );
    let mut sorted = the_base();
    sorted.sort_by(|a, b| a.path.cmp(&b.path));
    views
        .extend_base(
            &cx(),
            key,
            &crate::support::listing(),
            the_base()[..3].to_vec(),
        )
        .unwrap();
    let mut building = the_base()[..3].to_vec();
    building.sort_by(|a, b| a.path.cmp(&b.path));
    assert_eq!(views.base_entries(&cx(), key, None, 10).unwrap(), building);
    views
        .extend_base(
            &cx(),
            key,
            &crate::support::listing(),
            the_base()[3..].to_vec(),
        )
        .unwrap();
    views.seal_base(&cx(), key).unwrap();
    register(&scratch, 1, None);
    replace(
        views,
        1,
        1,
        Some(key),
        vec![remove("top"), upsert(file("src/a/f1", 9, x()))],
    )
    .unwrap();
    let mut pages = Vec::new();
    let mut after = None;
    loop {
        let page = views.base_entries(&cx(), key, after.as_ref(), 4).unwrap();
        let Some(last) = page.last() else { break };
        after = Some(last.path.clone());
        pages.extend(page);
    }
    assert_eq!(pages, sorted);
    assert_eq!(
        views.base_entries(&cx(), base_key(2), None, 10).unwrap(),
        Vec::new()
    );
}

#[test]
fn extend_base_of_exactly_the_batch_limit_is_stored_and_one_more_entry_is_refused() {
    let scratch = Scratch::new("views-base-batch");
    let views = scratch.views();
    let files = |n: usize, tag: &str| -> Vec<FileEntry> {
        (0..n)
            .map(|i| file(&format!("{tag}/{i:05}"), u32::try_from(i).unwrap(), None))
            .collect()
    };
    assert_eq!(
        views.extend_base(
            &cx(),
            base_key(2),
            &crate::support::listing(),
            files(BATCH_LIMIT + 1, "b")
        ),
        Err(StoreError::BatchTooLarge {
            items: BATCH_LIMIT + 1
        })
    );
    assert_eq!(views.base_state(&cx(), base_key(2)).unwrap(), None);
    sealed_base(views, base_key(1), &files(BATCH_LIMIT, "a"));
    register(&scratch, 1, None);
    replace(views, 1, 1, Some(base_key(1)), Vec::new()).unwrap();
    assert_eq!(latest(views, 1).unwrap().files, BATCH_LIMIT as u64);
}

/// Scenario: a base plus an overlay over several revisions, every retained revision read
/// back whole after each publication.
#[test]
fn every_retained_revision_reads_exactly_its_own_files_through_every_read() {
    let scratch = Scratch::new("views-history");
    let (views, index) = (scratch.views(), scratch.index());
    let base = ViewModel::of(&the_base());
    sealed_base(views, base_key(1), &the_base());
    register(&scratch, 1, None);

    let steps: Vec<Vec<FileChange>> = vec![
        // 1: the base alone.
        Vec::new(),
        // 2: add, replace, remove.
        vec![
            upsert(file("src/a/new", 10, x())),
            upsert(file("src/a/f1", 11, x())),
            remove("src/b/f3"),
        ],
        // 3: revert a file to the base's bytes, remove the added file.
        vec![upsert(file("src/a/f1", 1, x())), remove("src/a/new")],
        // 4: re-add the removed base file as it was, and the added file with new bytes.
        vec![
            upsert(file("src/b/f3", 3, None)),
            upsert(file("src/a/new", 12, x())),
        ],
        // 5: an upsert equal to the base, a removal of a path nobody has, and a file that
        // differs from the base only by its profile.
        vec![
            upsert(file("top", 6, x())),
            remove("ghost"),
            upsert(file("src/f4", 4, x())),
        ],
        // 6: a removal and an add in a new directory.
        vec![remove("docs/r1"), upsert(file("docs/deep/r2", 13, None))],
    ];
    let mut models: Vec<ViewModel> = Vec::new();
    for (n, changes) in steps.iter().enumerate() {
        let sequence = n as u64 + 1;
        let model = match models.last() {
            Some(previous) => previous.applied(changes),
            None => base.applied(changes),
        };
        if sequence == 1 {
            replace(views, 1, 1, Some(base_key(1)), changes.clone()).unwrap();
        } else {
            amend(views, 1, sequence - 1, sequence, changes.clone()).unwrap();
        }
        let published = latest(views, 1).unwrap();
        assert_eq!(published.revision, rev(1, sequence));
        assert_eq!(published.base, Some(base_key(1)));
        assert_eq!(published.files, model.0.len() as u64, "files at {sequence}");
        assert_eq!(
            published.overlay_len as usize,
            model.overlay_on(&base).len(),
            "overlay at {sequence}"
        );
        models.push(model);
        for (m, model) in models.iter().enumerate() {
            assert_view(views, index, rev(1, m as u64 + 1), model, &base);
        }
    }
    // Revisions 3 and 5 are minimal: the revert and the equal upsert left no entry.
    assert_eq!(
        views.overlay(&cx(), rev(1, 3), None, 100).unwrap(),
        vec![remove("src/b/f3")]
    );
}

#[test]
fn a_replace_onto_another_base_keeps_only_the_differences_from_it_and_old_revisions_stay() {
    let scratch = Scratch::new("views-rebase");
    let (views, index) = (scratch.views(), scratch.index());
    let first = ViewModel::of(&the_base());
    sealed_base(views, base_key(1), &the_base());
    register(&scratch, 1, None);
    let changes = vec![
        upsert(file("src/a/f1", 11, x())),
        upsert(file("src/z", 20, None)),
        remove("top"),
    ];
    replace(views, 1, 1, Some(base_key(1)), changes.clone()).unwrap();
    let wanted = first.applied(&changes);

    // A second base that already has two of the three changes, and one file more.
    let mut second = first.applied(&changes[..2]);
    second.apply(&[upsert(file("extra", 30, None))]);
    let second_files: Vec<FileEntry> = second.0.values().cloned().collect();
    sealed_base(views, base_key(2), &second_files);
    let overlay = wanted.overlay_on(&second);
    assert_eq!(overlay, vec![remove("extra"), remove("top")]);
    replace(views, 1, 2, Some(base_key(2)), overlay).unwrap();
    assert_eq!(latest(views, 1).unwrap().overlay_len, 2);
    assert_view(views, index, rev(1, 2), &wanted, &second);
    assert_view(views, index, rev(1, 1), &wanted, &first);
}

/// A revision names its base with the tree and conversion hash the base was created with,
/// each revision its own; a revision with no base names none, one not stored is refused, and
/// a base refuses entries offered under another origin.
#[test]
fn each_revision_names_its_base_with_the_origin_it_was_built_from() {
    use crosscut_contracts::revision::{SnapshotBase, TreeId};
    use crosscut_contracts::store::BaseOrigin;
    let scratch = Scratch::new("views-base-origin");
    let views = scratch.views();
    register(&scratch, 1, None);
    let tree = BaseOrigin {
        tree: Some(TreeId("4b825dc642cb6eb9a060e54bf8d69288fbee4904".into())),
        conversion: [7; 32],
    };
    views
        .extend_base(&cx(), base_key(1), &tree, the_base())
        .unwrap();
    views.seal_base(&cx(), base_key(1)).unwrap();
    crate::support::sealed_base(views, base_key(2), &the_base()[..2]);
    replace(views, 1, 1, Some(base_key(1)), vec![remove("top")]).unwrap();
    replace(views, 1, 2, Some(base_key(2)), Vec::new()).unwrap();
    replace(views, 1, 3, None, vec![upsert(file("a", 1, None))]).unwrap();

    assert_eq!(
        views.revision_base(&cx(), rev(1, 1)).unwrap(),
        Some(SnapshotBase {
            map: base_key(1),
            tree: tree.tree.clone(),
            conversion: [7; 32],
        })
    );
    assert_eq!(
        views.revision_base(&cx(), rev(1, 2)).unwrap(),
        Some(SnapshotBase {
            map: base_key(2),
            tree: None,
            conversion: [0; 32],
        }),
        "a listing base names no tree"
    );
    assert_eq!(views.revision_base(&cx(), rev(1, 3)).unwrap(), None);
    constraint(views.revision_base(&cx(), rev(1, 4)));

    // A base still building keeps the origin it was created with.
    views
        .extend_base(&cx(), base_key(3), &tree, the_base()[..1].to_vec())
        .unwrap();
    let other = BaseOrigin {
        conversion: [8; 32],
        ..tree.clone()
    };
    constraint(views.extend_base(&cx(), base_key(3), &other, the_base()[1..2].to_vec()));
    views
        .extend_base(&cx(), base_key(3), &tree, the_base()[1..2].to_vec())
        .unwrap();
}

#[test]
fn a_view_without_a_base_is_its_overlay() {
    let scratch = Scratch::new("views-no-base");
    let (views, index) = (scratch.views(), scratch.index());
    register(&scratch, 1, None);
    let none = ViewModel::default();
    let start = vec![
        upsert(file("a/1", 1, x())),
        upsert(file("b", 2, None)),
        remove("c"),
    ];
    replace(views, 1, 5, None, start.clone()).unwrap();
    let first = none.applied(&start);
    assert_eq!(latest(views, 1).unwrap().overlay_len, 2);
    let next = vec![remove("a/1"), upsert(file("a/2", 3, None))];
    amend(views, 1, 5, 9, next.clone()).unwrap();
    let second = first.applied(&next);
    assert_view(views, index, rev(1, 5), &first, &none);
    assert_view(views, index, rev(1, 9), &second, &none);
    assert_eq!(latest(views, 1).unwrap().base, None);
}

#[test]
fn publish_refuses_an_unregistered_or_retired_workspace() {
    let scratch = Scratch::new("views-publish-who");
    let views = scratch.views();
    constraint(replace(views, 1, 1, None, Vec::new()));
    register(&scratch, 2, Some(START));
    constraint(replace(views, 2, 1, None, Vec::new()));
    assert_eq!(latest(views, 1), None);
    assert_eq!(latest(views, 2), None);
}

#[test]
fn a_sequence_must_rise_and_one_that_cannot_be_stored_is_unrepresentable() {
    let scratch = Scratch::new("views-sequences");
    let views = scratch.views();
    register(&scratch, 1, None);
    replace(views, 1, 10, None, Vec::new()).unwrap();
    constraint(replace(views, 1, 10, None, Vec::new()));
    constraint(replace(views, 1, 9, None, Vec::new()));
    constraint(amend(views, 1, 10, 10, Vec::new()));
    let top = i64::MAX.cast_unsigned();
    for refused in [top, u64::MAX] {
        assert!(matches!(
            replace(views, 1, refused, None, Vec::new()),
            Err(StoreError::Unrepresentable(_))
        ));
    }
    replace(views, 1, top - 1, None, Vec::new()).unwrap();
    assert_eq!(latest(views, 1).unwrap().revision, rev(1, top - 1));
}

#[test]
fn an_amendment_must_start_from_the_latest_revision() {
    let scratch = Scratch::new("views-amend-from");
    let views = scratch.views();
    register(&scratch, 1, None);
    constraint(amend(views, 1, 0, 1, Vec::new()));
    replace(views, 1, 1, None, Vec::new()).unwrap();
    amend(views, 1, 1, 2, Vec::new()).unwrap();
    constraint(amend(views, 1, 1, 3, Vec::new()));
    amend(views, 1, 2, 3, Vec::new()).unwrap();
}

#[test]
fn a_base_that_is_not_sealed_or_not_stored_cannot_be_published_against() {
    let scratch = Scratch::new("views-publish-base");
    let views = scratch.views();
    register(&scratch, 1, None);
    constraint(replace(views, 1, 1, Some(base_key(1)), Vec::new()));
    views
        .extend_base(&cx(), base_key(1), &crate::support::listing(), the_base())
        .unwrap();
    constraint(replace(views, 1, 1, Some(base_key(1)), Vec::new()));
    views.seal_base(&cx(), base_key(1)).unwrap();
    replace(views, 1, 1, Some(base_key(1)), Vec::new()).unwrap();
}

#[test]
fn a_publication_of_exactly_the_batch_limit_of_changes_is_stored_and_one_more_is_refused() {
    let scratch = Scratch::new("views-publish-batch");
    let views = scratch.views();
    register(&scratch, 1, None);
    let changes = |n: usize| -> Vec<FileChange> {
        (0..n)
            .map(|i| upsert(file(&format!("f/{i:05}"), u32::try_from(i).unwrap(), None)))
            .collect()
    };
    assert_eq!(
        replace(views, 1, 1, None, changes(BATCH_LIMIT + 1)),
        Err(StoreError::BatchTooLarge {
            items: BATCH_LIMIT + 1
        })
    );
    assert_eq!(latest(views, 1), None);
    replace(views, 1, 1, None, changes(BATCH_LIMIT)).unwrap();
    assert_eq!(latest(views, 1).unwrap().overlay_len as usize, BATCH_LIMIT);
}

#[test]
fn the_same_path_twice_in_one_publication_is_refused() {
    let scratch = Scratch::new("views-publish-dup");
    let views = scratch.views();
    register(&scratch, 1, None);
    constraint(replace(
        views,
        1,
        1,
        None,
        vec![upsert(file("a", 1, None)), upsert(file("a", 2, None))],
    ));
    constraint(replace(
        views,
        1,
        1,
        None,
        vec![upsert(file("a", 1, None)), remove("a")],
    ));
    assert_eq!(latest(views, 1), None);
}

#[test]
fn an_overlay_past_the_batch_limit_is_refused_with_its_size_writes_nothing_and_a_revert_shrinks_it()
{
    let scratch = Scratch::new("views-overlay-bound");
    let (views, index) = (scratch.views(), scratch.index());
    let base_files: Vec<FileEntry> = (0..BATCH_LIMIT + 10)
        .map(|i| file(&format!("f/{i:05}"), u32::try_from(i).unwrap(), None))
        .collect();
    sealed_base(views, base_key(1), &base_files);
    register(&scratch, 1, None);
    let changed = |i: usize| upsert(file(&format!("f/{i:05}"), 100_000 + i as u32, None));
    replace(
        views,
        1,
        1,
        Some(base_key(1)),
        (0..BATCH_LIMIT).map(changed).collect(),
    )
    .unwrap();
    assert_eq!(latest(views, 1).unwrap().overlay_len as usize, BATCH_LIMIT);

    let before = views.overlay(&cx(), rev(1, 1), None, 1024).unwrap();
    assert_eq!(
        amend(views, 1, 1, 2, vec![changed(BATCH_LIMIT)]),
        Err(StoreError::BatchTooLarge {
            items: BATCH_LIMIT + 1
        })
    );
    assert_eq!(latest(views, 1).unwrap().revision, rev(1, 1));
    assert_eq!(views.overlay(&cx(), rev(1, 1), None, 1024).unwrap(), before);

    // Reverting one file to the base's bytes shrinks the overlay; then one more fits.
    let revert = upsert(base_files[0].clone());
    amend(views, 1, 1, 2, vec![revert]).unwrap();
    assert_eq!(
        latest(views, 1).unwrap().overlay_len as usize,
        BATCH_LIMIT - 1
    );
    amend(views, 1, 2, 3, vec![changed(BATCH_LIMIT)]).unwrap();
    assert_eq!(latest(views, 1).unwrap().overlay_len as usize, BATCH_LIMIT);
    assert_eq!(
        index.counts(&cx(), rev(1, 3)).unwrap().files,
        base_files.len() as u64
    );
}

#[test]
fn a_publication_that_fails_part_way_writes_nothing() {
    let scratch = Scratch::new("views-publish-fault");
    let views = scratch.views();
    register(&scratch, 1, None);
    scratch
        .raw()
        .execute_batch(
            "CREATE TRIGGER fail_revision BEFORE INSERT ON revisions WHEN NEW.sequence = 2 \
             BEGIN SELECT RAISE(ABORT, 'injected'); END;",
        )
        .unwrap();
    replace(views, 1, 1, None, vec![upsert(file("a", 1, None))]).unwrap();
    constraint(amend(
        views,
        1,
        1,
        2,
        vec![remove("a"), upsert(file("b", 2, None))],
    ));
    assert_eq!(latest(views, 1).unwrap().revision, rev(1, 1));
    // The entries the failed publication closed and added were rolled back with it.
    let rows: i64 = scratch
        .raw()
        .query_row(
            "SELECT count(*) FROM entries WHERE removed_seq = 9223372036854775807",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(rows, 1);
    amend(views, 1, 1, 3, vec![upsert(file("b", 2, None))]).unwrap();
}

#[test]
fn reads_of_a_revision_that_is_not_stored_are_refused_as_constraints() {
    let scratch = Scratch::new("views-unknown-revision");
    let views = scratch.views();
    register(&scratch, 1, None);
    constraint(views.entry(&cx(), rev(1, 1), &path("a")));
    replace(views, 1, 1, None, Vec::new()).unwrap();
    constraint(views.entry(&cx(), rev(1, 2), &path("a")));
    constraint(views.entries(&cx(), rev(1, 2), None, None, 10));
    constraint(views.overlay(&cx(), rev(1, 2), None, 10));
    constraint(views.entries(&cx(), rev(2, 1), None, None, 10));
    assert!(matches!(
        views.entry(&cx(), rev(1, u64::MAX), &path("a")),
        Err(StoreError::Unrepresentable(_))
    ));
}

#[test]
fn calls_with_an_interrupted_context_run_nothing() {
    let scratch = Scratch::new("views-interrupted");
    let views = scratch.views();
    register(&scratch, 1, None);
    replace(views, 1, 1, None, vec![upsert(file("a", 1, x()))]).unwrap();
    for context in interrupted() {
        let refused = |outcome: Result<(), StoreError>| {
            assert!(
                matches!(outcome, Err(StoreError::Interrupted(_))),
                "{outcome:?}"
            );
        };
        refused(views.base_state(&context, base_key(1)).map(drop));
        refused(views.extend_base(
            &context,
            base_key(1),
            &crate::support::listing(),
            vec![file("b", 2, None)],
        ));
        refused(views.seal_base(&context, base_key(1)));
        refused(views.publish(
            &context,
            crosscut_contracts::store::Publication {
                revision: rev(1, 2),
                overlay: crosscut_contracts::store::Overlay::Amend {
                    from: 1,
                    changes: vec![remove("a")],
                },
            },
        ));
        refused(views.latest(&context, WorkspaceId(1)).map(drop));
        refused(views.entry(&context, rev(1, 1), &path("a")).map(drop));
        refused(views.entries(&context, rev(1, 1), None, None, 5).map(drop));
        refused(views.overlay(&context, rev(1, 1), None, 5).map(drop));
        refused(
            views
                .index_names(&context, IndexTarget::Overlay(WorkspaceId(1)), None)
                .map(drop),
        );
        refused(
            views
                .collect_revisions(&context, WorkspaceId(1), &[], 5)
                .map(drop),
        );
        refused(
            views
                .forget_workspace(&context, WorkspaceId(1), 5)
                .map(drop),
        );
        refused(
            views
                .collect_bases(&context, Timestamp(u64::MAX >> 2), 5)
                .map(drop),
        );
    }
    assert_eq!(views.base_state(&cx(), base_key(1)).unwrap(), None);
    assert_eq!(latest(views, 1).unwrap().revision, rev(1, 1));
}

// ---------------------------------------------------------------------------------------
// Postings
// ---------------------------------------------------------------------------------------

fn counts(scratch: &Scratch, sequence: u64) -> IndexCounts {
    scratch.index().counts(&cx(), rev(1, sequence)).unwrap()
}

#[test]
fn names_are_posted_whether_facts_or_entries_were_stored_first_and_a_late_fact_joins_a_later_pass()
{
    let scratch = Scratch::new("views-post-order");
    let views = scratch.views();
    let early = file("early", 1, x());
    let late = file("late", 2, x());
    let never = file("never", 3, x());
    let plain = file("plain", 4, None);
    store_facts(&scratch, vec![(&early, defs("e", 2))]);
    let files = [early.clone(), late.clone(), never.clone(), plain.clone()];
    sealed_base(views, base_key(1), &files);
    register(&scratch, 1, None);
    replace(views, 1, 1, Some(base_key(1)), Vec::new()).unwrap();
    let target = IndexTarget::Base(base_key(1));
    assert_eq!(counts(&scratch, 1).indexed, 0);

    // Facts first: posted by the first pass. Facts not stored: passed over.
    assert_eq!(index_all(views, target), 1);
    assert_eq!(counts(&scratch, 1).indexed, 1);
    assert_eq!(
        index_all(views, target),
        0,
        "a second pass finds nothing new"
    );
    // Entries first, facts later: the next pass picks them up.
    store_facts(&scratch, vec![(&late, defs("l", 1))]);
    assert_eq!(index_all(views, target), 1);
    let mut model = FactsModel::default();
    model.0.insert(early.fact_key().unwrap(), defs("e", 2));
    model.0.insert(late.fact_key().unwrap(), defs("l", 1));
    let view = ViewModel::of(&files);
    assert_eq!(counts(&scratch, 1), model.counts(&view));
    let gaps = scratch
        .index()
        .gaps(&cx(), rev(1, 1), None, None, 100)
        .unwrap();
    // A file no rules apply to has no symbols to miss: not a gap.
    assert_eq!(
        gaps,
        vec![GapFile {
            file: never,
            kind: GapKind::NotIndexed
        }]
    );
}

#[test]
fn the_row_limit_splits_a_pass_across_calls_posting_whole_files_only() {
    let scratch = Scratch::new("views-post-split");
    let views = scratch.views();
    let third = POSTING_ROW_BATCH / 3 + 1;
    let files: Vec<FileEntry> = (0..3).map(|n| file(&format!("f{n}"), n, x())).collect();
    store_facts(
        &scratch,
        files.iter().map(|f| (f, defs("big", third))).collect(),
    );
    sealed_base(views, base_key(1), &files);
    register(&scratch, 1, None);
    replace(views, 1, 1, Some(base_key(1)), Vec::new()).unwrap();
    let target = IndexTarget::Base(base_key(1));
    let first = views.index_names(&cx(), target, None).unwrap();
    assert_eq!(
        first.posted, 2,
        "two whole files fit, the third would pass the batch"
    );
    assert!(first.next.is_some());
    assert_eq!(counts(&scratch, 1).indexed, 2);
    let second = views.index_names(&cx(), target, first.next).unwrap();
    assert_eq!((second.posted, second.next), (1, None));
    assert_eq!(counts(&scratch, 1).indexed, 3);
}

#[test]
fn a_file_of_exactly_the_row_limit_is_posted_alone() {
    let scratch = Scratch::new("views-post-alone");
    let views = scratch.views();
    let files: Vec<FileEntry> = (0..3).map(|n| file(&format!("f{n}"), n, x())).collect();
    store_facts(
        &scratch,
        vec![
            (&files[0], defs("small", 10)),
            (&files[1], defs("huge", FACT_ROW_LIMIT)),
            (&files[2], defs("small", 10)),
        ],
    );
    sealed_base(views, base_key(1), &files);
    let target = IndexTarget::Base(base_key(1));
    let mut after = None;
    let mut posted = Vec::new();
    loop {
        let progress = views.index_names(&cx(), target, after).unwrap();
        posted.push(progress.posted);
        after = progress.next;
        if after.is_none() {
            break;
        }
    }
    assert_eq!(posted, [1, 1, 1]);
}

#[test]
fn index_names_refuses_an_unknown_base_and_does_nothing_for_a_workspace_without_an_overlay() {
    let scratch = Scratch::new("views-post-targets");
    let views = scratch.views();
    constraint(views.index_names(&cx(), IndexTarget::Base(base_key(9)), None));
    let none = views
        .index_names(&cx(), IndexTarget::Overlay(WorkspaceId(4)), None)
        .unwrap();
    assert_eq!((none.posted, none.next), (0, None));
}

#[test]
fn a_superseded_overlay_file_leaves_the_unposted_list() {
    let scratch = Scratch::new("views-post-superseded");
    let views = scratch.views();
    register(&scratch, 1, None);
    let first = file("a", 1, x());
    let second = file("a", 2, x());
    store_facts(
        &scratch,
        vec![(&first, defs("one", 1)), (&second, defs("two", 1))],
    );
    replace(views, 1, 1, None, vec![upsert(first)]).unwrap();
    amend(views, 1, 1, 2, vec![upsert(second)]).unwrap();
    // Only the current version is posted; revision 1's file stays a gap.
    assert_eq!(index_all(views, IndexTarget::Overlay(WorkspaceId(1))), 1);
    assert_eq!(counts(&scratch, 2).indexed, 1);
    assert_eq!(counts(&scratch, 1).indexed, 0);
}

#[test]
fn an_index_cursor_is_refused_with_any_target_but_the_one_that_issued_it() {
    let scratch = Scratch::new("views-post-cursor-scope");
    let views = scratch.views();
    // Two files of more than half the batch each, so a pass over either map stops after
    // one file and hands back a cursor.
    let half = POSTING_ROW_BATCH / 2 + 1;
    let big = |at: &str, n: u32| {
        let f = file(at, n, x());
        store_facts(&scratch, vec![(&f, defs("big", half))]);
        f
    };
    let base_one = [big("a", 1), big("b", 2)];
    sealed_base(views, base_key(1), &base_one);
    let base_two = [big("c", 3)];
    sealed_base(views, base_key(2), &base_two);
    register(&scratch, 1, None);
    replace(
        views,
        1,
        1,
        None,
        vec![upsert(big("d", 4)), upsert(big("e", 5))],
    )
    .unwrap();

    let first = views
        .index_names(&cx(), IndexTarget::Base(base_key(1)), None)
        .unwrap();
    assert_eq!(first.posted, 1);
    let base_cursor = first.next.expect("the batch stopped the pass");
    let overlay = IndexTarget::Overlay(WorkspaceId(1));
    let overlay_cursor = views
        .index_names(&cx(), overlay, None)
        .unwrap()
        .next
        .expect("the batch stopped the pass");
    // Base 1's cursor given to base 2 would skip its one file and report the pass done.
    foreign(views.index_names(&cx(), IndexTarget::Base(base_key(2)), Some(base_cursor)));
    foreign(views.index_names(&cx(), IndexTarget::Base(base_key(1)), Some(overlay_cursor)));
    foreign(views.index_names(&cx(), overlay, Some(base_cursor)));
    // A workspace with no overlay issues no cursor, so any cursor is another target's.
    foreign(views.index_names(
        &cx(),
        IndexTarget::Overlay(WorkspaceId(9)),
        Some(base_cursor),
    ));
    // Nothing was posted by the refused calls; each pass continues with its own cursor.
    assert_eq!(index_all(views, IndexTarget::Base(base_key(2))), 1);
    let rest = views
        .index_names(&cx(), IndexTarget::Base(base_key(1)), Some(base_cursor))
        .unwrap();
    assert_eq!((rest.posted, rest.next), (1, None));
    let rest = views
        .index_names(&cx(), overlay, Some(overlay_cursor))
        .unwrap();
    assert_eq!((rest.posted, rest.next), (1, None));
}
