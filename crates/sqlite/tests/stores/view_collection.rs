//! The collection half of the [`ViewStore`] contract: `collect_revisions`,
//! `forget_workspace` and `collect_bases`.
//!
//! [`ViewStore`]: crosscut_contracts::store::ViewStore

use crosscut_contracts::revision::FileEntry;
use crosscut_contracts::scope::{Timestamp, WorkspaceId};
use crosscut_contracts::store::{BaseMapState, IndexTarget, POSTING_ROW_BATCH, ViewStore};

use crate::model::{ViewModel, assert_view};
use crate::support::{
    START, Scratch, amend, base_key, cx, file, index_all, path, register, replace, rev,
    sealed_base, set_retired,
};
use crate::view_store::{constraint, defs, latest, remove, store_facts, the_base, upsert, x};

/// Workspace 1 on no base, published `n` times: revision `s` holds `a` with content `s`
/// and `keep` with content 0, all posted.
fn history(scratch: &Scratch, n: u64, rows: usize) -> Vec<ViewModel> {
    let views = scratch.views();
    register(scratch, 1, None);
    let mut models = Vec::new();
    let mut model = ViewModel::default();
    for s in 1..=n {
        let a = file("a", u32::try_from(s).unwrap(), x());
        store_facts(scratch, vec![(&a, defs("a", rows))]);
        let changes = if s == 1 {
            vec![upsert(a), upsert(file("keep", 0, None))]
        } else {
            vec![upsert(a)]
        };
        model.apply(&changes);
        if s == 1 {
            replace(views, 1, 1, None, changes).unwrap();
        } else {
            amend(views, 1, s - 1, s, changes).unwrap();
        }
        // Posted while current, so every superseded version has postings to collect.
        index_all(views, IndexTarget::Overlay(WorkspaceId(1)));
        models.push(model.clone());
    }
    models
}

fn collect(views: &dyn ViewStore, keep_from: u64, limit: u32) -> bool {
    views
        .collect_revisions(&cx(), WorkspaceId(1), keep_from, limit)
        .unwrap()
}

#[test]
fn collect_revisions_deletes_at_most_limit_oldest_first_never_the_latest_and_keeps_the_rest_intact()
{
    let scratch = Scratch::new("views-collect-revisions");
    let (views, index) = (scratch.views(), scratch.index());
    let models = history(&scratch, 10, 1);
    let none = ViewModel::default();
    assert!(!collect(views, 6, 2));
    constraint(views.entry(&cx(), rev(1, 2), &path("a")));
    assert_view(views, index, rev(1, 3), &models[2], &none);
    assert!(!collect(views, 6, 2));
    assert!(collect(views, 6, 2), "only revision 5 was left below 6");
    for s in 6..=10 {
        assert_view(views, index, rev(1, s), &models[s as usize - 1], &none);
    }
    constraint(views.entry(&cx(), rev(1, 5), &path("a")));
    // Asked to keep nothing, it still keeps the latest.
    assert!(collect(views, u64::MAX, 1024));
    assert_view(views, index, rev(1, 10), &models[9], &none);
    assert_eq!(latest(views, 1).unwrap().revision, rev(1, 10));
    assert!(collect(views, u64::MAX, 1024), "nothing is left to do");
}

#[test]
fn collect_revisions_deletes_at_most_the_row_limit_of_postings_per_call() {
    let scratch = Scratch::new("views-collect-rows");
    let views = scratch.views();
    // Three superseded versions of 40% of the posting batch each.
    let rows = POSTING_ROW_BATCH * 2 / 5;
    history(&scratch, 4, rows);
    let mut calls = 1;
    while !collect(views, 4, 1024) {
        calls += 1;
        assert!(calls < 10);
    }
    // Two versions fit in one call's budget, the third needs another.
    assert_eq!(calls, 2);
    let model = {
        let mut m = ViewModel::default();
        m.apply(&[upsert(file("a", 4, x())), upsert(file("keep", 0, None))]);
        m
    };
    assert_view(
        views,
        scratch.index(),
        rev(1, 4),
        &model,
        &ViewModel::default(),
    );
}

#[test]
fn forget_workspace_refuses_a_live_workspace_and_is_done_at_once_for_one_with_nothing_stored() {
    let scratch = Scratch::new("views-forget-trivial");
    let views = scratch.views();
    register(&scratch, 1, None);
    replace(views, 1, 1, None, Vec::new()).unwrap();
    constraint(views.forget_workspace(&cx(), WorkspaceId(1), 10));
    assert!(views.forget_workspace(&cx(), WorkspaceId(2), 10).unwrap());
    register(&scratch, 3, Some(START));
    assert!(views.forget_workspace(&cx(), WorkspaceId(3), 10).unwrap());
}

