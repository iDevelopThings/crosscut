//! The edit service (ADR 0007) over the daemon's real parts with the real C# worker: Git
//! checkouts, the walk, the indexer, the SQLite journal, the directory watch, the base
//! checkout store and semantic routing, composed by `shipped_tests::World`. One part is a
//! test double, and says so: `StopsAt` wraps the real writer and fails one replacement, which
//! leaves the disk and the journal as a daemon stopped at that point would.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use crosscut_contracts::edit::{
    EditOperations, EditOutcome, EditPlanId, PreparedEdit, RenameQuery, SourceWriter,
};
use crosscut_contracts::error::DomainError;
use crosscut_contracts::evidence::{Answer, Coverage, GapReason, Page, PageRequest};
use crosscut_contracts::graph::{StructuralQueries, Symbol, SymbolQuery};
use crosscut_contracts::scope::WorkspaceId;
use crosscut_contracts::semantic::QueryPosition;
use crosscut_contracts::store::NameMatch;
use crosscut_contracts::workspace::WorkspaceLifecycle;
use crosscut_host::FileWriter;
use crosscut_service::edit::STAGED_EXTENSION;

use crate::indexing_tests::git_scratch::{add_worktree, for_each_root, git};
use crate::indexing_tests::{cx, path};
use crate::shipped_tests::{World, overload_fixture, pick};

/// Each test loads a C# solution in its own worker; one at a time, so this file adds one
/// solution load to the suite's machine at once, not four.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub(crate) fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Prepares the rename at `line`, `column` (zero-based) of `file`, retried while the worker
/// loads.
pub(crate) fn prepare(
    world: &World,
    workspace: WorkspaceId,
    file: &str,
    (line, column): (u32, u32),
    new_name: &str,
) -> Answer<PreparedEdit> {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let answer = world
            .registry
            .prepare_rename(
                &cx(),
                workspace,
                RenameQuery {
                    path: path(file),
                    at: QueryPosition::Line { line, column },
                    new_name: new_name.into(),
                },
            )
            .unwrap_or_else(|e| panic!("prepare {new_name} in {workspace:?}: {e}"));
        let loading = matches!(&answer.coverage, Coverage::Partial(gaps)
            if gaps.iter().any(|gap| gap.reason == GapReason::BackendLoading));
        if !loading || Instant::now() > deadline {
            return answer;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

pub(crate) fn apply(
    world: &World,
    workspace: WorkspaceId,
    plan: EditPlanId,
) -> Result<EditOutcome, DomainError> {
    world.registry.apply_edit(&cx(), workspace, plan)
}

pub(crate) fn search(world: &World, workspace: WorkspaceId, name: &str) -> Answer<Page<Symbol>> {
    world
        .registry
        .search_symbols(
            &cx(),
            workspace,
            SymbolQuery {
                name: NameMatch::Exact(name.into()),
                kinds: Vec::new(),
                under: None,
                page: PageRequest {
                    limit: 100,
                    after: None,
                },
            },
        )
        .unwrap()
}

pub(crate) fn files_of(answer: &Answer<Page<Symbol>>) -> Vec<String> {
    answer
        .value
        .items
        .iter()
        .map(|symbol| symbol.handle.path.as_str().to_owned())
        .collect()
}

pub(crate) fn previewed(answer: &Answer<PreparedEdit>) -> Vec<(String, Vec<String>)> {
    answer
        .value
        .files
        .iter()
        .map(|file| {
            (
                file.path.as_str().to_owned(),
                file.edits
                    .iter()
                    .map(|edit| edit.old_text.clone())
                    .collect(),
            )
        })
        .collect()
}

fn read(root: &Path, file: &str) -> Vec<u8> {
    std::fs::read(root.join(file)).unwrap()
}

/// Every staged replacement beneath `root`.
pub(crate) fn staged(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                pending.push(entry.path());
            } else if entry
                .file_name()
                .to_string_lossy()
                .ends_with(STAGED_EXTENSION)
            {
                found.push(entry.path());
            }
        }
    }
    found
}

