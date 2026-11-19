//! The workspace registry composed from its real parts: `GitCheckoutProbe` on real Git,
//! `RandomIds`, and `SqliteStore` on a database file. No test doubles.
//!
//! Every scenario runs once per scratch root. `CROSSCUT_TEST_ROOTS` lists the roots as
//! semicolon-separated absolute directories; the default is the system temp directory.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crosscut_contracts::error::DomainError;
use crosscut_contracts::host::ProbeError;
use crosscut_contracts::scope::{
    CheckoutKind, ConnectionId, NestedKind, RepositoryId, RepositoryKind, WorkspaceId,
};
use crosscut_contracts::store::{RegistryStore, RepositoryRecord};
use crosscut_contracts::workspace::{OpenedWorkspace, WorkspaceDescription, WorkspaceLifecycle};
use crosscut_host::{GitCheckoutProbe, RandomIds};
use crosscut_protocol::{ErrorCode, METHOD_OPEN, METHOD_RELEASE, METHOD_STATUS, dispatch};
use crosscut_service::registry::Registry;
use crosscut_sqlite::SqliteStore;
use serde_json::{Value, json};

const A: ConnectionId = ConnectionId(1);
const B: ConnectionId = ConnectionId(2);

fn scratch_roots() -> Vec<PathBuf> {
    let roots: Vec<PathBuf> = match env::var("CROSSCUT_TEST_ROOTS") {
        Ok(value) if !value.trim().is_empty() => value
            .split(';')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .map(PathBuf::from)
            .collect(),
        _ => vec![env::temp_dir()],
    };
    for root in &roots {
        assert!(
            root.is_absolute(),
            "scratch root {} is not absolute",
            root.display()
        );
        fs::create_dir_all(root).expect("create scratch root");
    }
    roots
}

/// A uniquely named directory removed on drop, including after a failed assertion.
struct Scratch {
    path: PathBuf,
}

impl Scratch {
    fn new(root: &Path, scenario: &str) -> Self {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        let name = format!(
            "ccd-{scenario}-{}-{}-{nanos:x}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        let path = root.join(name);
        fs::create_dir_all(&path).expect("create scratch directory");
        let path = dunce::canonicalize(&path).expect("canonical scratch directory");
        Self { path }
    }

    fn join(&self, relative: &str) -> PathBuf {
        self.path.join(relative)
    }

    fn database(&self) -> PathBuf {
        self.path.join("registry.db")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Err(error) = remove_tree(&self.path) {
            eprintln!("could not remove {}: {error}", self.path.display());
        }
    }
}

fn remove_tree(path: &Path) -> std::io::Result<()> {
    if fs::remove_dir_all(path).is_ok() || !path.exists() {
        return Ok(());
    }
    // Git writes read-only object files; clear the flag and retry.
    clear_read_only(path);
    fs::remove_dir_all(path)
}

fn clear_read_only(path: &Path) {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return;
    };
    if metadata.is_dir()
        && !metadata.file_type().is_symlink()
        && let Ok(entries) = fs::read_dir(path)
    {
        for entry in entries.flatten() {
            clear_read_only(&entry.path());
        }
    }
    let mut permissions = metadata.permissions();
    if permissions.readonly() {
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        let _ = fs::set_permissions(path, permissions);
    }
}

/// The daemon's registry composition over one scratch directory.
struct Daemon {
    store: Arc<SqliteStore>,
    registry: Registry,
}

impl Daemon {
    /// Opens (or reopens, after a simulated restart) the scratch database.
    fn start(scratch: &Scratch) -> Self {
        let store = Arc::new(SqliteStore::open(&scratch.database()).expect("open the store"));
        // The ceiling keeps discovery from climbing out of the scratch directory, for example
        // into the Crosscut checkout when the scratch root is under `target\`.
        let probe = GitCheckoutProbe::new().with_ceiling_directories(vec![scratch.path.clone()]);
        let registry = Registry::new(
            Arc::new(probe),
            store.clone(),
            Arc::new(RandomIds),
            Vec::new(),
        )
        .expect("load the registry");
        Self { store, registry }
    }

    fn open(&self, connection: ConnectionId, path: &Path) -> OpenedWorkspace {
        self.registry
            .open(connection, path)
            .unwrap_or_else(|error| panic!("open {} failed: {error:?}", path.display()))
    }

    fn attachments(&self, workspace: WorkspaceId) -> u32 {
        self.registry.status(workspace).unwrap().attachments
    }

    fn repository(&self, id: RepositoryId) -> RepositoryRecord {
        self.store
            .load()
            .unwrap()
            .repositories
            .into_iter()
            .find(|r| r.id == id)
            .expect("repository is stored")
    }
}

