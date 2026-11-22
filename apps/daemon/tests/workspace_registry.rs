//! The workspace registry composed from its real parts: `GitCheckoutProbe` on real Git,
//! `RandomIds`, `SystemClock` and `SqliteStore` on a database file. No provider is a test
//! double. Some scenarios replace an input instead: a cancellation signal (raised before the
//! request, or from another thread while Git runs), a clock set past the retention period,
//! and a `git` wrapper script that holds each real Git run until the test opens a gate file,
//! then runs the real Git with the same arguments. The wrapper decides only when Git runs,
//! never what it answers.
//!
//! Every scenario runs once per scratch root. `CROSSCUT_TEST_ROOTS` lists the roots as
//! semicolon-separated absolute directories; the default is the system temp directory.

#[path = "../../../tests/support/git_scratch.rs"]
mod git_scratch;

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use crosscut_contracts::BoxFuture;
use crosscut_contracts::error::DomainError;
use crosscut_contracts::host::ProbeError;
use crosscut_contracts::resource::{CancelSignal, RequestContext};
use crosscut_contracts::scope::{
    CheckoutKind, Clock, ConnectionId, NestedKind, RepositoryId, RepositoryKind, Timestamp,
    WorkspaceId,
};
use crosscut_contracts::store::{
    RegistryRead, RegistryStore, RepositoryRecord, StoreResult, WorkspaceRecord,
};
use crosscut_contracts::workspace::{
    MaintenanceReport, OpenedWorkspace, WorkspaceDescription, WorkspaceLifecycle,
};
use crosscut_host::{GitCheckoutProbe, RandomIds, SystemClock};
use crosscut_protocol::{ErrorData, METHOD_OPEN, METHOD_RELEASE, METHOD_STATUS, dispatch};
use crosscut_service::registry::{Registry, RegistryOptions};
use crosscut_sqlite::SqliteStore;
use git_scratch::{
    Scratch, add_worktree, for_each_root, git, git_path, init_repository,
    superproject_with_submodule,
};
use serde_json::{Value, json};

const A: ConnectionId = ConnectionId(1);
const B: ConnectionId = ConnectionId(2);
/// Never connected by [`Daemon::start`].
const C: ConnectionId = ConnectionId(3);

/// Small, so the inventory below really pages.
const PAGE: u32 = 2;

const DAY: Duration = Duration::from_secs(24 * 60 * 60);

impl Scratch {
    fn database(&self) -> PathBuf {
        self.path.join("registry.db")
    }

    /// The ceiling keeps discovery from climbing out of the scratch directory, for example
    /// into the Crosscut checkout when the scratch root is under `target\`.
    fn probe(&self) -> GitCheckoutProbe {
        GitCheckoutProbe::new().with_ceiling_directories(vec![self.path.clone()])
    }
}

fn cx() -> RequestContext {
    RequestContext::interactive()
}

fn retention() -> Duration {
    RegistryOptions::default().retention
}

fn later(at: Timestamp, by: Duration) -> Timestamp {
    Timestamp(at.0 + u64::try_from(by.as_millis()).unwrap())
}

/// A clock the scenario moves. Starts at the real current time.
struct ManualClock(AtomicU64);

impl ManualClock {
    fn starting_now() -> Arc<Self> {
        Arc::new(Self(AtomicU64::new(SystemClock.now().0)))
    }

