//! The [`FactStore`] contract, case by case.

use std::time::Instant;

use crosscut_contracts::graph::{
    DefinitionFact, EdgeKind, FactKey, FileFacts, Reach, ReferenceFact, SymbolKind,
};
use crosscut_contracts::plugin::LanguageId;
use crosscut_contracts::revision::{FileChange, FileEntry};
use crosscut_contracts::scope::{Timestamp, WorkspaceId};
use crosscut_contracts::source::ByteRange;
use crosscut_contracts::store::{
    BATCH_LIMIT, FACT_ROW_LIMIT, FactStore, PAGE_LIMIT, StoreError, Sweep, SweepCursor,
};

use crate::support::{
    START, Scratch, amend, base_key, content, cx, file, interrupted, path, profile, register,
    replace, sealed_base,
};

fn key(n: u32, dialect: &str) -> FactKey {
    FactKey {
        content: content(n),
        profile: profile(dialect),
    }
}

fn range(start: u32, end: u32) -> ByteRange {
    ByteRange { start, end }
}

/// Facts with `definitions` definitions and `references` references, named after `tag`.
fn facts(tag: &str, definitions: usize, references: usize) -> FileFacts {
    FileFacts {
        definitions: (0..definitions)
            .map(|n| DefinitionFact {
                name: format!("{tag}_def{n}"),
                kind: if n % 2 == 0 {
                    SymbolKind::Function
                } else {
                    SymbolKind::Other("macro rule".into())
                },
                name_range: range(10, 14),
                body_range: range(0, 90),
                name_line: 1,
                body_lines: crosscut_contracts::source::LineSpan { first: 0, last: 6 },
                container: n.checked_sub(1).map(|p| u32::try_from(p).unwrap()),
                signature: Default::default(),
            })
            .collect(),
        references: (0..references)
            .map(|n| ReferenceFact {
                name: format!("{tag}_ref{n}"),
                kind: EdgeKind::Calls,
                range: range(20, 25),
                line: 2,
                enclosing: (definitions > 0).then_some(0),
                reach: Reach::Any,
                site: Default::default(),
            })
            .collect(),
        error_ranges: Vec::new(),
    }
}

fn put(store: &dyn FactStore, records: Vec<(FactKey, FileFacts)>) -> Result<(), StoreError> {
    store.put_many(&cx(), records)
}

fn present(store: &dyn FactStore, keys: &[FactKey]) -> Vec<bool> {
    store.present(&cx(), keys).unwrap()
}

fn sweep(store: &dyn FactStore, before: u64, after: Option<SweepCursor>, limit: u32) -> Sweep {
    store
        .collect_unreferenced(&cx(), Timestamp(before), after, limit)
        .unwrap()
}

/// Sweeps from the start until the end, returning the steps taken.
fn sweep_all(store: &dyn FactStore, before: u64, limit: u32) -> Vec<Sweep> {
    let mut steps = vec![sweep(store, before, None, limit)];
    while let Some(next) = steps.last().unwrap().next {
        steps.push(sweep(store, before, Some(next), limit));
        assert!(steps.len() < 10_000, "the sweep does not end");
    }
    steps
}

#[test]
fn present_and_get_many_answer_one_result_per_key_in_key_order() {
    let scratch = Scratch::new("facts-order");
    let store = scratch.facts();
    let (a, b) = (facts("a", 2, 1), facts("b", 0, 3));
    put(
        store,
        vec![(key(2, "x"), b.clone()), (key(1, "x"), a.clone())],
    )
    .unwrap();
    // Missing keys, a repeated key, and keys out of storage order.
    let keys = [
        key(1, "x"),
        key(9, "x"),
        key(2, "x"),
        key(1, "x"),
        key(3, "never-stored"),
    ];
    assert_eq!(present(store, &keys), [true, false, true, true, false]);
    let got = store.get_many(&cx(), &keys).unwrap();
    let got: Vec<Option<FileFacts>> = got.into_iter().map(|f| f.map(|f| (*f).clone())).collect();
    assert_eq!(got, [Some(a.clone()), None, Some(b), Some(a), None]);
    assert_eq!(present(store, &[]), Vec::<bool>::new());
    assert!(store.get_many(&cx(), &[]).unwrap().is_empty());
}

