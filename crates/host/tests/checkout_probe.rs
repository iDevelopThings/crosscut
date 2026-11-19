//! Probe and identity scenarios against real disposable Git repositories.
//!
//! Every scenario runs once per scratch root. `CROSSCUT_TEST_ROOTS` lists the roots as
//! semicolon-separated absolute directories; the default is the system temp directory.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crosscut_contracts::host::{CheckoutProbe, ProbeError, ProbedCheckout};
use crosscut_contracts::scope::{CheckoutKind, NestedKind, RepositoryKind};
use crosscut_host::GitCheckoutProbe;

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
            "cch-{scenario}-{}-{}-{nanos:x}",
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

    /// A probe that never discovers a repository above this scratch directory.
    fn probe(&self) -> GitCheckoutProbe {
        GitCheckoutProbe::new().with_ceiling_directories(vec![self.path.clone()])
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

/// A primary checkout with one commit.
fn init_repository(path: &Path) -> PathBuf {
    fs::create_dir_all(path).expect("create repository directory");
    git(path, &["init", "-q"]);
    fs::write(path.join("README.txt"), "fixture\n").expect("write file");
    git(path, &["add", "README.txt"]);
    git(path, &["commit", "-q", "-m", "initial"]);
    path.to_path_buf()
}

fn probe_ok(probe: &GitCheckoutProbe, path: &Path) -> ProbedCheckout {
    probe
        .probe(path)
        .unwrap_or_else(|error| panic!("probe {} failed: {error:?}", path.display()))
}

fn assert_canonical_form(path: &Path) {
    let text = path.to_string_lossy();
    assert!(!text.starts_with(r"\\?\"), "verbatim prefix in {text}");
    assert!(!text.ends_with('\\'), "trailing separator in {text}");
    assert!(!text.contains('/'), "forward slash in {text}");
}

#[test]
fn probe_primary_checkout_resolves_to_its_top_level_and_common_dir() {
    for_each_root("primary", |scratch| {
        let repo = init_repository(&scratch.join("app"));
        let probe = scratch.probe();
        let found = probe_ok(&probe, &repo);

        assert_eq!(found.repository_kind, RepositoryKind::Git);
        assert_eq!(found.checkout_kind, CheckoutKind::Primary);
        assert_eq!(found.root, repo);
        assert_eq!(found.repository_anchor, repo.join(".git"));
        assert_eq!(found.superproject_root, None);
        assert!(found.nested.is_empty());
        assert_eq!(probe.identity(&repo).unwrap(), Some(found.root_identity));
        assert_eq!(
            probe.identity(&repo.join(".git")).unwrap(),
            Some(found.repository_anchor_identity)
        );
        assert_ne!(found.root_identity, found.repository_anchor_identity);
        assert_canonical_form(&found.root);
        assert_canonical_form(&found.repository_anchor);
    });
}

#[test]
fn probe_subdirectory_resolves_upward_to_the_checkout_top_level() {
    for_each_root("subdir", |scratch| {
        let repo = init_repository(&scratch.join("app"));
        let deep = repo.join("src").join("deep");
        fs::create_dir_all(&deep).unwrap();
        let probe = scratch.probe();

        assert_eq!(probe_ok(&probe, &deep), probe_ok(&probe, &repo));
    });
}

#[test]
fn probe_inside_dot_git_directory_resolves_to_the_owning_checkout() {
    for_each_root("dotgit", |scratch| {
        let repo = init_repository(&scratch.join("app"));
        let probe = scratch.probe();

        assert_eq!(
            probe_ok(&probe, &repo.join(".git").join("refs")),
            probe_ok(&probe, &repo)
        );
    });
}

#[test]
fn probe_external_linked_worktree_shares_the_primary_repository_anchor() {
    for_each_root("linked", |scratch| {
        let primary = init_repository(&scratch.join("a").join("main"));
        let worktree = scratch.join("b").join("review");
        fs::create_dir_all(scratch.join("b")).unwrap();
        git(
            &primary,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "review",
                &git_path(&worktree),
            ],
        );
        let sub = worktree.join("nested").join("dir");
        fs::create_dir_all(&sub).unwrap();
        let probe = scratch.probe();

        let main = probe_ok(&probe, &primary);
        let linked = probe_ok(&probe, &worktree);
        assert_eq!(linked.repository_kind, RepositoryKind::Git);
        assert_eq!(linked.checkout_kind, CheckoutKind::LinkedWorktree);
        assert_eq!(linked.root, worktree);
        assert_eq!(linked.repository_anchor, primary.join(".git"));
        assert_eq!(linked.repository_anchor, main.repository_anchor);
        assert_eq!(
            linked.repository_anchor_identity,
            main.repository_anchor_identity
        );
        assert_ne!(linked.root_identity, main.root_identity);
        assert_eq!(linked.superproject_root, None);
        assert_eq!(probe_ok(&probe, &sub), linked);
    });
}

#[test]
fn probe_submodule_is_its_own_repository_anchored_under_git_modules() {
    for_each_root("submodule", |scratch| {
        let library = init_repository(&scratch.join("library"));
        let superproject = init_repository(&scratch.join("super"));
        git(
            &superproject,
            &["submodule", "add", "-q", &git_path(&library), "libs/lib"],
        );
        git(&superproject, &["commit", "-q", "-m", "add submodule"]);
        let checkout = superproject.join("libs").join("lib");
        let inner = checkout.join("inner");
        fs::create_dir_all(&inner).unwrap();
        let probe = scratch.probe();

        let found = probe_ok(&probe, &checkout);
        assert_eq!(found.repository_kind, RepositoryKind::Git);
        assert_eq!(found.checkout_kind, CheckoutKind::Submodule);
        assert_eq!(found.root, checkout);
        assert_eq!(
            found.repository_anchor,
            superproject
                .join(".git")
                .join("modules")
                .join("libs")
                .join("lib")
        );
        assert_eq!(
            found.superproject_root.as_deref(),
            Some(superproject.as_path())
        );
        assert_eq!(probe_ok(&probe, &inner), found);

        let outer = probe_ok(&probe, &superproject);
        assert_eq!(outer.checkout_kind, CheckoutKind::Primary);
        assert_ne!(
            outer.repository_anchor_identity,
            found.repository_anchor_identity
        );
        let source = probe_ok(&probe, &library);
        assert_ne!(
            source.repository_anchor_identity,
            found.repository_anchor_identity
        );
        let nested: Vec<(&str, NestedKind)> = outer
            .nested
            .iter()
            .map(|n| (n.relative_root.as_str(), n.kind))
            .collect();
        assert_eq!(nested, vec![("libs/lib", NestedKind::Submodule)]);
    });
}

#[test]
fn probe_nested_independent_repository_wins_over_the_enclosing_checkout() {
    for_each_root("nested", |scratch| {
        let outer = init_repository(&scratch.join("outer"));
        let inner = init_repository(&outer.join("vendor").join("inner"));
        let probe = scratch.probe();

        let found = probe_ok(&probe, &inner);
        assert_eq!(found.repository_kind, RepositoryKind::Git);
        assert_eq!(found.checkout_kind, CheckoutKind::Primary);
        assert_eq!(found.root, inner);
        assert_eq!(found.repository_anchor, inner.join(".git"));
        assert_eq!(found.superproject_root, None);

        let enclosing = probe_ok(&probe, &outer.join("vendor"));
        assert_eq!(enclosing.root, outer);
        assert!(
            enclosing.nested.is_empty(),
            "nested repositories are left to the walk"
        );
        assert_ne!(
            enclosing.repository_anchor_identity,
            found.repository_anchor_identity
        );
    });
}

#[test]
fn probe_plain_directory_without_git_resolves_to_the_requested_directory() {
    for_each_root("plain", |scratch| {
        let dir = scratch.join("plain").join("sub");
        fs::create_dir_all(&dir).unwrap();
        let probe = scratch.probe();

        let found = probe_ok(&probe, &dir);
        assert_eq!(found.repository_kind, RepositoryKind::Plain);
        assert_eq!(found.checkout_kind, CheckoutKind::Plain);
        assert_eq!(found.root, dir);
        assert_eq!(found.repository_anchor, dir);
        assert_eq!(found.root_identity, found.repository_anchor_identity);
        assert_eq!(probe.identity(&dir).unwrap(), Some(found.root_identity));
        assert_eq!(found.superproject_root, None);
        assert!(found.nested.is_empty());
    });
}

#[test]
fn probe_bare_repository_reports_no_checkout_listing_its_linked_worktrees() {
    for_each_root("bare", |scratch| {
        let seed = init_repository(&scratch.join("seed"));
        let bare = scratch.join("store.git");
        git(
            scratch.path.as_path(),
            &["clone", "-q", "--bare", &git_path(&seed), &git_path(&bare)],
        );
        let empty_bare = scratch.join("empty.git");
        git(
            scratch.path.as_path(),
            &["init", "-q", "--bare", &git_path(&empty_bare)],
        );
        let worktree = scratch.join("work");
        git(
            &bare,
            &["worktree", "add", "-q", "-b", "work", &git_path(&worktree)],
        );
        let probe = scratch.probe();

        let expected = ProbeError::NoCheckout {
            worktrees: vec![worktree.clone()],
        };
        assert_eq!(probe.probe(&bare), Err(expected.clone()));
        assert_eq!(probe.probe(&bare.join("refs")), Err(expected));
        assert_eq!(
            probe.probe(&empty_bare),
            Err(ProbeError::NoCheckout { worktrees: vec![] })
        );

        let linked = probe_ok(&probe, &worktree);
        assert_eq!(linked.checkout_kind, CheckoutKind::LinkedWorktree);
        assert_eq!(linked.repository_anchor, bare);
    });
}

#[test]
fn probe_rejects_relative_missing_and_file_paths() {
    for_each_root("invalid", |scratch| {
        let file = scratch.join("file.txt");
        fs::write(&file, "x").unwrap();
        let probe = scratch.probe();

        assert_eq!(
            probe.probe(Path::new(r"relative\dir")),
            Err(ProbeError::NotAbsolute)
        );
        assert_eq!(
            probe.probe(Path::new(r"\rooted\no\drive")),
            Err(ProbeError::NotAbsolute)
        );
        assert_eq!(
            probe.probe(&scratch.join("missing")),
            Err(ProbeError::NotFound)
        );
        assert_eq!(probe.probe(&file), Err(ProbeError::NotADirectory));
        assert_eq!(
            probe.identity(Path::new("relative")),
            Err(ProbeError::NotAbsolute)
        );
        assert_eq!(probe.identity(&file), Err(ProbeError::NotADirectory));
    });
}

#[test]
fn probe_distinguishes_unrelated_repositories_with_identical_leaf_names() {
    for_each_root("leaf", |scratch| {
        let one = init_repository(&scratch.join("one").join("app"));
        let two = init_repository(&scratch.join("two").join("app"));
        let probe = scratch.probe();

        let a = probe_ok(&probe, &one);
        let b = probe_ok(&probe, &two);
        assert_ne!(a.repository_anchor, b.repository_anchor);
        assert_ne!(a.repository_anchor_identity, b.repository_anchor_identity);
        assert_ne!(a.root_identity, b.root_identity);
    });
}

#[test]
fn root_identity_is_unchanged_by_branch_switch_and_worktree_move() {
    for_each_root("stable", |scratch| {
        let primary = init_repository(&scratch.join("main"));
        let first = scratch.join("wt-one");
        git(
            &primary,
            &["worktree", "add", "-q", "-b", "topic", &git_path(&first)],
        );
        let probe = scratch.probe();
        let primary_before = probe_ok(&probe, &primary).root_identity;
        let before = probe_ok(&probe, &first).root_identity;

        fs::write(first.join("topic.txt"), "topic\n").unwrap();
        git(&first, &["add", "topic.txt"]);
        git(&first, &["commit", "-q", "-m", "topic"]);
        git(&first, &["switch", "-q", "-c", "other", "main"]);
        git(&primary, &["switch", "-q", "-c", "side"]);
        git(&primary, &["switch", "-q", "main"]);
        assert_eq!(probe_ok(&probe, &first).root_identity, before);
        assert_eq!(probe_ok(&probe, &primary).root_identity, primary_before);

        let moved = scratch.join("wt-two");
        git(
            &primary,
            &["worktree", "move", &git_path(&first), &git_path(&moved)],
        );
        let after = probe_ok(&probe, &moved);
        assert_eq!(after.root, moved);
        assert_eq!(after.root_identity, before);
        assert_eq!(probe.identity(&first).unwrap(), None);
    });
}

#[test]
fn root_identity_changes_when_worktree_is_removed_and_added_at_the_same_path() {
    for_each_root("recreate", |scratch| {
        let primary = init_repository(&scratch.join("main"));
        let path = scratch.join("wt");
        git(
            &primary,
            &["worktree", "add", "-q", "-b", "topic", &git_path(&path)],
        );
        let probe = scratch.probe();
        let mut seen = vec![probe_ok(&probe, &path).root_identity];

        for cycle in 1..=3 {
            git(&primary, &["worktree", "remove", &git_path(&path)]);
            assert_eq!(probe.identity(&path).unwrap(), None);
            git(
                &primary,
                &["worktree", "add", "-q", &git_path(&path), "topic"],
            );
            let found = probe_ok(&probe, &path);
            assert_eq!(found.root, path);
            let previous = *seen.last().unwrap();
            eprintln!(
                "cycle {cycle}: file_id {:032x} -> {:032x}, created_ticks {} -> {}",
                previous.file_id,
                found.root_identity.file_id,
                previous.created_ticks,
                found.root_identity.created_ticks
            );
            assert!(
                !seen.contains(&found.root_identity),
                "recreated worktree reused an identity: {:?}",
                found.root_identity
            );
            assert_ne!(found.root_identity.file_id, previous.file_id);
            seen.push(found.root_identity);
        }
    });
}

#[test]
fn identity_returns_none_for_a_removed_directory() {
    for_each_root("gone", |scratch| {
        let dir = scratch.join("transient");
        fs::create_dir_all(&dir).unwrap();
        let probe = scratch.probe();

        let identity = probe.identity(&dir).unwrap().expect("directory exists");
        assert_ne!(identity.file_id, 0, "filesystem supplied a file ID");
        fs::remove_dir(&dir).unwrap();
        assert_eq!(probe.identity(&dir).unwrap(), None);
        assert_eq!(probe.probe(&dir), Err(ProbeError::NotFound));
    });
}

#[test]
fn probe_two_spellings_of_one_directory_give_equal_roots_and_identities() {
    for_each_root("spelling", |scratch| {
        let repo = init_repository(&scratch.join("MixedCase").join("Repo"));
        let sub = repo.join("Src");
        fs::create_dir_all(&sub).unwrap();
        let plain = scratch.join("PlainDir");
        fs::create_dir_all(&plain).unwrap();
        let junction = scratch.join("alias");
        let status = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junction)
            .arg(scratch.join("MixedCase"))
            .output()
            .expect("run mklink");
        assert!(status.status.success(), "mklink failed: {status:?}");
        let probe = scratch.probe();

        let canonical = probe_ok(&probe, &repo);
        let sub_identity = probe.identity(&sub).unwrap();
        let root_identity = Some(canonical.root_identity);
        let spellings = [
            (
                PathBuf::from(repo.to_string_lossy().to_lowercase()),
                root_identity,
            ),
            (
                PathBuf::from(repo.to_string_lossy().to_uppercase()),
                root_identity,
            ),
            (
                PathBuf::from(format!("{}\\", repo.display())),
                root_identity,
            ),
            (PathBuf::from(git_path(&repo)), root_identity),
            (junction.join("Repo"), root_identity),
            (
                PathBuf::from(sub.to_string_lossy().to_lowercase()),
                sub_identity,
            ),
            (junction.join("repo").join("src"), sub_identity),
        ];
        for (spelling, identity) in &spellings {
            assert_eq!(
                probe_ok(&probe, spelling),
                canonical,
                "spelling {}",
                spelling.display()
            );
            assert_eq!(
                probe.identity(spelling).unwrap(),
                *identity,
                "identity of {}",
                spelling.display()
            );
        }
        assert!(
            canonical
                .root
                .ends_with(Path::new("MixedCase").join("Repo"))
        );

        let plain_found = probe_ok(&probe, &plain);
        for spelling in [
            PathBuf::from(plain.to_string_lossy().to_lowercase()),
            PathBuf::from(format!("{}\\", plain.display())),
        ] {
            assert_eq!(probe_ok(&probe, &spelling), plain_found);
        }
        assert_eq!(plain_found.root, plain);

        fs::remove_dir(&junction).expect("remove junction without touching its target");
    });
}

#[test]
fn probe_without_git_executable_handles_plain_directories_and_refuses_repositories() {
    for_each_root("nogit", |scratch| {
        let repo = init_repository(&scratch.join("app"));
        let plain = scratch.join("plain");
        fs::create_dir_all(&plain).unwrap();
        let probe = scratch
            .probe()
            .with_git_executable(scratch.join("no-such-git.exe"));

        let found = probe_ok(&probe, &plain);
        assert_eq!(found.checkout_kind, CheckoutKind::Plain);
        assert_eq!(found.root, plain);
        match probe.probe(&repo) {
            Err(ProbeError::Git(message)) => assert!(message.contains("git"), "{message}"),
            other => panic!("expected a Git error, got {other:?}"),
        }
    });
}
