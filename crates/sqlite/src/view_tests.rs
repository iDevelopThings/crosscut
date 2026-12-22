//! Crate-internal tests of the view store and the lookups: what the public traits cannot
//! show, such as how many candidates a lookup examined.

use std::path::PathBuf;

use crosscut_contracts::graph::{
    DefinitionFact, EdgeKind, ExtractionProfile, FileFacts, Reach, ReferenceFact, SymbolKind,
};
use crosscut_contracts::plugin::LanguageId;
use crosscut_contracts::resource::RequestContext;
use crosscut_contracts::revision::{FileChange, FileEntry};
use crosscut_contracts::scope::{
    CheckoutKind, RepositoryId, RepositoryKind, RootIdentity, Timestamp, WorkspaceId,
    WorkspaceRevision,
};
use crosscut_contracts::source::{ByteRange, ContentId, WorkspacePath};
use crosscut_contracts::store::{
    BATCH_LIMIT, BaseMapKey, FactStore, IndexTarget, NameMatch, Overlay, PAGE_LIMIT, Publication,
    RegistryStore, RepositoryRecord, ViewStore, WorkspaceRecord,
};

use crate::SqliteStore;
use crate::testing::Scratch;

fn cx() -> RequestContext {
    RequestContext::interactive()
}

fn profile() -> ExtractionProfile {
    ExtractionProfile {
        language: LanguageId("lang-a".into()),
        dialect: "x".into(),
        grammar_version: "1".into(),
        rules_version: 1,
        extractor_version: 1,
    }
}

fn range(start: u32) -> ByteRange {
    ByteRange {
        start,
        end: start + 1,
    }
}

/// `defs` definitions and `refs` references, each named by `name(i)`.
fn facts(defs: u32, refs: u32, name: impl Fn(u32) -> String) -> FileFacts {
    FileFacts {
        definitions: (0..defs)
            .map(|i| DefinitionFact {
                name: name(i),
                kind: SymbolKind::Function,
                name_range: range(i * 4),
                body_range: range(i * 4),
                name_line: i,
                body_lines: crosscut_contracts::source::LineSpan { first: i, last: i },
                container: None,
                signature: Default::default(),
            })
            .collect(),
        references: (0..refs)
            .map(|i| ReferenceFact {
                name: name(i),
                kind: EdgeKind::Calls,
                range: range(i * 4 + 2),
                line: i,
                enclosing: None,
                reach: Reach::Any,
                site: Default::default(),
            })
            .collect(),
        error_ranges: Vec::new(),
    }
}