#[test]
fn the_same_content_under_another_profile_is_another_record() {
    let scratch = Scratch::new("facts-profiles");
    let store = scratch.facts();
    put(store, vec![(key(1, "x"), facts("x", 1, 0))]).unwrap();
    // Every field of the profile is part of the key.
    let mut variants = Vec::new();
    for change in 0..5 {
        let mut k = key(1, "x");
        match change {
            0 => k.profile.language = LanguageId("lang-b".into()),
            1 => k.profile.dialect = "y".into(),
            2 => k.profile.grammar_version = "2.1".into(),
            3 => k.profile.rules_version += 1,
            _ => k.profile.extractor_version += 1,
        }
        variants.push(k);
    }
    assert_eq!(present(store, &variants), [false; 5]);
    put(store, vec![(variants[1].clone(), facts("y", 0, 2))]).unwrap();
    let got = store
        .get_many(&cx(), &[key(1, "x"), variants[1].clone()])
        .unwrap();
    assert_eq!(*got[0].clone().unwrap(), facts("x", 1, 0));
    assert_eq!(*got[1].clone().unwrap(), facts("y", 0, 2));
}

#[test]
fn key_lists_of_exactly_the_page_limit_are_answered_and_one_more_is_refused() {
    let scratch = Scratch::new("facts-page");
    let store = scratch.facts();
    put(store, vec![(key(0, "x"), facts("z", 1, 1))]).unwrap();
    let limit = PAGE_LIMIT as usize;
    let keys: Vec<FactKey> = (0..u32::try_from(limit + 1).unwrap())
        .map(|n| key(n, "x"))
        .collect();
    let answered = present(store, &keys[..limit]);
    assert_eq!(answered.len(), limit);
    assert!(answered[0] && answered[1..].iter().all(|p| !p));
    assert_eq!(store.get_many(&cx(), &keys[..limit]).unwrap().len(), limit);
    let refused = StoreError::BatchTooLarge { items: limit + 1 };
    assert_eq!(store.present(&cx(), &keys), Err(refused.clone()));
    assert_eq!(store.get_many(&cx(), &keys), Err(refused));
}

#[test]
fn put_many_leaves_a_record_that_already_exists_untouched() {
    let scratch = Scratch::new("facts-existing");
    let store = scratch.facts();
    put(store, vec![(key(1, "x"), facts("first", 1, 0))]).unwrap();
    scratch.set_time(START + 100);
    // Different facts under an equal key, and a repeat within one batch: neither replaces
    // the stored record.
    put(
        store,
        vec![
            (key(1, "x"), facts("second", 2, 2)),
            (key(2, "x"), facts("new", 1, 0)),
            (key(2, "x"), facts("new-again", 3, 0)),
        ],
    )
    .unwrap();
    let got = store.get_many(&cx(), &[key(1, "x"), key(2, "x")]).unwrap();
    assert_eq!(*got[0].clone().unwrap(), facts("first", 1, 0));
    assert_eq!(*got[1].clone().unwrap(), facts("new", 1, 0));
    // Its stored time was not refreshed either: a cutoff after the first write and before
    // the second collects it, and keeps the record first stored at the second time.
    assert_eq!(sweep(store, START + 50, None, 10).deleted, 1);
    assert_eq!(present(store, &[key(1, "x"), key(2, "x")]), [false, true]);
}

#[test]
fn put_many_of_exactly_the_batch_limit_is_stored_and_one_more_record_is_refused_with_nothing_written()
 {
    let scratch = Scratch::new("facts-batch");
    let store = scratch.facts();
    let batch = |from: u32, n: usize| -> Vec<(FactKey, FileFacts)> {
        (from..from + u32::try_from(n).unwrap())
            .map(|i| (key(i, "x"), FileFacts::default()))
            .collect()
    };
    put(store, batch(0, BATCH_LIMIT)).unwrap();
    let keys: Vec<FactKey> = batch(0, BATCH_LIMIT).into_iter().map(|(k, _)| k).collect();
    assert!(present(store, &keys).iter().all(|p| *p));

    let refused = put(store, batch(10_000, BATCH_LIMIT + 1));
    assert_eq!(
        refused,
        Err(StoreError::BatchTooLarge {
            items: BATCH_LIMIT + 1
        })
    );
    let keys: Vec<FactKey> = batch(10_000, BATCH_LIMIT)
        .into_iter()
        .map(|(k, _)| k)
        .collect();
    assert!(present(store, &keys).iter().all(|p| !p));
}