/// Copies the overload fixture's baseline to `root` and commits it.
fn overload_repository(root: &Path) {
    std::fs::create_dir_all(root).unwrap();
    for entry in std::fs::read_dir(overload_fixture().join("baseline")).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_file() {
            std::fs::copy(entry.path(), root.join(entry.file_name())).unwrap();
        }
    }
    commit(root);
}

fn commit(root: &Path) {
    git(root, &["init", "-q"]);
    git(root, &["config", "core.autocrlf", "false"]);
    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "-m", "baseline"]);
}

/// The greeter: three C# files whose paths sort Caller, Greeter, Usage, in CRLF, the
/// declaring one with a byte-order mark and non-ASCII text before the renamed symbol, and
/// the last with a surrogate pair before both uses on their line, so its UTF-16 columns,
/// byte offsets and characters all differ.
const GREETER: &str = "\u{feff}// Grüße, 世界 🎉 — the greeter\r\ninternal static class Greeter\r\n{\r\n    public static string Hello() => \"héllo\";\r\n}\r\n";
const CALLER: &str = "System.Console.WriteLine(Greeter.Hello());\r\n";
const USAGE: &str = "internal static class Usage\r\n{\r\n    public static string Twice() => \"🎉é\" + Greeter.Hello() + Greeter.Hello();\r\n}\r\n";

/// Where `Hello` is declared, zero-based.
const HELLO: (u32, u32) = (3, 26);

fn greeter_repository(root: &Path) {
    std::fs::create_dir_all(root).unwrap();
    std::fs::copy(
        overload_fixture().join("baseline").join("Probe.csproj"),
        root.join("Probe.csproj"),
    )
    .unwrap();
    for (file, text) in [
        ("Greeter.cs", GREETER),
        ("Caller.cs", CALLER),
        ("Usage.cs", USAGE),
    ] {
        std::fs::write(root.join(file), text).unwrap();
    }
    commit(root);
}