/// A store on a scratch file. Fields drop in declaration order, so the store closes before
/// the scratch directory is removed, which Windows refuses while the file is open.
struct Fixture {
    store: SqliteStore,
    _scratch: Scratch,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let scratch = Scratch::new(tag);
        let store = SqliteStore::open(&scratch.file("store.db")).unwrap();
        Self {
            store,
            _scratch: scratch,
        }
    }

    fn views(&self) -> &dyn ViewStore {
        &self.store
    }

    fn register(&self, id: u128) {
        let identity = RootIdentity {
            volume_serial: 7,
            file_id: id,
            created_ticks: 1,
        };
        let repository = RepositoryRecord {
            id: RepositoryId(id),
            kind: RepositoryKind::Git,
            anchor: PathBuf::from(format!(r"C:\src\r{id}\.git")),
            anchor_identity: identity,
            parent: None,
            created_at: Timestamp(1),
        };
        let workspace = WorkspaceRecord {
            id: WorkspaceId(id),
            repository: RepositoryId(id),
            kind: CheckoutKind::Primary,
            root: PathBuf::from(format!(r"C:\src\r{id}")),
            identity,
            nested: Vec::new(),
            created_at: Timestamp(1),
            last_opened_at: Timestamp(1),
            retired_at: None,
        };
        let registry: &dyn RegistryStore = &self.store;
        registry
            .update(&cx(), move |tx| {
                tx.put_repository(&repository)?;
                tx.put_workspace(&workspace)
            })
            .unwrap();
    }

    /// A file at `at` with content `n`, whose facts are stored.
    fn file(&self, at: &str, n: u32, facts: FileFacts) -> FileEntry {
        let mut bytes = [0x5a; 32];
        bytes[..4].copy_from_slice(&n.to_be_bytes());
        let entry = FileEntry {
            path: WorkspacePath::new(at).unwrap(),
            content: ContentId(bytes),
            size: u64::from(n),
            extraction: Some(profile()),
        };
        let store: &dyn FactStore = &self.store;
        store
            .put_many(&cx(), vec![(entry.fact_key().unwrap(), facts)])
            .unwrap();
        entry
    }

    /// Builds, seals and indexes base `key` from `files`.
    fn base(&self, key: u8, files: &[FileEntry]) {
        for batch in files.chunks(BATCH_LIMIT) {
            self.views()
                .extend_base(
                    &cx(),
                    BaseMapKey([key; 32]),
                    &crosscut_contracts::store::BaseOrigin {
                        tree: None,
                        conversion: [0; 32],
                    },
                    batch.to_vec(),
                )
                .unwrap();
        }
        self.views()
            .seal_base(&cx(), BaseMapKey([key; 32]))
            .unwrap();
        self.index(IndexTarget::Base(BaseMapKey([key; 32])));
    }

    fn publish(&self, workspace: u128, sequence: u64, overlay: Overlay) {
        self.views()
            .publish(
                &cx(),
                Publication {
                    revision: rev(workspace, sequence),
                    overlay,
                },
            )
            .unwrap();
        self.index(IndexTarget::Overlay(WorkspaceId(workspace)));
    }

    fn index(&self, target: IndexTarget) {
        let mut after = None;
        loop {
            after = self.views().index_names(&cx(), target, after).unwrap().next;
            if after.is_none() {
                return;
            }
        }
    }

    /// Every page of an exact definition lookup and reference lookup of `name`, with the
    /// candidates each page examined.
    fn lookups(&self, revision: WorkspaceRevision, name: &str) -> Lookups {
        let mut lookups = Lookups::default();
        let mut after = None;
        loop {
            let (page, examined) = self
                .store
                .find_definitions(
                    &cx(),
                    revision,
                    &NameMatch::Exact(name.into()),
                    &[],
                    None,
                    after.as_ref(),
                    PAGE_LIMIT,
                )
                .unwrap();
            lookups.definitions.push((page.hits, examined));
            after = page.next;
            if after.is_none() {
                break;
            }
        }
        loop {
            let (page, examined) = self
                .store
                .find_references(&cx(), revision, name, &[], after.as_ref(), PAGE_LIMIT)
                .unwrap();
            lookups.references.push((page.hits, examined));
            after = page.next;
            if after.is_none() {
                return lookups;
            }
        }
    }
}

#[derive(Default, Debug, PartialEq)]
struct Lookups {
    definitions: Vec<(Vec<crosscut_contracts::store::DefinitionHit>, usize)>,
    references: Vec<(Vec<crosscut_contracts::store::ReferenceHit>, usize)>,
}

fn rev(workspace: u128, sequence: u64) -> WorkspaceRevision {
    WorkspaceRevision {
        workspace_id: WorkspaceId(workspace),
        sequence,
    }
}

fn shared(_: u32) -> String {
    "shared".into()
}

/// Repository Y: a base of three files, each with one definition and one reference of
/// `shared`, and a workspace on it.
fn repository_y(fixture: &Fixture) {
    let files: Vec<FileEntry> = (0..3)
        .map(|i| fixture.file(&format!("y/f{i}"), 900 + i, facts(1, 1, shared)))
        .collect();
    fixture.base(2, &files);
    fixture.register(2);
    fixture.publish(
        2,
        1,
        Overlay::Replace {
            base: Some(BaseMapKey([2; 32])),
            changes: Vec::new(),
        },
    );
}