#[test]
fn put_many_of_exactly_the_row_limit_in_total_is_stored_and_one_more_row_is_refused_with_nothing_written()
 {
    let scratch = Scratch::new("facts-rows");
    let store = scratch.facts();
    let third = FACT_ROW_LIMIT / 3;
    // Three records whose definitions and references together are exactly the limit.
    let at_limit = vec![
        (key(1, "x"), facts("a", third, 0)),
        (key(2, "x"), facts("b", 0, third)),
        (key(3, "x"), facts("c", 1, FACT_ROW_LIMIT - 2 * third - 1)),
    ];
    put(store, at_limit).unwrap();
    assert_eq!(
        present(store, &[key(1, "x"), key(2, "x"), key(3, "x")]),
        [true; 3]
    );

    let over = vec![
        (key(4, "x"), facts("d", third, 0)),
        (key(5, "x"), facts("e", 0, third)),
        (key(6, "x"), facts("f", 1, FACT_ROW_LIMIT - 2 * third)),
    ];
    assert_eq!(
        put(store, over),
        Err(StoreError::BatchTooLarge {
            items: FACT_ROW_LIMIT + 1
        })
    );
    assert_eq!(
        present(store, &[key(4, "x"), key(5, "x"), key(6, "x")]),
        [false; 3]
    );
}

#[test]
fn a_single_record_above_the_row_limit_is_refused_and_one_at_the_limit_round_trips() {
    let scratch = Scratch::new("facts-one-record");
    let store = scratch.facts();
    let too_big = facts("big", FACT_ROW_LIMIT / 2, FACT_ROW_LIMIT / 2 + 1);
    assert_eq!(
        put(store, vec![(key(1, "x"), too_big)]),
        Err(StoreError::BatchTooLarge {
            items: FACT_ROW_LIMIT + 1
        })
    );
    assert_eq!(present(store, &[key(1, "x")]), [false]);

    // Write-size evidence: the longest one `put_many` may hold the writer for.
    let largest = facts("big", FACT_ROW_LIMIT / 2, FACT_ROW_LIMIT / 2);
    let started = Instant::now();
    put(store, vec![(key(2, "x"), largest.clone())]).unwrap();
    println!(
        "put_many of one record of {FACT_ROW_LIMIT} rows took {:?}",
        started.elapsed()
    );
    let got = store.get_many(&cx(), &[key(2, "x")]).unwrap();
    assert_eq!(*got[0].clone().unwrap(), largest);
}

#[test]
fn get_many_answers_a_prefix_that_stops_before_the_record_past_the_row_limit() {
    let scratch = Scratch::new("facts-get-prefix");
    let store = scratch.facts();
    let half = FACT_ROW_LIMIT / 2;
    for n in 1..=3 {
        put(store, vec![(key(n, "x"), facts("h", half, 0))]).unwrap();
    }
    put(store, vec![(key(4, "x"), facts("whole", half, half))]).unwrap();
    let lens = |keys: &[FactKey]| -> Vec<Option<usize>> {
        let got = store.get_many(&cx(), keys).unwrap();
        got.iter()
            .map(|f| f.as_ref().map(|f| f.definitions.len() + f.references.len()))
            .collect()
    };
    // Two halves are exactly the limit; the third record would pass it. A missing key
    // between them is answered and costs nothing.
    let keys = [
        key(1, "x"),
        key(9, "x"),
        key(2, "x"),
        key(3, "x"),
        key(1, "x"),
    ];
    assert_eq!(lens(&keys), [Some(half), None, Some(half)]);
    // The caller asks again from where the answer stopped.
    assert_eq!(lens(&keys[3..]), [Some(half), Some(half)]);
    // A record of the whole limit is answered alone, first or not.
    assert_eq!(lens(&[key(4, "x"), key(1, "x")]), [Some(FACT_ROW_LIMIT)]);
    assert_eq!(
        lens(&[key(9, "x"), key(4, "x")]),
        [None, Some(FACT_ROW_LIMIT)]
    );
    assert_eq!(lens(&[key(1, "x"), key(4, "x")]), [Some(half)]);
}