/// Waits until the greeter's worker answers completely.
fn greeter_ready(world: &World, workspace: WorkspaceId) {
    let deadline = Instant::now() + Duration::from_secs(180);
    loop {
        let answer = world.definition(workspace, "Caller.cs", 0, 34).unwrap();
        if answer.coverage == Coverage::Complete {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the greeter never loaded: {answer:?}"
        );
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// A rename prepared in two worktrees of the overload fixture follows each one's own bytes:
/// in A, `Pick` is the `long` overload in `Overloads.cs`; in B, the untracked `int` one.
/// Applying each writes only its own files, the call's revision already holds the new name
/// (ADR 0006 §5), and a search right after answers from that revision.
#[test]
fn a_rename_applies_in_each_worktree_from_its_own_bytes_and_the_next_search_sees_it() {
    let _serial = serial();
    for_each_root("edit-two-worktrees", |scratch| {
        let world = World::new(&scratch.path, true);
        let main = scratch.join("a");
        overload_repository(&main);
        let changed = scratch.join("b");
        add_worktree(&main, &changed, "b");
        std::fs::copy(
            overload_fixture().join("change").join("IntegerOverload.cs"),
            changed.join("IntegerOverload.cs"),
        )
        .unwrap();
        let a = world.open(&main);
        let b = world.open(&changed);
        pick(&world, a);
        pick(&world, b);

        let plan_a = prepare(&world, a, "Caller.cs", (0, 37), "Choose");
        let plan_b = prepare(&world, b, "Caller.cs", (0, 37), "Choose");
        assert_eq!(plan_a.coverage, Coverage::Complete, "{plan_a:?}");
        assert_eq!(plan_a.revision.workspace_id, a);
        assert_eq!(plan_b.revision.workspace_id, b);
        let pick_ = || vec!["Pick".to_owned()];
        assert_eq!(
            previewed(&plan_a),
            [
                ("Caller.cs".into(), pick_()),
                ("Overloads.cs".into(), pick_())
            ]
        );
        assert_eq!(
            previewed(&plan_b),
            [
                ("Caller.cs".into(), pick_()),
                ("IntegerOverload.cs".into(), pick_())
            ]
        );
        let b_before: Vec<Vec<u8>> = ["Caller.cs", "Overloads.cs", "IntegerOverload.cs"]
            .iter()
            .map(|file| read(&changed, file))
            .collect();

        let applied = apply(&world, a, plan_a.value.plan).unwrap();
        assert_eq!(applied.applied, [path("Caller.cs"), path("Overloads.cs")]);
        assert!(applied.conflicts.is_empty());
        let revision = applied.revision.expect("the call's revision");
        assert!(revision.sequence > plan_a.revision.sequence, "{revision:?}");
        assert_eq!(
            read(&main, "Caller.cs"),
            b"System.Console.WriteLine(Overloads.Choose(42));\n"
        );
        assert_eq!(
            String::from_utf8(read(&main, "Overloads.cs")).unwrap(),
            std::fs::read_to_string(overload_fixture().join("baseline/Overloads.cs"))
                .unwrap()
                .replace("Pick", "Choose")
        );
        let found = search(&world, a, "Choose");
        assert_eq!(
            found.revision, revision,
            "answered from the call's revision"
        );
        assert_eq!(files_of(&found), ["Overloads.cs"]);
        assert!(files_of(&search(&world, a, "Pick")).is_empty());
        let b_now: Vec<Vec<u8>> = ["Caller.cs", "Overloads.cs", "IntegerOverload.cs"]
            .iter()
            .map(|file| read(&changed, file))
            .collect();
        assert_eq!(b_now, b_before, "B is untouched");

        let applied = apply(&world, b, plan_b.value.plan).unwrap();
        assert_eq!(
            applied.applied,
            [path("Caller.cs"), path("IntegerOverload.cs")]
        );
        let found = search(&world, b, "Choose");
        assert_eq!(Some(found.revision), applied.revision);
        assert_eq!(files_of(&found), ["IntegerOverload.cs"]);
        assert_eq!(files_of(&search(&world, b, "Pick")), ["Overloads.cs"]);
        assert!(staged(&main).is_empty() && staged(&changed).is_empty());
    });
}

/// A plan is refused, with nothing written, once another file of its workspace changed or
/// once the last of its three files did; a fresh plan then renames a symbol declared after
/// a byte-order mark and non-ASCII text, in CRLF files, changing no other byte.
#[test]
fn a_stale_or_conflicting_plan_writes_nothing_and_a_fresh_one_keeps_every_other_byte() {
    let _serial = serial();
    for_each_root("edit-greeter", |scratch| {
        let world = World::new(&scratch.path, true);
        let root = scratch.join("greeter");
        greeter_repository(&root);
        let workspace = world.open(&root);
        greeter_ready(&world, workspace);
        let files = ["Caller.cs", "Greeter.cs", "Usage.cs"];
        let unchanged = |what: &str| {
            for (file, text) in files.iter().zip([CALLER, GREETER, USAGE]) {
                assert_eq!(read(&root, file), text.as_bytes(), "{what}: {file}");
            }
            assert!(staged(&root).is_empty(), "{what}: staged files left");
        };

        // A name the language refuses is the caller's mistake, and prepares no plan.
        let refused = world.registry.prepare_rename(
            &cx(),
            workspace,
            RenameQuery {
                path: path("Greeter.cs"),
                at: QueryPosition::Line {
                    line: HELLO.0,
                    column: HELLO.1,
                },
                new_name: "two words".into(),
            },
        );
        assert!(
            matches!(&refused, Err(DomainError::InvalidArgument(why)) if why.contains("identifier")),
            "{refused:?}"
        );

        // Another file of the workspace changes: the revision moved.
        let stale = prepare(&world, workspace, "Greeter.cs", HELLO, "Grüßen");
        assert_eq!(
            previewed(&stale),
            files
                .iter()
                .zip([1, 1, 2])
                .map(|(file, n)| (file.to_string(), vec!["Hello".to_owned(); n]))
                .collect::<Vec<_>>()
        );
        assert_eq!(stale.value.files[1].edits[0].lines.first, HELLO.0);
        std::fs::write(root.join("Other.cs"), "internal static class Other {}\r\n").unwrap();
        match apply(&world, workspace, stale.value.plan) {
            Err(DomainError::PlanStale { paths, detail }) => {
                assert!(paths.is_empty(), "{paths:?}");
                assert!(detail.contains("revision"), "{detail}");
            }
            other => panic!("a plan after an edit: {other:?}"),
        }
        unchanged("after another file changed");

        // The last file of the plan changes: refused naming it, the first two untouched.
        let conflicting = prepare(&world, workspace, "Greeter.cs", HELLO, "Grüßen");
        let edited = format!("{USAGE}// edited by hand\r\n");
        std::fs::write(root.join("Usage.cs"), &edited).unwrap();
        match apply(&world, workspace, conflicting.value.plan) {
            Err(DomainError::PlanStale { paths, .. }) => assert_eq!(paths, [path("Usage.cs")]),
            other => panic!("a plan whose last file changed: {other:?}"),
        }
        assert_eq!(read(&root, "Caller.cs"), CALLER.as_bytes());
        assert_eq!(read(&root, "Greeter.cs"), GREETER.as_bytes());
        assert_eq!(read(&root, "Usage.cs"), edited.as_bytes());
        std::fs::write(root.join("Usage.cs"), USAGE).unwrap();

        // A fresh plan applies, and changes nothing but the name.
        let fresh = prepare(&world, workspace, "Greeter.cs", HELLO, "Grüßen");
        let applied = apply(&world, workspace, fresh.value.plan).unwrap();
        assert_eq!(applied.applied, files.map(path));
        for (file, text) in files.iter().zip([CALLER, GREETER, USAGE]) {
            assert_eq!(
                read(&root, file),
                text.replace("Hello", "Grüßen").as_bytes(),
                "{file}"
            );
        }
        assert!(staged(&root).is_empty());
        assert_eq!(
            files_of(&search(&world, workspace, "Grüßen")),
            ["Greeter.cs"]
        );
        assert!(matches!(
            apply(&world, workspace, fresh.value.plan),
            Err(DomainError::UnknownPlan(plan)) if plan == fresh.value.plan
        ));
    });
}

/// Two repositories hold the same relative paths and symbol. Previews interleaved across
/// them each name their own workspace and files, and a plan presented with the other
/// repository's workspace is refused as `wrong_scope` before either checkout is touched.
#[test]
fn a_plan_presented_with_another_repositorys_workspace_is_refused_before_any_write() {
    let _serial = serial();
    for_each_root("edit-two-repositories", |scratch| {
        let world = World::new(&scratch.path, true);
        let (one, two) = (scratch.join("one"), scratch.join("two"));
        overload_repository(&one);
        overload_repository(&two);
        let first = world.open(&one);
        let second = world.open(&two);
        pick(&world, first);
        pick(&world, second);
        let plan_one = prepare(&world, first, "Caller.cs", (0, 37), "Choose");
        let plan_two = prepare(&world, second, "Caller.cs", (0, 37), "Elect");
        assert_eq!(plan_one.revision.workspace_id, first);
        assert_eq!(plan_two.revision.workspace_id, second);
        assert_eq!(plan_two.value.files[0].edits[0].new_text, "Elect");
        let before = |root: &Path| -> Vec<Vec<u8>> {
            ["Caller.cs", "Overloads.cs"]
                .iter()
                .map(|file| read(root, file))
                .collect()
        };
        let (one_before, two_before) = (before(&one), before(&two));

        assert_eq!(
            apply(&world, second, plan_one.value.plan),
            Err(DomainError::WrongScope {
                expected: first,
                actual: second
            })
        );
        assert_eq!(
            apply(&world, first, plan_two.value.plan),
            Err(DomainError::WrongScope {
                expected: second,
                actual: first
            })
        );
        assert_eq!(before(&one), one_before);
        assert_eq!(before(&two), two_before);
        assert!(staged(&one).is_empty() && staged(&two).is_empty());

        // Each still applies in its own workspace.
        apply(&world, first, plan_one.value.plan).unwrap();
        apply(&world, second, plan_two.value.plan).unwrap();
        assert!(
            String::from_utf8(read(&one, "Caller.cs"))
                .unwrap()
                .contains("Choose")
        );
        assert!(
            String::from_utf8(read(&two, "Caller.cs"))
                .unwrap()
                .contains("Elect")
        );
    });
}

/// The real writer, failing replacement number `stop_at` (from 0) as a daemon that stopped
/// there would leave things: earlier files in place, the rest staged, the record applying.
struct StopsAt {
    stop_at: usize,
    replaced: AtomicUsize,
}

impl SourceWriter for StopsAt {
    fn stage(&self, path: &Path, bytes: &[u8]) -> Result<(), DomainError> {
        FileWriter.stage(path, bytes)
    }

    fn replace(&self, staged: &Path, target: &Path) -> Result<(), DomainError> {
        if self.replaced.fetch_add(1, Ordering::SeqCst) == self.stop_at {
            return Err(DomainError::Io("the daemon stopped here".into()));
        }
        FileWriter.replace(staged, target)
    }

    fn discard(&self, path: &Path) -> Result<(), DomainError> {
        FileWriter.discard(path)
    }
}

/// An application stopped after its first file is in place; an editor then changes the
/// last. The next daemon's recovery puts the second in place, leaves the edited one as the
/// editor left it, deletes every staged file, and `workspace.status` reports the plan as
/// conflicted in that file.
#[test]
fn recovery_after_a_stop_mid_apply_finishes_the_plan_and_preserves_an_external_edit() {
    let _serial = serial();
    for_each_root("edit-recovery", |scratch| {
        let root = scratch.join("greeter");
        greeter_repository(&root);
        let plan = {
            let world = World::with_writer(
                &scratch.path,
                true,
                Vec::new(),
                Arc::new(StopsAt {
                    stop_at: 1,
                    replaced: AtomicUsize::new(0),
                }),
            );
            let workspace = world.open(&root);
            greeter_ready(&world, workspace);
            let prepared = prepare(&world, workspace, "Greeter.cs", HELLO, "Grüßen");
            assert!(matches!(
                apply(&world, workspace, prepared.value.plan),
                Err(DomainError::Io(_))
            ));
            prepared.value.plan
        };
        assert_eq!(
            read(&root, "Caller.cs"),
            CALLER.replace("Hello", "Grüßen").as_bytes()
        );
        assert_eq!(read(&root, "Greeter.cs"), GREETER.as_bytes());
        assert_eq!(staged(&root).len(), 2, "Greeter.cs and Usage.cs staged");
        let edited = format!("{USAGE}// edited by hand\r\n");
        std::fs::write(root.join("Usage.cs"), &edited).unwrap();

        let world = World::new(&scratch.path, true);
        let (recovered, failures) = world.registry.recover_edits(&cx());
        assert_eq!((recovered, failures), (1, Vec::new()));
        assert_eq!(
            read(&root, "Caller.cs"),
            CALLER.replace("Hello", "Grüßen").as_bytes()
        );
        assert_eq!(
            read(&root, "Greeter.cs"),
            GREETER.replace("Hello", "Grüßen").as_bytes()
        );
        assert_eq!(read(&root, "Usage.cs"), edited.as_bytes());
        assert!(staged(&root).is_empty(), "{:?}", staged(&root));

        let workspace = world.open(&root);
        let status = world.registry.status(&cx(), workspace).unwrap();
        let reported: Vec<_> = status
            .recovered_edits
            .iter()
            .map(|record| (record.plan, record.state.clone()))
            .collect();
        assert_eq!(
            reported,
            [(
                plan,
                crosscut_contracts::edit::JournalState::Conflicted {
                    paths: vec![path("Usage.cs")]
                }
            )]
        );
        // A second start finds nothing left to recover.
        assert_eq!(world.registry.recover_edits(&cx()), (0, Vec::new()));
    });
}