#[test]
fn a_lookup_in_one_repository_examines_only_its_own_candidates_whatever_another_holds() {
    let alone = Fixture::new("independence-alone");
    repository_y(&alone);
    let expected = alone.lookups(rev(2, 1), "shared");

    let both = Fixture::new("independence-both");
    // Repository X: 500 files of 100 definitions and 100 references of `shared`, so 50,000
    // postings of the name in each list, in its base and again in a workspace overlay.
    let files: Vec<FileEntry> = (0..500)
        .map(|i| both.file(&format!("x/f{i:03}"), i, facts(100, 100, shared)))
        .collect();
    both.base(1, &files);
    both.register(1);
    let changed = (0..10)
        .map(|i| {
            FileChange::Upsert(both.file(&format!("x/g{i}"), 600 + i, facts(100, 100, shared)))
        })
        .collect();
    both.publish(
        1,
        1,
        Overlay::Replace {
            base: Some(BaseMapKey([1; 32])),
            changes: changed,
        },
    );
    repository_y(&both);
    let x = both.lookups(rev(1, 1), "shared");
    assert_eq!(
        x.definitions.iter().map(|(h, _)| h.len()).sum::<usize>(),
        51_000
    );

    let got = both.lookups(rev(2, 1), "shared");
    assert_eq!(got, expected);
    assert_eq!(got.definitions.len(), 1);
    assert_eq!(got.definitions[0].0.len(), 3);
    assert_eq!(got.definitions[0].1, 3, "examined exactly Y's candidates");
    assert_eq!(got.references.len(), 1);
    assert_eq!(got.references[0].0.len(), 3);
    assert_eq!(got.references[0].1, 3, "examined exactly Y's candidates");
}

#[test]
fn a_prefix_whose_candidates_kinds_all_reject_stops_after_exactly_page_limit_examined() {
    let fixture = Fixture::new("examination-cap");
    let extra = 300;
    let file = fixture.file("a", 1, facts(PAGE_LIMIT + extra, 0, |i| format!("p{i:05}")));
    fixture.register(1);
    fixture.publish(
        1,
        1,
        Overlay::Replace {
            base: None,
            changes: vec![FileChange::Upsert(file)],
        },
    );
    let lookup = |after| {
        fixture
            .store
            .find_definitions(
                &cx(),
                rev(1, 1),
                &NameMatch::Prefix("p".into()),
                &[SymbolKind::Type],
                None,
                after,
                10,
            )
            .unwrap()
    };
    let (first, examined) = lookup(None);
    assert!(first.hits.is_empty());
    assert_eq!(examined, PAGE_LIMIT as usize);
    let next = first.next.expect("stopped by the cap, not the end");
    let (second, examined) = lookup(Some(&next));
    assert!(second.hits.is_empty());
    assert_eq!(examined, extra as usize);
    assert_eq!(second.next, None);
}

#[test]
fn superseded_versions_are_examined_until_collect_revisions_removes_them() {
    let fixture = Fixture::new("history-examined");
    fixture.register(1);
    let versions: u32 = 40;
    for n in 1..=versions {
        let file = fixture.file("a", n, facts(1, 1, |_| "h".into()));
        let changes = vec![FileChange::Upsert(file)];
        let overlay = if n == 1 {
            Overlay::Replace {
                base: None,
                changes,
            }
        } else {
            Overlay::Amend {
                from: u64::from(n - 1),
                changes,
            }
        };
        fixture.publish(1, u64::from(n), overlay);
    }
    let latest = rev(1, u64::from(versions));
    let before = fixture.lookups(latest, "h");
    assert_eq!(before.definitions[0].0.len(), 1);
    assert_eq!(before.definitions[0].1, versions as usize);
    assert_eq!(before.references[0].1, versions as usize);
    // Every revision but the latest, seven per call, the last call reporting the end.
    let mut calls = 1;
    while !fixture
        .views()
        .collect_revisions(&cx(), WorkspaceId(1), &[], 7)
        .unwrap()
    {
        calls += 1;
    }
    assert_eq!(calls, (versions as usize - 1).div_ceil(7));
    let after = fixture.lookups(latest, "h");
    assert_eq!(after.definitions[0].0, before.definitions[0].0);
    assert_eq!(after.definitions[0].1, 1);
    assert_eq!(after.references[0].1, 1);
}