#[test]
fn unreadable_ranges_count_toward_the_row_limit_of_a_write() {
    let scratch = Scratch::new("facts-error-rows");
    let store = scratch.facts();
    let mut record = facts("e", 1, 1);
    record.error_ranges = vec![range(0, 1); FACT_ROW_LIMIT - 2];
    put(store, vec![(key(1, "x"), record.clone())]).unwrap();
    let got = store.get_many(&cx(), &[key(1, "x")]).unwrap();
    assert_eq!(*got[0].clone().unwrap(), record);
    record.error_ranges.push(range(0, 1));
    assert_eq!(
        put(store, vec![(key(2, "x"), record)]),
        Err(StoreError::BatchTooLarge {
            items: FACT_ROW_LIMIT + 1
        })
    );
    assert_eq!(present(store, &[key(2, "x")]), [false]);
}

#[test]
fn an_index_that_names_no_definition_is_unrepresentable_and_nothing_is_written() {
    let scratch = Scratch::new("facts-bad-index");
    let store = scratch.facts();
    let mut container = facts("c", 2, 0);
    container.definitions[0].container = Some(2);
    let mut enclosing = facts("r", 1, 1);
    enclosing.references[0].enclosing = Some(1);
    for (n, bad) in [(1, container), (2, enclosing)] {
        let outcome = put(
            store,
            vec![(key(10 + n, "x"), facts("ok", 1, 0)), (key(n, "x"), bad)],
        );
        assert!(
            matches!(outcome, Err(StoreError::Unrepresentable(_))),
            "{outcome:?}"
        );
        assert_eq!(present(store, &[key(10 + n, "x"), key(n, "x")]), [false; 2]);
    }
}

#[test]
fn a_backwards_range_is_unrepresentable_and_nothing_is_written() {
    let scratch = Scratch::new("facts-backwards");
    let store = scratch.facts();
    let mut bad = facts("bad", 1, 0);
    bad.error_ranges.push(ByteRange { start: 9, end: 3 });
    let outcome = put(
        store,
        vec![(key(1, "x"), facts("ok", 1, 0)), (key(2, "x"), bad)],
    );
    assert!(
        matches!(outcome, Err(StoreError::Unrepresentable(_))),
        "{outcome:?}"
    );
    assert_eq!(present(store, &[key(1, "x"), key(2, "x")]), [false, false]);
}

#[test]
fn a_failure_mid_batch_rolls_back_every_record_and_profile_of_the_batch() {
    let scratch = Scratch::new("facts-rollback");
    let store = scratch.facts();
    // A fault on the third record's insert, after two records and a new profile were
    // written in the same transaction.
    scratch
        .raw()
        .execute_batch(
            "CREATE TRIGGER fail_third BEFORE INSERT ON facts WHEN NEW.fact_rows = 3 \
             BEGIN SELECT RAISE(ABORT, 'injected'); END;",
        )
        .unwrap();
    let outcome = put(
        store,
        vec![
            (key(1, "x"), facts("a", 1, 0)),
            (key(2, "new-profile"), facts("b", 2, 0)),
            (key(3, "x"), facts("c", 3, 0)),
        ],
    );
    assert!(
        matches!(outcome, Err(StoreError::Constraint(_))),
        "{outcome:?}"
    );
    assert_eq!(
        present(store, &[key(1, "x"), key(2, "new-profile"), key(3, "x")]),
        [false; 3]
    );
    let profiles: i64 = scratch
        .raw()
        .query_row("SELECT count(*) FROM profiles", [], |row| row.get(0))
        .unwrap();
    assert_eq!(profiles, 0, "the interned profiles were rolled back too");
    // The store keeps working.
    put(store, vec![(key(1, "x"), facts("a", 1, 0))]).unwrap();
    assert_eq!(present(store, &[key(1, "x")]), [true]);
}