    fn set(&self, at: Timestamp) {
        self.0.store(at.0, Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now(&self) -> Timestamp {
        Timestamp(self.0.load(Ordering::SeqCst))
    }
}

/// A cancellation raised before the request starts, or from another thread.
#[derive(Default)]
struct Flag(AtomicBool);

impl Flag {
    fn raised() -> Arc<Self> {
        Arc::new(Self(AtomicBool::new(true)))
    }

    fn raise(&self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

impl CancelSignal for Flag {
    fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    fn cancelled(&self) -> BoxFuture<'_, ()> {
        Box::pin(std::future::poll_fn(|context| {
            if self.is_cancelled() {
                std::task::Poll::Ready(())
            } else {
                context.waker().wake_by_ref();
                std::task::Poll::Pending
            }
        }))
    }
}

fn cancellable(flag: Arc<Flag>) -> RequestContext {
    RequestContext {
        cancel: flag,
        ..RequestContext::interactive()
    }
}

/// The real `git.exe` on `PATH`, so the wrapper below never finds itself.
fn real_git() -> PathBuf {
    let path = env::var_os("PATH").expect("PATH is set");
    env::split_paths(&path)
        .map(|dir| dir.join("git.exe"))
        .find(|candidate| candidate.is_file())
        .expect("git.exe on PATH")
}

/// A `git` wrapper in a directory of its own. Each run records that it started, waits in a
/// grandchild until the gate file exists, then runs the real Git with the same arguments. Only
/// a tree-wide kill ends a run early.
struct GatedGit {
    dir: PathBuf,
    script: PathBuf,
}

impl GatedGit {
    fn new(scratch: &Scratch) -> Self {
        let dir = scratch.join("gated-git");
        fs::create_dir_all(&dir).unwrap();
        let script = dir.join("git.cmd");
        fs::write(
            &script,
            format!(
                "@echo off\r\n\
                 echo started>\"%~dp0started.txt\"\r\n\
                 powershell.exe -NoProfile -NonInteractive -Command \
                 \"while (-not (Test-Path -LiteralPath '%~dp0gate')) {{ Start-Sleep -Milliseconds 20 }}\"\r\n\
                 \"{}\" %*\r\n\
                 exit /b %ERRORLEVEL%\r\n",
                real_git().display()
            ),
        )
        .unwrap();
        Self { dir, script }
    }

    fn started(&self) -> PathBuf {
        self.dir.join("started.txt")
    }

    fn open_gate(&self) {
        fs::write(self.dir.join("gate"), "").unwrap();
    }

    fn probe(&self, scratch: &Scratch) -> GitCheckoutProbe {
        scratch.probe().with_git_executable(&self.script)
    }
}

/// Bounds a wait for something that must happen; never creates or widens a race.
fn wait_for_file(path: &Path) {
    let give_up = Instant::now() + Duration::from_secs(30);
    while !path.exists() {
        assert!(
            Instant::now() < give_up,
            "{} never appeared",
            path.display()
        );
        thread::sleep(Duration::from_millis(10));
    }
}

/// How many processes, other than the query itself, have `dir` in their command line.
fn processes_mentioning(dir: &Path) -> usize {
    let query = format!(
        "@(Get-CimInstance Win32_Process | Where-Object {{ $_.ProcessId -ne $PID -and \
         $_.CommandLine -and $_.CommandLine.Contains('{}') }}).Count",
        dir.display()
    );
    let output = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", &query])
        .output()
        .expect("run powershell");
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .unwrap_or_else(|_| panic!("unexpected process count {output:?}"))
}

/// The wrapper and everything it started are gone. Termination is asynchronous, so allow a
/// moment; a surviving wrapper waits for a gate that never opens.
fn assert_tree_gone(dir: &Path) {
    let give_up = Instant::now() + Duration::from_secs(5);
    loop {
        let left = processes_mentioning(dir);
        if left == 0 {
            return;
        }
        assert!(
            Instant::now() < give_up,
            "{left} processes of the gated git survived"
        );
        thread::sleep(Duration::from_millis(100));
    }
}

/// Runs its closure when dropped, including while a failed assertion unwinds.
struct OnDrop<F: FnOnce()>(Option<F>);

impl<F: FnOnce()> Drop for OnDrop<F> {
    fn drop(&mut self) {
        if let Some(run) = self.0.take() {
            run();
        }
    }
}

/// The daemon's registry composition over one scratch directory.
struct Daemon {
    store: Arc<SqliteStore>,
    registry: Registry,
}

impl Daemon {
    /// Opens (or reopens, after a simulated restart) the scratch database and connects `A`
    /// and `B`, as the transport does for each pipe connection.
    fn start(scratch: &Scratch) -> Self {
        Self::start_with(scratch, Arc::new(SystemClock), scratch.probe())
    }

    fn start_with_clock(scratch: &Scratch, clock: Arc<dyn Clock>) -> Self {
        Self::start_with(scratch, clock, scratch.probe())
    }

    fn start_with(scratch: &Scratch, clock: Arc<dyn Clock>, probe: GitCheckoutProbe) -> Self {
        let store = Arc::new(SqliteStore::open(&scratch.database()).expect("open the store"));
        let registry = Registry::new(
            Arc::new(probe),
            store.clone(),
            Arc::new(RandomIds),
            clock,
            Vec::new(),
            RegistryOptions::default(),
        );
        registry.connect(A, "test");
        registry.connect(B, "test");
        Self { store, registry }
    }

    fn open(&self, connection: ConnectionId, path: &Path) -> OpenedWorkspace {
        self.registry
            .open(&cx(), connection, path)
            .unwrap_or_else(|error| panic!("open {} failed: {error:?}", path.display()))
    }

    fn resolve(&self, workspace: WorkspaceId) -> Result<WorkspaceDescription, DomainError> {
        self.registry.resolve(&cx(), workspace)
    }

    fn attachments(&self, workspace: WorkspaceId) -> u32 {
        self.registry.status(&cx(), workspace).unwrap().attachments
    }

    fn maintain(&self) -> MaintenanceReport {
        self.registry
            .maintain(&RequestContext::background())
            .expect("maintenance pass")
    }

    /// One read snapshot of the store.
    fn read<T>(&self, job: impl FnOnce(&dyn RegistryRead) -> StoreResult<T>) -> T {
        (&*self.store as &dyn RegistryStore)
            .view(&cx(), job)
            .expect("store read")
    }

    fn repository(&self, id: RepositoryId) -> RepositoryRecord {
        self.read(|r| r.repository(id))
            .expect("repository is stored")
    }

    fn stored_workspace(&self, id: WorkspaceId) -> Option<WorkspaceRecord> {
        self.read(|r| r.workspace(id))
    }

    fn workspace(&self, id: WorkspaceId) -> WorkspaceRecord {
        self.stored_workspace(id).expect("workspace is stored")
    }

    /// Every stored repository, through the store's ID-ordered pages.
    fn repositories(&self) -> Vec<RepositoryRecord> {
        let mut all: Vec<RepositoryRecord> = Vec::new();
        loop {
            let after = all.last().map(|r| r.id);
            let page = self.read(|r| r.repositories(after, PAGE));
            let done = page.len() < PAGE as usize;
            all.extend(page);
            if done {
                return all;
            }
        }
    }

    /// Every live workspace of every repository, through the store's pages. Each is also
    /// checked to be the only record, live or retired, of its directory incarnation, so a
    /// duplicate record cannot hide behind the live filter.
    fn live_workspaces(&self) -> Vec<WorkspaceRecord> {
        let mut all: Vec<WorkspaceRecord> = Vec::new();
        for repository in self.repositories() {
            let mut after = None;
            loop {
                let page = self.read(|r| r.live_workspaces_in(repository.id, after, PAGE));
                after = page.last().map(|w| w.id);
                let done = page.len() < PAGE as usize;
                all.extend(page);
                if done {
                    break;
                }
            }
        }
        for record in &all {
            assert_eq!(
                self.read(|r| r.workspaces_by_identity(record.repository, &record.identity)),
                vec![record.clone()],
                "one record for the directory of {}",
                record.root.display()
            );
        }
        all
    }

    /// (repositories, live workspaces) in the store.
    fn counts(&self) -> (usize, usize) {
        (self.repositories().len(), self.live_workspaces().len())
    }
}

fn nested_list(description: &WorkspaceDescription) -> Vec<(&str, NestedKind)> {
    description
        .nested
        .iter()
        .map(|n| (n.relative_root.as_str(), n.kind))
        .collect()
}

#[test]
fn real_unrelated_repositories_with_the_same_leaf_names_get_distinct_ids() {
    for_each_root("leaf", |scratch| {
        let one = init_repository(&scratch.join("one").join("app"));
        let two = init_repository(&scratch.join("two").join("app"));
        let daemon = Daemon::start(scratch);

        let a = daemon.open(A, &one).description;
        let b = daemon.open(A, &two.join("src")).description;

        assert_ne!(a.repository, b.repository);
        assert_ne!(a.workspace, b.workspace);
        assert_eq!((a.root.as_path(), b.root.as_path()), (&*one, &*two));
        assert_eq!(a.checkout_kind, CheckoutKind::Primary);
        assert_eq!(b.checkout_kind, CheckoutKind::Primary);
        assert_eq!(daemon.counts(), (2, 2));
    });
}

#[test]
fn real_external_linked_worktree_joins_its_repository_with_its_own_workspace() {
    for_each_root("linked", |scratch| {
        let primary = init_repository(&scratch.join("a").join("engine"));
        let external = scratch.join("b").join("engine-review");
        add_worktree(&primary, &external, "review");
        let daemon = Daemon::start(scratch);

        let main = daemon.open(A, &primary).description;
        let linked = daemon.open(B, &external.join("src")).description;

        assert_eq!(linked.repository, main.repository);
        assert_ne!(linked.workspace, main.workspace);
        assert_eq!(linked.checkout_kind, CheckoutKind::LinkedWorktree);
        assert_eq!(linked.root, external);
        assert_eq!(main.checkout_kind, CheckoutKind::Primary);
        assert_eq!(daemon.counts(), (1, 2));
        assert_eq!(daemon.repositories()[0].anchor, primary.join(".git"));
    });
}

#[test]
fn real_reopening_a_checkout_or_subdirectory_returns_the_same_workspace_and_resolved_root() {
    for_each_root("reopen", |scratch| {
        let repo = init_repository(&scratch.join("Repo"));
        let deep = repo.join("src").join("deep");
        fs::create_dir_all(&deep).unwrap();
        let daemon = Daemon::start(scratch);

        let first = daemon.open(A, &repo);
        let again = daemon.open(A, &repo);
        let from_deep = daemon.open(B, &deep);
        // Another spelling of the same subdirectory.
        let respelled = daemon.open(B, Path::new(&deep.to_string_lossy().to_lowercase()));

        for other in [&again, &from_deep, &respelled] {
            assert_eq!(other.description, first.description);
        }
        assert_eq!(first.description.root, repo);
        assert_eq!(from_deep.description.root, repo);
        let mut attachments = [
            first.attachment,
            again.attachment,
            from_deep.attachment,
            respelled.attachment,
        ]
        .map(|a| a.0);
        attachments.sort();
        attachments.windows(2).for_each(|w| assert_ne!(w[0], w[1]));
        assert_eq!(daemon.attachments(first.description.workspace), 4);
        assert_eq!(daemon.counts(), (1, 1));
    });
}

#[test]
fn real_release_twice_and_disconnect_leave_other_connections_attached() {
    for_each_root("release", |scratch| {
        let one = init_repository(&scratch.join("one"));
        let two = init_repository(&scratch.join("two"));
        let daemon = Daemon::start(scratch);
        let registry = &daemon.registry;

        let mine = daemon.open(A, &one);
        let theirs = daemon.open(B, &one);
        let ws = mine.description.workspace;
        assert_eq!(registry.release(ws, mine.attachment), Ok(true));
        assert_eq!(registry.release(ws, mine.attachment), Ok(false));
        assert_eq!(daemon.attachments(ws), 1);

        // Connection A holds three attachments over two workspaces; B keeps its own.
        daemon.open(A, &one);
        daemon.open(A, &one.join("src"));
        let other = daemon.open(A, &two).description.workspace;
        assert_eq!(daemon.attachments(ws), 3);
        assert_eq!(registry.disconnect(A), 3);
        assert_eq!(daemon.attachments(ws), 1);
        assert_eq!(daemon.attachments(other), 0);
        assert_eq!(registry.disconnect(A), 0);
        assert_eq!(registry.release(ws, theirs.attachment), Ok(true));
        assert_eq!(daemon.attachments(ws), 0);
        // A released workspace is still registered and resolvable.
        assert_eq!(daemon.resolve(ws).unwrap().root, one);
    });
}

#[test]
fn real_worktree_removed_and_added_at_the_same_path_gets_a_new_workspace() {
    for_each_root("recreate", |scratch| {
        let primary = init_repository(&scratch.join("main"));
        let path = scratch.join("wt");
        add_worktree(&primary, &path, "topic");
        let daemon = Daemon::start(scratch);
        let registry = &daemon.registry;
        let old = daemon.open(A, &path).description;

        git(&primary, &["worktree", "remove", &git_path(&path)]);
        assert_eq!(
            daemon.resolve(old.workspace),
            Err(DomainError::WorkspaceGone(old.workspace))
        );

        git(
            &primary,
            &["worktree", "add", "-q", &git_path(&path), "topic"],
        );
        let unopened = DomainError::WorkspaceReplaced {
            requested: old.workspace,
            current: None,
        };
        assert_eq!(daemon.resolve(old.workspace), Err(unopened.clone()));
        assert_eq!(registry.status(&cx(), old.workspace), Err(unopened));

        let new = daemon.open(A, &path).description;
        assert_ne!(new.workspace, old.workspace);
        assert_eq!(new.repository, old.repository);
        assert_eq!(new.root, path);
        assert_eq!(
            daemon.resolve(old.workspace),
            Err(DomainError::WorkspaceReplaced {
                requested: old.workspace,
                current: Some(new.workspace),
            })
        );
        assert_eq!(daemon.resolve(new.workspace), Ok(new.clone()));
        assert!(daemon.workspace(old.workspace).retired_at.is_some());
        assert!(daemon.workspace(new.workspace).is_live());
    });
}

#[test]
fn real_worktree_move_keeps_the_workspace_id_after_reopening() {
    for_each_root("move", |scratch| {
        let primary = init_repository(&scratch.join("main"));
        let from = scratch.join("wt-one");
        let to = scratch.join("moved").join("wt-two");
        add_worktree(&primary, &from, "topic");
        fs::create_dir_all(to.parent().unwrap()).unwrap();
        let daemon = Daemon::start(scratch);
        let before = daemon.open(A, &from).description;

        git(
            &primary,
            &["worktree", "move", &git_path(&from), &git_path(&to)],
        );
        assert_eq!(
            daemon.resolve(before.workspace),
            Err(DomainError::WorkspaceGone(before.workspace))
        );

        let after = daemon.open(A, &to.join("src")).description;
        assert_eq!(after.workspace, before.workspace);
        assert_eq!(after.repository, before.repository);
        assert_eq!(after.root, to);
        assert_eq!(daemon.resolve(before.workspace), Ok(after.clone()));
        let record = daemon.workspace(before.workspace);
        assert_eq!((record.root.as_path(), record.is_live()), (&*to, true));
        let live: Vec<WorkspaceId> = daemon.live_workspaces().iter().map(|w| w.id).collect();
        assert_eq!(
            live,
            vec![before.workspace],
            "the move created no second record"
        );
    });
}

#[test]
fn real_submodule_is_its_own_repository_with_the_superproject_as_parent() {
    for_each_root("submodule", |scratch| {
        let (superproject, submodule) = superproject_with_submodule(scratch);
        let daemon = Daemon::start(scratch);

        let sub = daemon.open(A, &submodule.join("src")).description;
        assert_eq!(sub.repository_kind, RepositoryKind::Git);
        assert_eq!(sub.checkout_kind, CheckoutKind::Submodule);
        assert_eq!(sub.root, submodule);

        let outer = daemon.open(A, &superproject).description;
        assert_ne!(outer.repository, sub.repository);
        assert_ne!(outer.workspace, sub.workspace);
        assert_eq!(outer.checkout_kind, CheckoutKind::Primary);
        assert_eq!(
            nested_list(&outer),
            vec![("libs/lib", NestedKind::Submodule)]
        );

        let sub_record = daemon.repository(sub.repository);
        assert_eq!(sub_record.parent, Some(outer.repository));
        assert_eq!(
            sub_record.anchor,
            superproject
                .join(".git")
                .join("modules")
                .join("libs")
                .join("lib")
        );
        assert_eq!(daemon.repository(outer.repository).parent, None);
        // The library the submodule was cloned from is never registered.
        assert_eq!(daemon.repositories().len(), 2);
    });
}

#[test]
fn real_nested_independent_repository_is_its_own_repository() {
    for_each_root("nested", |scratch| {
        let outer = init_repository(&scratch.join("outer"));
        let inner = init_repository(&outer.join("vendor").join("inner"));
        let daemon = Daemon::start(scratch);

        let nested = daemon.open(A, &inner.join("src")).description;
        let enclosing = daemon.open(A, &outer.join("vendor")).description;

        assert_eq!(nested.root, inner);
        assert_eq!(nested.checkout_kind, CheckoutKind::Primary);
        assert_eq!(enclosing.root, outer);
        assert_ne!(nested.repository, enclosing.repository);
        assert_ne!(nested.workspace, enclosing.workspace);
        assert_eq!(daemon.repository(nested.repository).parent, None);
        assert_eq!(
            daemon.repository(nested.repository).anchor,
            inner.join(".git")
        );
    });
}

#[test]
fn real_plain_directory_is_one_workspace_and_its_subdirectory_reuses_it() {
    for_each_root("plain", |scratch| {
        let plain = scratch.join("notes");
        let sub = plain.join("drafts").join("2026");
        fs::create_dir_all(&sub).unwrap();
        let daemon = Daemon::start(scratch);

        let root = daemon.open(A, &plain).description;
        let inner = daemon.open(B, &sub).description;

        assert_eq!(root.repository_kind, RepositoryKind::Plain);
        assert_eq!(root.checkout_kind, CheckoutKind::Plain);
        assert_eq!(root.root, plain);
        assert_eq!(inner, root);
        assert_eq!(daemon.attachments(root.workspace), 2);
        assert_eq!(daemon.counts(), (1, 1));
    });
}

#[test]
fn real_bare_repository_is_no_checkout_listing_its_worktrees() {
    for_each_root("bare", |scratch| {
        let seed = init_repository(&scratch.join("seed"));
        let bare = scratch.join("store.git");
        git(
            &scratch.path,
            &["clone", "-q", "--bare", &git_path(&seed), &git_path(&bare)],
        );
        let worktree = scratch.join("work");
        add_worktree(&bare, &worktree, "work");
        let daemon = Daemon::start(scratch);

        assert_eq!(
            daemon.registry.open(&cx(), A, &bare),
            Err(DomainError::InvalidRoot(ProbeError::NoCheckout {
                worktrees: vec![worktree.clone()],
            }))
        );
        assert_eq!(daemon.counts(), (0, 0));

        let linked = daemon.open(A, &worktree).description;
        assert_eq!(linked.checkout_kind, CheckoutKind::LinkedWorktree);
        assert_eq!(daemon.repository(linked.repository).anchor, bare);
    });
}

#[test]
fn real_restart_on_the_same_database_keeps_ids_and_nested_and_forgets_attachments() {
    for_each_root("restart", |scratch| {
        let (superproject, _) = superproject_with_submodule(scratch);
        let before = Daemon::start(scratch);
        let old = before.open(A, &superproject);
        assert_eq!(
            nested_list(&old.description),
            vec![("libs/lib", NestedKind::Submodule)]
        );
        // Drops the registry and the only store handle, closing the database.
        drop(before);

        let after = Daemon::start(scratch);
        let ws = old.description.workspace;
        assert_eq!(after.resolve(ws), Ok(old.description.clone()));
        assert_eq!(after.attachments(ws), 0);

        let new = after.open(B, &superproject);
        assert_eq!(new.description.repository, old.description.repository);
        assert_eq!(new.description.workspace, ws);
        assert_eq!(new.description, old.description);
        assert_ne!(new.attachment, old.attachment);
        assert_eq!(after.registry.release(ws, old.attachment), Ok(false));
        assert_eq!(after.attachments(ws), 1);
    });
}

#[test]
fn real_an_already_cancelled_open_registers_nothing_and_mints_no_attachment() {
    for_each_root("cancelled", |scratch| {
        let repo = init_repository(&scratch.join("app"));
        let daemon = Daemon::start(scratch);
        // A is connected, so the refusal below is the cancellation, not the connection.
        let cancelled = cancellable(Flag::raised());

        // A checkout never seen before: nothing reaches the database file.
        assert_eq!(
            daemon.registry.open(&cancelled, A, &repo),
            Err(DomainError::Cancelled)
        );
        let wire = dispatch(
            &daemon.registry,
            &cancelled,
            A,
            METHOD_OPEN,
            json!({ "root": repo.to_string_lossy() }),
        )
        .expect_err("a cancelled open fails on the wire too");
        assert_eq!(wire.data, ErrorData::Cancelled);
        assert_eq!(daemon.counts(), (0, 0));

        // A registered checkout: its record is not rewritten and A gains no attachment.
        let opened = daemon.open(B, &repo).description;
        let stored = daemon.workspace(opened.workspace);
        assert_eq!(
            daemon.registry.open(&cancelled, A, &repo.join("src")),
            Err(DomainError::Cancelled)
        );
        assert_eq!(daemon.workspace(opened.workspace), stored);
        assert_eq!(daemon.attachments(opened.workspace), 1);
        assert_eq!(daemon.registry.disconnect(A), 0);
        assert_eq!(daemon.counts(), (1, 1));
    });
}

#[test]
fn real_a_workspace_retired_by_recreation_is_pruned_after_retention_and_its_id_becomes_unknown() {
    for_each_root("prune", |scratch| {
        let primary = init_repository(&scratch.join("main"));
        let path = scratch.join("wt");
        add_worktree(&primary, &path, "topic");
        let daemon = Daemon::start(scratch);
        let main = daemon.open(A, &primary).description;
        let old = daemon.open(A, &path).description;
        git(&primary, &["worktree", "remove", &git_path(&path)]);
        git(
            &primary,
            &["worktree", "add", "-q", &git_path(&path), "topic"],
        );
        let new = daemon.open(A, &path).description;
        let retired_at = daemon
            .workspace(old.workspace)
            .retired_at
            .expect("opening the recreated checkout retired the old record");
        drop(daemon);

        // Control: a day short of the retention period, a pass prunes nothing and the record
        // and its precise error stay.
        let clock = ManualClock::starting_now();
        clock.set(later(retired_at, retention() - DAY));
        let daemon = Daemon::start_with_clock(scratch, clock.clone());
        assert_eq!(daemon.maintain(), MaintenanceReport::default());
        assert_eq!(
            daemon.resolve(old.workspace),
            Err(DomainError::WorkspaceReplaced {
                requested: old.workspace,
                current: Some(new.workspace),
            })
        );

        // A day past it. Construction, resolve and status do not prune; the pass does.
        clock.set(later(retired_at, retention() + DAY));
        drop(daemon);
        let daemon = Daemon::start_with_clock(scratch, clock.clone());
        assert!(daemon.resolve(old.workspace).is_err());
        assert!(daemon.stored_workspace(old.workspace).is_some());
        assert_eq!(
            daemon.maintain(),
            MaintenanceReport {
                retired: 0,
                pruned: vec![old.workspace],
                more: false,
            }
        );
        assert_eq!(daemon.stored_workspace(old.workspace), None);
        assert_eq!(
            daemon.resolve(old.workspace),
            Err(DomainError::UnknownWorkspace(old.workspace))
        );
        assert_eq!(
            daemon
                .registry
                .status(&cx(), old.workspace)
                .map(|s| s.description),
            Err(DomainError::UnknownWorkspace(old.workspace))
        );
        // The live workspaces and their repository are untouched.
        assert_eq!(daemon.resolve(new.workspace), Ok(new.clone()));
        assert_eq!(daemon.resolve(main.workspace), Ok(main.clone()));
        assert_eq!(new.repository, main.repository);
        assert_eq!(daemon.counts(), (1, 2));
        // Nothing is left to prune.
        assert_eq!(daemon.maintain(), MaintenanceReport::default());
    });
}

#[test]
fn real_a_removed_worktree_left_unopened_is_retired_by_maintenance_then_pruned_and_its_id_becomes_unknown()
 {
    for_each_root("retire", |scratch| {
        let primary = init_repository(&scratch.join("main"));
        let gone = scratch.join("wt-gone");
        let kept = scratch.join("wt-kept");
        add_worktree(&primary, &gone, "gone");
        add_worktree(&primary, &kept, "kept");
        let clock = ManualClock::starting_now();
        let opened_at = clock.now();
        let daemon = Daemon::start_with_clock(scratch, clock.clone());
        let main = daemon.open(A, &primary).description;
        let doomed = daemon.open(A, &gone);
        let other = daemon.open(B, &kept).description;
        // Its agent let it go.
        assert_eq!(
            daemon
                .registry
                .release(doomed.description.workspace, doomed.attachment),
            Ok(true)
        );
        let doomed = doomed.description;
        let repository = daemon.repository(main.repository);
        git(&primary, &["worktree", "remove", &git_path(&gone)]);

        // Control: gone, but opened within the retention period. The pass leaves it live.
        clock.set(later(opened_at, retention() - DAY));
        assert_eq!(daemon.maintain(), MaintenanceReport::default());
        assert!(daemon.workspace(doomed.workspace).is_live());
        assert_eq!(
            daemon.resolve(doomed.workspace),
            Err(DomainError::WorkspaceGone(doomed.workspace))
        );

        // Unopened past retention: retired, and still a precise error.
        clock.set(later(opened_at, retention() + DAY));
        let retired_at = clock.now();
        assert_eq!(
            daemon.maintain(),
            MaintenanceReport {
                retired: 1,
                pruned: Vec::new(),
                more: false,
            }
        );
        assert_eq!(
            daemon.workspace(doomed.workspace).retired_at,
            Some(retired_at)
        );
        assert_eq!(
            daemon.resolve(doomed.workspace),
            Err(DomainError::WorkspaceGone(doomed.workspace))
        );
        // The present checkouts were just as long unopened, and stay.
        assert_eq!(daemon.resolve(main.workspace), Ok(main.clone()));
        assert_eq!(daemon.resolve(other.workspace), Ok(other.clone()));

        // Control: retired for less than the retention period. Nothing is pruned.
        clock.set(later(retired_at, retention() - DAY));
        assert_eq!(daemon.maintain(), MaintenanceReport::default());
        assert!(daemon.stored_workspace(doomed.workspace).is_some());

        // Retired for longer than it: pruned, and its ID is unknown.
        clock.set(later(retired_at, retention() + DAY));
        assert_eq!(
            daemon.maintain(),
            MaintenanceReport {
                retired: 0,
                pruned: vec![doomed.workspace],
                more: false,
            }
        );
        assert_eq!(daemon.stored_workspace(doomed.workspace), None);
        assert_eq!(
            daemon.resolve(doomed.workspace),
            Err(DomainError::UnknownWorkspace(doomed.workspace))
        );

        // The repository and its other workspaces, with their attachments, are untouched.
        assert_eq!(daemon.repository(main.repository), repository);
        assert_eq!(daemon.resolve(main.workspace), Ok(main.clone()));
        assert_eq!(daemon.resolve(other.workspace), Ok(other.clone()));
        assert_eq!(daemon.attachments(main.workspace), 1);
        assert_eq!(daemon.attachments(other.workspace), 1);
        let mut live: Vec<WorkspaceId> = daemon.live_workspaces().iter().map(|w| w.id).collect();
        let mut expected = vec![main.workspace, other.workspace];
        live.sort_by_key(|id| id.0);
        expected.sort_by_key(|id| id.0);
        assert_eq!(live, expected);
        assert_eq!(daemon.counts(), (1, 2));
    });
}

#[test]
fn real_a_moved_worktree_retired_as_gone_is_revived_with_its_original_id_at_its_new_path() {
    for_each_root("revive", |scratch| {
        let primary = init_repository(&scratch.join("main"));
        let from = scratch.join("wt-one");
        let to = scratch.join("moved").join("wt-two");
        add_worktree(&primary, &from, "topic");
        fs::create_dir_all(to.parent().unwrap()).unwrap();
        let clock = ManualClock::starting_now();
        let opened_at = clock.now();
        let daemon = Daemon::start_with_clock(scratch, clock.clone());
        let before = daemon.open(A, &from).description;
        assert_eq!(daemon.registry.disconnect(A), 1);

        git(
            &primary,
            &["worktree", "move", &git_path(&from), &git_path(&to)],
        );
        clock.set(later(opened_at, retention() + DAY));
        assert_eq!(
            daemon.maintain(),
            MaintenanceReport {
                retired: 1,
                pruned: Vec::new(),
                more: false,
            }
        );
        assert!(daemon.workspace(before.workspace).retired_at.is_some());
        assert_eq!(
            daemon.resolve(before.workspace),
            Err(DomainError::WorkspaceGone(before.workspace))
        );

        daemon.registry.connect(A, "test");
        let after = daemon.open(A, &to.join("src")).description;
        assert_eq!(after.workspace, before.workspace);
        assert_eq!(after.repository, before.repository);
        assert_eq!(after.root, to);
        assert_eq!(daemon.resolve(before.workspace), Ok(after.clone()));
        let record = daemon.workspace(before.workspace);
        assert_eq!(
            (
                record.root.as_path(),
                record.retired_at,
                record.last_opened_at
            ),
            (&*to, None, clock.now())
        );
        let live: Vec<WorkspaceId> = daemon.live_workspaces().iter().map(|w| w.id).collect();
        assert_eq!(live, vec![before.workspace], "revived in place");
    });
}

#[test]
fn real_concurrent_opens_of_one_new_checkout_from_many_connections_register_it_once() {
    const THREADS: u64 = 16;
    for_each_root("stampede", |scratch| {
        let repo = init_repository(&scratch.join("shared"));
        let daemon = Daemon::start(scratch);
        let barrier = Barrier::new(THREADS as usize);
        let connections: Vec<ConnectionId> = (0..THREADS).map(|i| ConnectionId(100 + i)).collect();
        for connection in &connections {
            daemon.registry.connect(*connection, "test");
        }

        let opened: Vec<OpenedWorkspace> = thread::scope(|scope| {
            let handles: Vec<_> = connections
                .iter()
                .map(|&connection| {
                    let (daemon, barrier, repo) = (&daemon, &barrier, &repo);
                    scope.spawn(move || {
                        barrier.wait();
                        daemon.open(connection, &repo.join("src"))
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });

        let first = &opened[0].description;
        for other in &opened {
            assert_eq!(&other.description, first);
        }
        let mut attachments: Vec<u128> = opened.iter().map(|o| o.attachment.0).collect();
        attachments.sort();
        attachments.dedup();
        assert_eq!(attachments.len(), THREADS as usize);
        assert_eq!(daemon.attachments(first.workspace), THREADS as u32);
        assert_eq!(daemon.counts(), (1, 1));
    });
}

#[test]
fn real_disconnect_during_an_open_held_inside_git_leaves_no_attachment() {
    for_each_root("held", |scratch| {
        let repo = init_repository(&scratch.join("app"));
        let gated = GatedGit::new(scratch);
        let daemon = Daemon::start_with(scratch, Arc::new(SystemClock), gated.probe(scratch));

        let result = thread::scope(|scope| {
            let opening = scope.spawn(|| daemon.registry.open(&cx(), A, &repo));
            // A failed assertion below still releases the open, so the scope can end.
            let _release = OnDrop(Some(|| gated.open_gate()));
            wait_for_file(&gated.started());
            // The open is inside Git and holds nothing yet.
            assert_eq!(daemon.registry.disconnect(A), 0);
            gated.open_gate();
            opening.join().unwrap()
        });
        assert_eq!(result, Err(DomainError::Cancelled));

        // The durable record stays, as a later open would write it; no attachment does.
        let live = daemon.live_workspaces();
        assert_eq!(live.len(), 1);
        let workspace = live[0].id;
        assert_eq!(daemon.attachments(workspace), 0);
        assert_eq!(daemon.registry.disconnect(A), 0);

        // Reconnected, the same connection opens it through the same wrapper.
        daemon.registry.connect(A, "test");
        let reopened = daemon.open(A, &repo).description;
        assert_eq!(reopened.workspace, workspace);
        assert_eq!(daemon.attachments(workspace), 1);
        assert_eq!(daemon.counts(), (1, 1));
    });
}

#[test]
fn real_an_open_cancelled_while_git_runs_registers_nothing_and_leaves_no_git_process() {
    for_each_root("stopgit", |scratch| {
        let repo = init_repository(&scratch.join("app"));
        let gated = GatedGit::new(scratch);
        let daemon = Daemon::start_with(scratch, Arc::new(SystemClock), gated.probe(scratch));
        let flag = Arc::new(Flag::default());
        let request = cancellable(flag.clone());

        let result = thread::scope(|scope| {
            let opening = scope.spawn(|| daemon.registry.open(&request, A, &repo));
            // A failed assertion below still ends the open, so the scope can end.
            let _cancel = OnDrop(Some(|| flag.raise()));
            wait_for_file(&gated.started());
            // Control: the process query sees the held wrapper, so its later count of zero
            // means the tree was stopped.
            assert!(
                processes_mentioning(&gated.dir) > 0,
                "the process query did not see the held wrapper"
            );
            flag.raise();
            opening.join().unwrap()
        });
        assert_eq!(result, Err(DomainError::Cancelled));
        assert_eq!(daemon.counts(), (0, 0));
        assert_eq!(daemon.registry.disconnect(A), 0);
        // The gate never opened, so only the cancellation could have ended the wrapper.
        assert_tree_gone(&gated.dir);

        // Control: the same wrapper with its gate open lets an open through.
        gated.open_gate();
        daemon.registry.connect(A, "test");
        let opened = daemon.open(A, &repo).description;
        assert_eq!(opened.root, repo);
        assert_eq!(daemon.attachments(opened.workspace), 1);
        assert_eq!(daemon.counts(), (1, 1));
    });
}

#[test]
fn real_a_worktree_whose_git_file_points_nowhere_is_an_invalid_root_and_registers_nothing() {
    for_each_root("dangling", |scratch| {
        let worktree = scratch.join("wt");
        let inner = worktree.join("src");
        fs::create_dir_all(&inner).unwrap();
        fs::write(worktree.join(".git"), "gitdir: C:/does/not/exist/x\n").unwrap();
        // Control: the same shape without the `.git` file is a plain directory.
        let plain = scratch.join("plain").join("src");
        fs::create_dir_all(&plain).unwrap();
        let daemon = Daemon::start(scratch);

        match daemon.registry.open(&cx(), A, &inner) {
            Err(DomainError::InvalidRoot(ProbeError::Git(message))) => {
                assert!(!message.is_empty(), "empty Git message");
            }
            other => panic!("expected InvalidRoot(Git(..)), got {other:?}"),
        }
        assert_eq!(daemon.counts(), (0, 0));
        assert_eq!(daemon.registry.disconnect(A), 0);

        let control = daemon.open(B, &plain).description;
        assert_eq!(control.checkout_kind, CheckoutKind::Plain);
        assert_eq!(daemon.counts(), (1, 1));
    });
}

fn call(registry: &Registry, method: &str, params: Value) -> Value {
    dispatch(registry, &cx(), A, method, params)
        .unwrap_or_else(|error| panic!("{method} failed: {error:?}"))
}

fn id_field<'a>(value: &'a Value, field: &str, prefix: &str) -> &'a str {
    let id = value[field]
        .as_str()
        .unwrap_or_else(|| panic!("{field} is not a string in {value}"));
    assert!(
        id.len() == prefix.len() + 32 && id.starts_with(prefix),
        "{field} = {id:?}"
    );
    id
}

#[test]
fn real_wire_open_on_a_connection_that_never_connected_is_cancelled_before_git_runs() {
    for_each_root("unconnected", |scratch| {
        let repo = init_repository(&scratch.join("app"));
        let gated = GatedGit::new(scratch);
        gated.open_gate();
        let daemon = Daemon::start_with(scratch, Arc::new(SystemClock), gated.probe(scratch));
        let params = json!({ "root": repo.to_string_lossy() });

        let error = dispatch(&daemon.registry, &cx(), C, METHOD_OPEN, params.clone())
            .expect_err("an unconnected connection is refused");
        let wire = serde_json::to_value(&error).unwrap();
        assert_eq!(wire["code"], json!(-32000));
        assert!(wire["message"].is_string(), "{wire}");
        assert_eq!(wire["data"], json!({ "code": "cancelled" }));
        assert!(!gated.started().exists(), "git ran for a refused open");
        assert_eq!(daemon.counts(), (0, 0));

        // Control: once connected, the same call succeeds through the same wrapper.
        daemon.registry.connect(C, "test");
        let opened = dispatch(&daemon.registry, &cx(), C, METHOD_OPEN, params)
            .unwrap_or_else(|error| panic!("open failed: {error:?}"));
        assert!(gated.started().exists());
        let ws = id_field(&opened, "workspace_id", "ws_");
        let status = dispatch(
            &daemon.registry,
            &cx(),
            C,
            METHOD_STATUS,
            json!({ "workspace_id": ws }),
        )
        .unwrap();
        assert_eq!(status["attachments"], json!(1));
    });
}

#[test]
fn real_wire_dispatch_opens_status_and_releases_two_checkouts_on_one_connection() {
    for_each_root("wire", |scratch| {
        let one = init_repository(&scratch.join("one"));
        let two = init_repository(&scratch.join("two"));
        let review = scratch.join("review");
        add_worktree(&two, &review, "review");
        let daemon = Daemon::start(scratch);
        let registry = &daemon.registry;

        let mut opened = Vec::new();
        for (checkout, kind) in [(&one, "primary"), (&review, "linked_worktree")] {
            let response = call(
                registry,
                METHOD_OPEN,
                json!({ "root": checkout.join("src").to_string_lossy() }),
            );
            id_field(&response, "repository_id", "repo_");
            let ws = id_field(&response, "workspace_id", "ws_").to_owned();
            let att = id_field(&response, "attachment_id", "att_").to_owned();
            assert_eq!(response["root"], json!(checkout.to_string_lossy()));
            assert_eq!(response["checkout_kind"], json!(kind));

            let status = call(registry, METHOD_STATUS, json!({ "workspace_id": ws }));
            assert_eq!(status["workspace_id"], json!(ws));
            assert_eq!(status["root"], json!(checkout.to_string_lossy()));
            assert_eq!(status["attachments"], json!(1));
            opened.push((ws, att));
        }
        assert_ne!(opened[0].0, opened[1].0);

        for (ws, att) in &opened {
            let params = json!({ "workspace_id": ws, "attachment_id": att });
            assert_eq!(
                call(registry, METHOD_RELEASE, params.clone()),
                json!({ "released": true })
            );
            assert_eq!(
                call(registry, METHOD_RELEASE, params),
                json!({ "released": false })
            );
        }

        git(&two, &["worktree", "remove", &git_path(&review)]);
        git(
            &two,
            &["worktree", "add", "-q", &git_path(&review), "review"],
        );
        let old = &opened[1].0;
        let error = dispatch(
            registry,
            &cx(),
            A,
            METHOD_STATUS,
            json!({ "workspace_id": old }),
        )
        .expect_err("the old ID of a recreated checkout is refused");
        assert!(
            matches!(&error.data, ErrorData::WorkspaceReplaced(data) if data.current_workspace_id.is_none()),
            "{error:?}"
        );
        let wire = serde_json::to_value(&error).unwrap();
        assert_eq!(wire["code"], json!(-32000));
        assert!(wire["message"].is_string(), "{wire}");
        assert_eq!(
            wire["data"],
            json!({ "code": "workspace_replaced", "workspace_id": old })
        );

        let reopened = call(
            registry,
            METHOD_OPEN,
            json!({ "root": review.to_string_lossy() }),
        );
        let current = id_field(&reopened, "workspace_id", "ws_");
        assert_ne!(current, old);
        let error = dispatch(
            registry,
            &cx(),
            A,
            METHOD_STATUS,
            json!({ "workspace_id": old }),
        )
        .expect_err("still replaced");
        let wire = serde_json::to_value(&error).unwrap();
        assert_eq!(wire["code"], json!(-32000));
        assert_eq!(
            wire["data"],
            json!({
                "code": "workspace_replaced",
                "workspace_id": old,
                "current_workspace_id": current
            })
        );
        // The unaffected checkout still answers.
        let status = call(
            registry,
            METHOD_STATUS,
            json!({ "workspace_id": opened[0].0 }),
        );
        assert_eq!(status["root"], json!(one.to_string_lossy()));
    });
}