#[test]
fn a_workspace_revived_between_forget_calls_holds_whole_revisions_or_none() {
    let scratch = Scratch::new("views-forget-revive");
    let (views, index) = (scratch.views(), scratch.index());
    let models = history(&scratch, 5, 3);
    let none = ViewModel::default();

    // Stopped after two of five revisions: the newest three are whole, and amend.
    set_retired(&scratch, 1, Some(START));
    assert!(!views.forget_workspace(&cx(), WorkspaceId(1), 2).unwrap());
    set_retired(&scratch, 1, None);
    constraint(views.forget_workspace(&cx(), WorkspaceId(1), 2));
    constraint(views.entry(&cx(), rev(1, 2), &path("a")));
    for s in 3..=5 {
        assert_view(views, index, rev(1, s), &models[s as usize - 1], &none);
    }
    amend(views, 1, 5, 6, vec![remove("keep")]).unwrap();
    let sixth = models[4].applied(&[remove("keep")]);
    assert_view(views, index, rev(1, 6), &sixth, &none);

    // Stopped after every revision went but before the files did: no revision is left,
    // and the next publication is a replacement above every sequence used before.
    set_retired(&scratch, 1, Some(START));
    assert!(!views.forget_workspace(&cx(), WorkspaceId(1), 5).unwrap());
    set_retired(&scratch, 1, None);
    assert_eq!(latest(views, 1), None);
    constraint(amend(views, 1, 6, 7, Vec::new()));
    constraint(replace(views, 1, 6, None, Vec::new()));
    let fresh = vec![upsert(file("a", 1, x())), upsert(file("new", 9, None))];
    replace(views, 1, 7, None, fresh.clone()).unwrap();
    let seventh = none.applied(&fresh);
    assert_view(views, index, rev(1, 7), &seventh, &none);
    assert_eq!(latest(views, 1).unwrap().overlay_len, 2);
}

#[test]
fn prune_waits_for_forget_workspace_to_drain_the_overlay_and_then_deletes_the_record() {
    let scratch = Scratch::new("views-forget-prune");
    let views = scratch.views();
    history(&scratch, 3, 2);
    set_retired(&scratch, 1, Some(START));
    let registry = scratch.registry();
    let listed = registry
        .view(&cx(), |r| {
            r.retired_workspaces_before(Timestamp(START + 1), 10)
        })
        .unwrap();
    assert_eq!(listed, [WorkspaceId(1)]);
    let refused = registry.update(&cx(), |tx| tx.prune_retired(Timestamp(START + 1), 10));
    constraint(refused);
    assert!(
        registry
            .view(&cx(), |r| r.workspace(WorkspaceId(1)))
            .unwrap()
            .is_some(),
        "nothing was deleted"
    );
    let mut calls = 0;
    for id in listed {
        while !views.forget_workspace(&cx(), id, 2).unwrap() {
            calls += 1;
            assert!(calls < 100);
        }
    }
    assert!(calls >= 2, "the drain took several bounded calls");
    let pruned = registry
        .update(&cx(), |tx| tx.prune_retired(Timestamp(START + 1), 10))
        .unwrap();
    assert_eq!(pruned, [WorkspaceId(1)]);
}

#[test]
fn an_unreferenced_old_base_is_deleted_with_its_postings_over_several_bounded_calls() {
    let scratch = Scratch::new("views-collect-base");
    let views = scratch.views();
    let files: Vec<FileEntry> = (0..4).map(|n| file(&format!("f{n}"), n, x())).collect();
    let rows = POSTING_ROW_BATCH / 2;
    store_facts(
        &scratch,
        files.iter().map(|f| (f, defs("b", rows))).collect(),
    );
    sealed_base(views, base_key(1), &files);
    assert_eq!(index_all(views, IndexTarget::Base(base_key(1))), 4);
    let cutoff = Timestamp(START + 1);
    let mut calls = 1;
    while !views.collect_bases(&cx(), cutoff, 1).unwrap() {
        calls += 1;
        assert!(calls < 100);
    }
    // Two calls delete the postings (four files of half the batch); a third finds none
    // left and starts on the entries, which go one per call, the map with the last.
    assert_eq!(calls, 2 + 4);
    assert_eq!(views.base_state(&cx(), base_key(1)).unwrap(), None);
    // Nothing refers to the facts any more.
    let later = Timestamp(START + 10);
    let sweep = scratch
        .facts()
        .collect_unreferenced(&cx(), later, None, 100)
        .unwrap();
    assert_eq!(sweep.deleted, 4);
    // The key can be built again.
    sealed_base(views, base_key(1), &files[..1]);
}

#[test]
fn a_referenced_base_a_recent_base_and_a_base_being_built_are_kept() {
    let scratch = Scratch::new("views-collect-kept");
    let views = scratch.views();
    sealed_base(views, base_key(1), &the_base());
    register(&scratch, 1, None);
    replace(views, 1, 1, Some(base_key(1)), Vec::new()).unwrap();
    scratch.set_time(START + 100);
    sealed_base(views, base_key(2), &the_base());
    views.extend_base(&cx(), base_key(3), the_base()).unwrap();
    assert!(
        views
            .collect_bases(&cx(), Timestamp(START + 50), 10)
            .unwrap()
    );
    assert_eq!(
        views.base_state(&cx(), base_key(1)).unwrap(),
        Some(BaseMapState::Sealed)
    );
    assert_eq!(
        views.base_state(&cx(), base_key(2)).unwrap(),
        Some(BaseMapState::Sealed)
    );
    assert_eq!(
        views.base_state(&cx(), base_key(3)).unwrap(),
        Some(BaseMapState::Building)
    );
    // Once its last revision goes, the old base is collected too.
    set_retired(&scratch, 1, Some(START));
    while !views.forget_workspace(&cx(), WorkspaceId(1), 10).unwrap() {}
    while !views
        .collect_bases(&cx(), Timestamp(START + 50), 10)
        .unwrap()
    {}
    assert_eq!(views.base_state(&cx(), base_key(1)).unwrap(), None);
}