#[test]
fn calls_with_an_interrupted_context_run_nothing() {
    let scratch = Scratch::new("facts-interrupted");
    let store = scratch.facts();
    put(store, vec![(key(1, "x"), facts("a", 1, 0))]).unwrap();
    scratch.set_time(START + 10);
    for context in interrupted() {
        let refused = |outcome: Result<(), StoreError>| {
            assert!(
                matches!(outcome, Err(StoreError::Interrupted(_))),
                "{outcome:?}"
            );
        };
        refused(store.put_many(&context, vec![(key(2, "x"), facts("b", 1, 0))]));
        refused(store.present(&context, &[key(1, "x")]).map(drop));
        refused(store.get_many(&context, &[key(1, "x")]).map(drop));
        refused(
            store
                .collect_unreferenced(&context, Timestamp(u64::from(u32::MAX)), None, 10)
                .map(drop),
        );
    }
    assert_eq!(present(store, &[key(1, "x"), key(2, "x")]), [true, false]);
}

#[test]
fn a_sweep_over_records_all_in_use_examines_limit_deletes_none_and_ends_in_ceil_n_over_limit_calls()
{
    let scratch = Scratch::new("facts-sweep-in-use");
    let store = scratch.facts();
    let records: Vec<(FactKey, FileFacts)> = (0..10)
        .map(|n| (key(n, "x"), FileFacts::default()))
        .collect();
    put(store, records).unwrap();
    let files: Vec<FileEntry> = (0..10)
        .map(|n| file(&format!("p/{n}"), n, Some(profile("x"))))
        .collect();
    sealed_base(scratch.views(), base_key(1), &files);
    let after = START + 1;
    for (limit, calls) in [(3, 4), (5, 2), (10, 1), (11, 1), (1, 10)] {
        let steps = sweep_all(store, after, limit);
        assert_eq!(steps.len(), calls, "limit {limit}: {steps:?}");
        assert!(steps.iter().all(|s| s.deleted == 0), "{steps:?}");
    }
    assert_eq!(present(store, &[key(0, "x"), key(9, "x")]), [true, true]);
}

#[test]
fn a_sweep_cursor_of_another_sweep_is_refused_and_its_own_continues() {
    let scratch = Scratch::new("facts-sweep-cursor-scope");
    let store = scratch.facts();
    let records: Vec<(FactKey, FileFacts)> = (0..3)
        .map(|n| (key(n, "x"), FileFacts::default()))
        .collect();
    put(store, records).unwrap();
    // A cutoff before everything: the sweep examines and keeps.
    let own = sweep(store, 0, None, 1).next.expect("more facts");
    let foreign = SweepCursor {
        scope: own.scope.wrapping_add(1),
        position: own.position,
    };
    let outcome = store.collect_unreferenced(&cx(), Timestamp(0), Some(foreign), 1);
    assert!(
        matches!(outcome, Err(StoreError::ForeignCursor(_))),
        "{outcome:?}"
    );
    assert!(sweep(store, 0, Some(own), 1).next.is_some());
}

#[test]
fn a_sweep_deletes_only_unreferenced_records_stored_before_the_cutoff() {
    let scratch = Scratch::new("facts-sweep-rule");
    let store = scratch.facts();
    let views = scratch.views();
    // At START: 1 unreferenced; 2 referenced; 3 referenced by an entry under another
    // profile only; 4 referenced by an entry with no profile only.
    put(
        store,
        (1..=4).map(|n| (key(n, "x"), facts("f", 1, 0))).collect(),
    )
    .unwrap();
    put(store, vec![(key(99, "other"), facts("o", 0, 0))]).unwrap();
    let files = [
        file("b/2", 2, Some(profile("x"))),
        file("b/3", 3, Some(profile("other"))),
        file("b/4", 4, None),
    ];
    sealed_base(views, base_key(1), &files);
    // 5 is stored exactly at the cutoff and 6 after it, both unreferenced.
    let cutoff = START + 100;
    scratch.set_time(cutoff);
    put(store, vec![(key(5, "x"), facts("f", 1, 0))]).unwrap();
    scratch.set_time(cutoff + 1);
    put(store, vec![(key(6, "x"), facts("f", 1, 0))]).unwrap();

    let deleted: u32 = sweep_all(store, cutoff, 2).iter().map(|s| s.deleted).sum();
    let keys: Vec<FactKey> = (1..=6).map(|n| key(n, "x")).collect();
    assert_eq!(
        present(store, &keys),
        [false, true, false, false, true, true]
    );
    // Record 99 is unreferenced and old too.
    assert_eq!(deleted, 4);

    // Once its last entry goes, a record is collected by the next sweep. Two overlay files
    // name record 5; each goes once the revisions that held it are collected.
    register(&scratch, 7, None);
    let two = vec![
        FileChange::Upsert(file("o/a", 5, Some(profile("x")))),
        FileChange::Upsert(file("o/b", 5, Some(profile("x")))),
    ];
    replace(views, 7, 1, None, two).unwrap();
    let remove = |from: u64, at: &str| {
        amend(views, 7, from, from + 1, vec![FileChange::Remove(path(at))]).unwrap();
        assert!(
            views
                .collect_revisions(&cx(), WorkspaceId(7), &[], 10)
                .unwrap()
        );
    };
    remove(1, "o/a");
    let later = cutoff + 10;
    assert_eq!(sweep_all(store, later, 100)[0].deleted, 1, "only record 6");
    remove(2, "o/b");
    assert_eq!(sweep_all(store, later, 100)[0].deleted, 1, "now record 5");
    assert_eq!(
        present(store, &keys),
        [false, true, false, false, false, false]
    );
}

