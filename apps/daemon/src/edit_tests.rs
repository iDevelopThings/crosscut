//! The edit service's recovery (ADR 0007) over the daemon's real parts with the real C#
//! worker, composed by `shipped_tests::World`: what a scenario cannot express, a writer that
//! stops part way and a second daemon over the first one's state. Renames, stale plans and
//! the workspace check are proven by `tests/scenarios/csharp/rename_*.json`. One part is a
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
use crosscut_contracts::evidence::{Answer, Coverage, GapReason};
use crosscut_contracts::scope::WorkspaceId;
use crosscut_contracts::semantic::QueryPosition;
use crosscut_contracts::workspace::WorkspaceLifecycle;
use crosscut_host::FileWriter;
use crosscut_service::edit::STAGED_EXTENSION;

use crate::indexing_tests::git_scratch::{git, on_one_root};
use crate::indexing_tests::{cx, path};
use crate::shipped_tests::{World, overload_fixture};

/// Prepares the rename at `line`, `column` (zero-based) of `file`, retried while the worker
/// loads.
fn prepare(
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

fn apply(
    world: &World,
    workspace: WorkspaceId,
    plan: EditPlanId,
) -> Result<EditOutcome, DomainError> {
    world.registry.apply_edit(&cx(), workspace, plan)
}

fn read(root: &Path, file: &str) -> Vec<u8> {
    std::fs::read(root.join(file)).unwrap()
}

/// Every staged replacement beneath `root`.
fn staged(root: &Path) -> Vec<PathBuf> {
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
    on_one_root("edit-recovery", |scratch| {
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