fn for_each_root(scenario: &str, run: impl Fn(&Scratch)) {
    for root in scratch_roots() {
        eprintln!("{scenario}: scratch root {}", root.display());
        let scratch = Scratch::new(&root, scenario);
        run(&scratch);
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let mut command = Command::new("git");
    command.arg("-C").arg(dir);
    for setting in [
        "user.name=Crosscut test",
        "user.email=test@localhost",
        "commit.gpgSign=false",
        "init.defaultBranch=main",
        "protocol.file.allow=always",
        "core.autocrlf=false",
    ] {
        command.args(["-c", setting]);
    }
    for name in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_CEILING_DIRECTORIES",
    ] {
        command.env_remove(name);
    }
    let output = command.args(args).output().expect("run git");
    assert!(
        output.status.success(),
        "git {args:?} in {} failed: {}",
        dir.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn git_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// A primary checkout with one commit of `README.txt` and `src/lib.txt`.
fn init_repository(path: &Path) -> PathBuf {
    fs::create_dir_all(path.join("src")).expect("create repository directory");
    git(path, &["init", "-q"]);
    fs::write(path.join("README.txt"), "fixture\n").expect("write file");
    fs::write(path.join("src").join("lib.txt"), "lib\n").expect("write file");
    git(path, &["add", "README.txt", "src/lib.txt"]);
    git(path, &["commit", "-q", "-m", "initial"]);
    path.to_path_buf()
}

/// A linked worktree of `primary` on a new branch.
fn add_worktree(primary: &Path, path: &Path, branch: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    git(
        primary,
        &["worktree", "add", "-q", "-b", branch, &git_path(path)],
    );
}

/// `super/libs/lib` is a submodule cloned from `library`.
fn superproject_with_submodule(scratch: &Scratch) -> (PathBuf, PathBuf) {
    let library = init_repository(&scratch.join("library"));
    let superproject = init_repository(&scratch.join("super"));
    git(
        &superproject,
        &["submodule", "add", "-q", &git_path(&library), "libs/lib"],
    );
    git(&superproject, &["commit", "-q", "-m", "add submodule"]);
    let submodule = superproject.join("libs").join("lib");
    (superproject, submodule)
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
        let stored = daemon.store.load().unwrap();
        assert_eq!((stored.repositories.len(), stored.workspaces.len()), (2, 2));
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
        let stored = daemon.store.load().unwrap();
        assert_eq!((stored.repositories.len(), stored.workspaces.len()), (1, 2));
        assert_eq!(stored.repositories[0].anchor, primary.join(".git"));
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
        assert_eq!(daemon.store.load().unwrap().workspaces.len(), 1);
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
        assert_eq!(registry.resolve(ws).unwrap().root, one);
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
            registry.resolve(old.workspace),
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
        assert_eq!(registry.resolve(old.workspace), Err(unopened.clone()));
        assert_eq!(registry.status(old.workspace), Err(unopened));

        let new = daemon.open(A, &path).description;
        assert_ne!(new.workspace, old.workspace);
        assert_eq!(new.repository, old.repository);
        assert_eq!(new.root, path);
        assert_eq!(
            registry.resolve(old.workspace),
            Err(DomainError::WorkspaceReplaced {
                requested: old.workspace,
                current: Some(new.workspace),
            })
        );
        assert_eq!(registry.resolve(new.workspace), Ok(new.clone()));
        let stored = daemon.store.load().unwrap();
        assert!(
            stored
                .workspaces
                .iter()
                .any(|w| w.id == old.workspace && w.retired)
        );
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
        let registry = &daemon.registry;
        let before = daemon.open(A, &from).description;

        git(
            &primary,
            &["worktree", "move", &git_path(&from), &git_path(&to)],
        );
        assert_eq!(
            registry.resolve(before.workspace),
            Err(DomainError::WorkspaceGone(before.workspace))
        );

        let after = daemon.open(A, &to.join("src")).description;
        assert_eq!(after.workspace, before.workspace);
        assert_eq!(after.repository, before.repository);
        assert_eq!(after.root, to);
        assert_eq!(registry.resolve(before.workspace), Ok(after.clone()));
        let stored = daemon.store.load().unwrap();
        let record = stored
            .workspaces
            .iter()
            .find(|w| w.id == before.workspace)
            .unwrap();
        assert_eq!((record.root.as_path(), record.retired), (&*to, false));
        assert_eq!(
            stored.workspaces.len(),
            1,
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
        assert_eq!(daemon.store.load().unwrap().repositories.len(), 2);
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
        let stored = daemon.store.load().unwrap();
        assert_eq!((stored.repositories.len(), stored.workspaces.len()), (1, 1));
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
        git(
            &bare,
            &["worktree", "add", "-q", "-b", "work", &git_path(&worktree)],
        );
        let daemon = Daemon::start(scratch);

        assert_eq!(
            daemon.registry.open(A, &bare),
            Err(DomainError::InvalidRoot(ProbeError::NoCheckout {
                worktrees: vec![worktree.clone()],
            }))
        );
        assert!(daemon.store.load().unwrap().workspaces.is_empty());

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
        assert_eq!(after.registry.resolve(ws), Ok(old.description.clone()));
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

fn call(registry: &Registry, method: &str, params: Value) -> Value {
    dispatch(registry, A, method, params)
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
        let error = dispatch(registry, A, METHOD_STATUS, json!({ "workspace_id": old }))
            .expect_err("the old ID of a recreated checkout is refused");
        assert_eq!(error.code, ErrorCode::WorkspaceReplaced);
        let wire = serde_json::to_value(&error).unwrap();
        assert_eq!(wire["code"], json!("workspace_replaced"));
        assert_eq!(wire["data"], json!({ "workspace_id": old }));

        let reopened = call(
            registry,
            METHOD_OPEN,
            json!({ "root": review.to_string_lossy() }),
        );
        let current = id_field(&reopened, "workspace_id", "ws_");
        assert_ne!(current, old);
        let error = dispatch(registry, A, METHOD_STATUS, json!({ "workspace_id": old }))
            .expect_err("still replaced");
        assert_eq!(
            serde_json::to_value(&error).unwrap()["data"],
            json!({ "workspace_id": old, "current_workspace_id": current })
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