#[test]
fn a_sweep_limit_is_clamped_to_between_one_and_the_batch_limit() {
    let scratch = Scratch::new("facts-sweep-clamp");
    let store = scratch.facts();
    let n = u32::try_from(BATCH_LIMIT).unwrap() + 5;
    for from in [0, 1000] {
        let records: Vec<(FactKey, FileFacts)> = (from..(from + 1000).min(n))
            .map(|i| (key(i, "x"), FileFacts::default()))
            .collect();
        put(store, records).unwrap();
    }
    let after = START + 1;
    let first = sweep(store, after, None, u32::MAX);
    assert_eq!(first.deleted, u32::try_from(BATCH_LIMIT).unwrap());
    assert!(first.next.is_some());
    // Zero examines one record rather than reporting an end it has not reached.
    let one = sweep(store, after, first.next, 0);
    assert_eq!(one.deleted, 1);
    assert!(one.next.is_some());
    let rest = sweep(store, after, one.next, u32::MAX);
    assert_eq!(
        rest,
        Sweep {
            deleted: 4,
            next: None
        }
    );
    // An empty store, or a cursor past the end, ends at once.
    assert_eq!(sweep(store, after, None, 10), Sweep::default());
}

/// A read of many files' facts gets every one, though together they pass the row limit and
/// one bounded answer stops early: `get_all` asks again for the keys left out, past a page
/// of keys too.
#[test]
fn get_all_returns_every_files_facts_when_together_they_pass_the_row_limit() {
    let scratch = Scratch::new("facts-get-all");
    let store = scratch.facts();
    let half = FACT_ROW_LIMIT / 2;
    for n in 1..=3 {
        put(store, vec![(key(n, "x"), facts(&format!("h{n}"), half, 0))]).unwrap();
    }
    let mut keys = vec![key(1, "x"), key(9, "x"), key(2, "x"), key(3, "x")];
    assert_eq!(
        store.get_many(&cx(), &keys).unwrap().len(),
        3,
        "one answer stops early"
    );
    // Past a page of keys, so the read also splits the list it asks with.
    keys.extend((0..PAGE_LIMIT).map(|_| key(9, "x")));
    keys.push(key(1, "x"));
    let got = store.get_all(&cx(), &keys).unwrap();
    assert_eq!(got.len(), keys.len());
    let names: Vec<Option<String>> = got
        .iter()
        .map(|facts| facts.as_ref().map(|f| f.definitions[0].name.clone()))
        .collect();
    assert_eq!(
        names[..4],
        [
            Some("h1_def0".into()),
            None,
            Some("h2_def0".into()),
            Some("h3_def0".into())
        ]
    );
    assert!(names[4..keys.len() - 1].iter().all(Option::is_none));
    assert_eq!(names[keys.len() - 1], Some("h1_def0".into()));
    assert!(
        got.iter()
            .flatten()
            .all(|facts| facts.definitions.len() == half)
    );
}