#[test]
fn a_base_being_deleted_refuses_extend_seal_index_and_publish() {
    let scratch = Scratch::new("views-collect-deleting");
    let views = scratch.views();
    let key = base_key(1);
    sealed_base(views, key, &the_base());
    assert!(!views.collect_bases(&cx(), Timestamp(START + 1), 1).unwrap());
    assert_eq!(
        views.base_state(&cx(), key).unwrap(),
        Some(BaseMapState::Deleting)
    );
    constraint(views.extend_base(&cx(), key, vec![file("new", 9, None)]));
    constraint(views.seal_base(&cx(), key));
    constraint(views.index_names(&cx(), IndexTarget::Base(key), None));
    register(&scratch, 1, None);
    constraint(replace(views, 1, 1, Some(key), Vec::new()));
    // A deleting base is finished even when it is recent by the next call's cutoff.
    while !views.collect_bases(&cx(), Timestamp(0), 1).unwrap() {}
    views
        .extend_base(&cx(), key, vec![file("new", 9, None)])
        .unwrap();
}

#[test]
fn a_workspace_revived_after_forget_finished_cannot_reuse_a_sequence() {
    let scratch = Scratch::new("views-forget-sequence");
    let views = scratch.views();
    register(&scratch, 1, None);
    replace(views, 1, 1, None, vec![upsert(file("a", 1, None))]).unwrap();
    amend(views, 1, 1, 2, vec![upsert(file("a", 2, None))]).unwrap();
    amend(views, 1, 2, 3, vec![upsert(file("b", 3, None))]).unwrap();
    set_retired(&scratch, 1, Some(START));
    let mut calls = 0;
    while !views.forget_workspace(&cx(), WorkspaceId(1), 1).unwrap() {
        calls += 1;
        assert!(calls < 100);
    }
    set_retired(&scratch, 1, None);
    assert_eq!(latest(views, 1), None, "nothing is left to amend");
    for used in [2, 3] {
        constraint(replace(
            views,
            1,
            used,
            None,
            vec![upsert(file("c", 9, None))],
        ));
    }
    replace(views, 1, 4, None, vec![upsert(file("c", 9, None))]).unwrap();
    assert_eq!(latest(views, 1).unwrap().revision, rev(1, 4));
}

/// How many revisions and entries the overlay of workspace 1 holds, and whether its map
/// row exists.
fn overlay_rows(scratch: &Scratch) -> (i64, i64, bool) {
    let raw = scratch.raw();
    let map: Option<i64> = raw
        .query_row("SELECT id FROM maps WHERE workspace IS NOT NULL", [], |r| {
            r.get(0)
        })
        .ok();
    let count = |sql: &str| -> i64 { raw.query_row(sql, [map], |r| r.get(0)).unwrap() };
    (
        count("SELECT count(*) FROM revisions WHERE map = ?1"),
        count("SELECT count(*) FROM entries WHERE map = ?1"),
        map.is_some(),
    )
}

#[test]
fn prune_fails_while_the_overlay_holds_revisions_or_entries_and_takes_the_emptied_map_with_it() {
    let scratch = Scratch::new("views-forget-cascade");
    let views = scratch.views();
    register(&scratch, 1, None);
    let files: Vec<_> = (0..4)
        .map(|n| upsert(file(&format!("f{n}"), n, None)))
        .collect();
    replace(views, 1, 1, None, files).unwrap();
    amend(views, 1, 1, 2, vec![upsert(file("f0", 10, None))]).unwrap();
    set_retired(&scratch, 1, Some(START));
    let registry = scratch.registry();
    let prune = || registry.update(&cx(), |tx| tx.prune_retired(Timestamp(START + 1), 10));

    assert_eq!(overlay_rows(&scratch), (2, 5, true));
    constraint(prune());
    // One row per call: the two revisions go first, then the entries one at a time.
    let mut entries_only = false;
    while !views.forget_workspace(&cx(), WorkspaceId(1), 1).unwrap() {
        let (revisions, entries, _) = overlay_rows(&scratch);
        if revisions == 0 && entries > 0 {
            entries_only = true;
            constraint(prune());
        } else if revisions > 0 {
            constraint(prune());
        }
    }
    assert!(entries_only, "some call left entries without revisions");
    assert_eq!(
        overlay_rows(&scratch),
        (0, 0, true),
        "the emptied map row stays"
    );
    assert_eq!(prune().unwrap(), [WorkspaceId(1)]);
    assert_eq!(
        overlay_rows(&scratch),
        (0, 0, false),
        "and goes with the record"
    );
}