#[test]
fn an_exact_lookup_examines_only_candidates_of_exactly_that_name_not_its_case_variants() {
    let fixture = Fixture::new("exact-variants");
    // Twenty definitions of `Name` and of `NAME`, the fold's first names in key order,
    // ahead of the one `name`; and references likewise.
    let names = |i: u32| match i {
        0..20 => "NAME".to_owned(),
        20..40 => "Name".to_owned(),
        _ => "name".to_owned(),
    };
    let file = fixture.file("a", 1, facts(41, 41, names));
    fixture.register(1);
    fixture.publish(
        1,
        1,
        Overlay::Replace {
            base: None,
            changes: vec![FileChange::Upsert(file)],
        },
    );
    let wanted = ["name".to_owned(), "Name".to_owned(), "none".to_owned()];
    let found = fixture
        .store
        .find_definitions_named(&cx(), rev(1, 1), &wanted, 2)
        .unwrap();
    let shape: Vec<(usize, usize)> = found.iter().map(|(h, e)| (h.len(), *e)).collect();
    assert_eq!(shape, [(1, 1), (2, 2), (0, 0)]);
    let lookups = fixture.lookups(rev(1, 1), "name");
    assert_eq!(lookups.definitions.len(), 1);
    assert_eq!(
        (lookups.definitions[0].0.len(), lookups.definitions[0].1),
        (1, 1)
    );
    assert_eq!(
        (lookups.references[0].0.len(), lookups.references[0].1),
        (1, 1)
    );
    // A prefix reads the whole fold, grouped by exact name: `NAME`, `Name`, then `name`.
    let (page, examined) = fixture
        .store
        .find_definitions(
            &cx(),
            rev(1, 1),
            &NameMatch::Prefix("NA".into()),
            &[],
            None,
            None,
            PAGE_LIMIT,
        )
        .unwrap();
    assert_eq!(examined, 41);
    let order: Vec<String> = page
        .hits
        .iter()
        .map(|h| h.definition.name.clone())
        .collect();
    let mut grouped = order.clone();
    grouped.sort();
    assert_eq!(order, grouped);
}

#[test]
fn definitions_named_examines_at_most_four_times_limit_each_per_name() {
    let fixture = Fixture::new("named-cap");
    // Twenty base files defining `x`, all replaced in the overlay by files that do not, so
    // each base candidate is examined and dropped; then one overlay file that defines it.
    let base: Vec<FileEntry> = (0..20)
        .map(|i| fixture.file(&format!("b{i:02}"), i, facts(1, 0, |_| "x".into())))
        .collect();
    fixture.base(1, &base);
    fixture.register(1);
    let mut changes: Vec<FileChange> = (0..20)
        .map(|i| {
            FileChange::Upsert(fixture.file(
                &format!("b{i:02}"),
                100 + i,
                facts(1, 0, |_| "y".into()),
            ))
        })
        .collect();
    changes.push(FileChange::Upsert(fixture.file(
        "c",
        200,
        facts(1, 0, |_| "x".into()),
    )));
    fixture.publish(
        1,
        1,
        Overlay::Replace {
            base: Some(BaseMapKey([1; 32])),
            changes,
        },
    );
    let named = |each| {
        let found = fixture
            .store
            .find_definitions_named(&cx(), rev(1, 1), &["x".to_owned()], each)
            .unwrap();
        (found[0].0.len(), found[0].1)
    };
    assert_eq!(
        named(2),
        (0, 8),
        "stopped at four times limit_each, the list incomplete"
    );
    assert_eq!(
        named(6),
        (1, 21),
        "within the cap, every candidate and the one hit"
    );
}
