//! Probe and identity scenarios against real disposable Git repositories, plus fake `git`
//! executables for interruption and for failures Git's text does not explain.
//!
//! Every scenario runs once per scratch root. `CROSSCUT_TEST_ROOTS` lists the roots as
//! semicolon-separated absolute directories; the default is the system temp directory.

#[path = "../../../tests/support/git_scratch.rs"]
mod git_scratch;

use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::thread;
use std::time::{Duration, Instant};

use crosscut_contracts::host::{CheckoutProbe, ProbeError, ProbedCheckout};
use crosscut_contracts::resource::{CancelSignal, Interruption, RequestContext};
use crosscut_contracts::scope::{CheckoutKind, NestedKind, RepositoryKind};
use crosscut_host::GitCheckoutProbe;
use git_scratch::{
    Scratch, add_worktree, for_each_root, git, git_path, init_repository,
    superproject_with_submodule,
};

impl Scratch {
    /// A probe that never discovers a repository above this scratch directory.
    fn probe(&self) -> GitCheckoutProbe {
        GitCheckoutProbe::new().with_ceiling_directories(vec![self.path.clone()])
    }
}

fn cx() -> RequestContext {
    RequestContext::interactive()
}

fn probe_ok(probe: &GitCheckoutProbe, path: &Path) -> ProbedCheckout {
    probe
        .probe(&cx(), path)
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
        add_worktree(&primary, &worktree, "review");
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
        let (superproject, checkout) = superproject_with_submodule(scratch);
        let library = scratch.join("library");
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
        add_worktree(&bare, &worktree, "work");
        let probe = scratch.probe();

        let expected = ProbeError::NoCheckout {
            worktrees: vec![worktree.clone()],
        };
        assert_eq!(probe.probe(&cx(), &bare), Err(expected.clone()));
        assert_eq!(probe.probe(&cx(), &bare.join("refs")), Err(expected));
        assert_eq!(
            probe.probe(&cx(), &empty_bare),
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
            probe.probe(&cx(), Path::new(r"relative\dir")),
            Err(ProbeError::NotAbsolute)
        );
        assert_eq!(
            probe.probe(&cx(), Path::new(r"\rooted\no\drive")),
            Err(ProbeError::NotAbsolute)
        );
        assert_eq!(
            probe.probe(&cx(), &scratch.join("missing")),
            Err(ProbeError::NotFound)
        );
        assert_eq!(probe.probe(&cx(), &file), Err(ProbeError::NotADirectory));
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
        add_worktree(&primary, &first, "topic");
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
        add_worktree(&primary, &path, "topic");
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
        assert_eq!(probe.probe(&cx(), &dir), Err(ProbeError::NotFound));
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
        match probe.probe(&cx(), &repo) {
            Err(ProbeError::Git(message)) => assert!(message.contains("git"), "{message}"),
            other => panic!("expected a Git error, got {other:?}"),
        }
    });
}

// --- fake `git` executables ---

/// Writes a batch file standing in for `git` into a fresh directory of its own.
fn fake_git(scratch: &Scratch, name: &str, body: &str) -> (PathBuf, PathBuf) {
    let dir = scratch.join(name);
    fs::create_dir_all(&dir).unwrap();
    let script = dir.join("git.cmd");
    fs::write(&script, format!("@echo off\r\n{body}\r\n")).unwrap();
    (dir, script)
}

/// A `git` that records its start, then waits in a grandchild that also holds the output pipes
/// and records when it is running. Only a tree-wide kill stops it early.
fn sleeping_git(scratch: &Scratch) -> (PathBuf, PathBuf) {
    fake_git(
        scratch,
        "sleeping-git",
        "echo started>\"%~dp0started.txt\"\r\n\
         powershell.exe -NoProfile -NonInteractive -Command \
         \"Set-Content -LiteralPath '%~dp0sleeping.txt' -Value x; Start-Sleep -Seconds 60\"",
    )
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

/// The fake `git` and everything it started are gone. Termination is asynchronous, so allow a
/// moment, far less than the 60 seconds a surviving sleeper would take.
fn assert_tree_gone(dir: &Path) {
    let give_up = Instant::now() + Duration::from_secs(5);
    loop {
        let left = processes_mentioning(dir);
        if left == 0 {
            return;
        }
        assert!(
            Instant::now() < give_up,
            "{left} processes of the fake git survived"
        );
        thread::sleep(Duration::from_millis(100));
    }
}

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

/// Cancellation raised from another thread.
#[derive(Default)]
struct Flag(AtomicBool);

impl CancelSignal for Flag {
    fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    fn cancelled(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(std::future::poll_fn(|context: &mut Context<'_>| {
            if self.is_cancelled() {
                Poll::Ready(())
            } else {
                context.waker().wake_by_ref();
                Poll::Pending
            }
        }))
    }
}

fn with_deadline(deadline: Instant) -> RequestContext {
    RequestContext {
        deadline: Some(deadline),
        ..RequestContext::interactive()
    }
}

#[test]
fn probe_refuses_a_worktree_whose_git_file_points_nowhere() {
    for_each_root("dangling", |scratch| {
        // A linked worktree whose administrative directory was pruned or moved. Real Git says
        // "not a git repository" here, yet the `.git` file marks a repository, not a plain tree.
        let worktree = scratch.join("wt");
        let inner = worktree.join("src");
        fs::create_dir_all(&inner).unwrap();
        fs::write(
            worktree.join(".git"),
            "gitdir: C:/does/not/exist/crosscut-pruned-worktree\n",
        )
        .unwrap();
        let probe = scratch.probe();

        for dir in [&worktree, &inner] {
            match probe.probe(&cx(), dir) {
                Err(ProbeError::Git(message)) => {
                    assert!(!message.is_empty(), "{}: empty message", dir.display());
                }
                other => panic!("{}: expected a Git error, got {other:?}", dir.display()),
            }
        }
    });
}

#[test]
fn probe_with_a_passed_deadline_or_raised_cancel_starts_no_git() {
    for_each_root("expired", |scratch| {
        let (dir, script) = sleeping_git(scratch);
        let probe = scratch.probe().with_git_executable(&script);
        let target = scratch.join("target");
        fs::create_dir_all(&target).unwrap();

        let started = Instant::now();
        assert_eq!(
            probe.probe(&with_deadline(Instant::now()), &target),
            Err(ProbeError::Interrupted(Interruption::DeadlineExceeded))
        );
        let flag = Arc::new(Flag::default());
        flag.0.store(true, Ordering::SeqCst);
        let cancelled = RequestContext {
            cancel: flag,
            ..RequestContext::interactive()
        };
        assert_eq!(
            probe.probe(&cancelled, &target),
            Err(ProbeError::Interrupted(Interruption::Cancelled))
        );
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(!dir.join("started.txt").exists(), "git was started");
    });
}

#[test]
fn probe_stops_git_and_its_descendants_when_the_deadline_passes_mid_call() {
    for_each_root("deadline", |scratch| {
        let (dir, script) = sleeping_git(scratch);
        let probe = scratch.probe().with_git_executable(&script);
        let target = scratch.join("target");
        fs::create_dir_all(&target).unwrap();

        let budget = Duration::from_millis(1500);
        let started = Instant::now();
        let result = probe.probe(&with_deadline(started + budget), &target);
        let elapsed = started.elapsed();

        assert_eq!(
            result,
            Err(ProbeError::Interrupted(Interruption::DeadlineExceeded))
        );
        assert!(dir.join("started.txt").exists(), "git never started");
        assert!(
            elapsed >= budget,
            "returned before the deadline: {elapsed:?}"
        );
        assert!(
            elapsed < budget + Duration::from_secs(2),
            "returned late: {elapsed:?}"
        );
        assert_tree_gone(&dir);
    });
}

#[test]
fn probe_without_a_deadline_stops_git_and_its_descendants_at_its_own_time_limit() {
    for_each_root("timeout", |scratch| {
        let (dir, script) = sleeping_git(scratch);
        let limit = Duration::from_millis(1500);
        let probe = scratch
            .probe()
            .with_git_executable(&script)
            .with_git_timeout(limit);
        let target = scratch.join("target");
        fs::create_dir_all(&target).unwrap();

        let started = Instant::now();
        // No deadline and no cancellation: only the probe's own limit can stop Git.
        let result = probe.probe(&RequestContext::interactive(), &target);
        let elapsed = started.elapsed();

        assert_eq!(
            result,
            Err(ProbeError::Interrupted(Interruption::DeadlineExceeded))
        );
        assert!(dir.join("started.txt").exists(), "git never started");
        assert!(elapsed >= limit, "returned before the limit: {elapsed:?}");
        assert!(
            elapsed < limit + Duration::from_secs(2),
            "returned late: {elapsed:?}"
        );
        assert_tree_gone(&dir);
    });
}

#[test]
fn probe_stops_git_and_its_descendants_when_cancelled_from_another_thread() {
    for_each_root("cancel", |scratch| {
        let (dir, script) = sleeping_git(scratch);
        let probe = scratch.probe().with_git_executable(&script);
        let target = scratch.join("target");
        fs::create_dir_all(&target).unwrap();
        let flag = Arc::new(Flag::default());
        let cx = RequestContext {
            cancel: flag.clone(),
            ..RequestContext::interactive()
        };

        let sleeping = dir.join("sleeping.txt");
        let (result, after_cancel) = thread::scope(|scope| {
            let canceller = scope.spawn(|| {
                // Cancel once the grandchild holding the pipes is running.
                wait_for_file(&sleeping);
                flag.0.store(true, Ordering::SeqCst);
                Instant::now()
            });
            let result = probe.probe(&cx, &target);
            let returned = Instant::now();
            let cancelled_at = canceller.join().unwrap();
            (result, returned.saturating_duration_since(cancelled_at))
        });

        assert_eq!(
            result,
            Err(ProbeError::Interrupted(Interruption::Cancelled))
        );
        assert!(
            after_cancel < Duration::from_secs(2),
            "returned {after_cancel:?} after cancellation"
        );
        assert_tree_gone(&dir);
    });
}

#[test]
fn probe_drains_large_output_on_both_pipes_without_deadlock() {
    for_each_root("flood", |scratch| {
        // Stderr first: a reader that took stdout before stderr would wait forever.
        let (dir, script) = fake_git(
            scratch,
            "flooding-git",
            "type \"%~dp0big.txt\" 1>&2\r\ntype \"%~dp0big.txt\"\r\nexit /b 1",
        );
        let line = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcde\r\n";
        fs::write(dir.join("big.txt"), line.repeat(16 * 1024)).unwrap();
        let probe = scratch.probe().with_git_executable(&script);
        let plain = scratch.join("plain");
        fs::create_dir_all(&plain).unwrap();

        // The deadline turns a deadlock into a failure instead of a hang.
        let cx = with_deadline(Instant::now() + Duration::from_secs(60));
        let found = probe
            .probe(&cx, &plain)
            .unwrap_or_else(|error| panic!("probe failed: {error:?}"));
        assert_eq!(found.checkout_kind, CheckoutKind::Plain);
    });
}

#[test]
fn probe_decides_plain_by_markers_when_git_fails_with_unfamiliar_text() {
    for_each_root("foreign", |scratch| {
        let repo = init_repository(&scratch.join("app"));
        let bare_like = scratch.join("store");
        fs::create_dir_all(bare_like.join("objects")).unwrap();
        fs::write(bare_like.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        let plain = scratch.join("plain").join("sub");
        fs::create_dir_all(&plain).unwrap();
        // Unfamiliar wording, and the English wording that once meant "plain": neither decides.
        for (name, refusal) in [
            ("foreign-git", "toy-locale words for a refusal"),
            ("english-git", "not a git repository"),
        ] {
            let (_, script) = fake_git(
                scratch,
                name,
                &format!("echo fatal: {refusal} 1>&2\r\nexit /b 128"),
            );
            let probe = scratch.probe().with_git_executable(&script);

            let found = probe_ok(&probe, &plain);
            assert_eq!(found.checkout_kind, CheckoutKind::Plain);
            assert_eq!(found.root, plain);

            for marked in [repo.join("src"), bare_like.clone()] {
                match probe.probe(&cx(), &marked) {
                    Err(ProbeError::Git(message)) => {
                        assert!(message.contains(refusal), "{}: {message}", marked.display())
                    }
                    other => panic!("{}: expected a Git error, got {other:?}", marked.display()),
                }
            }
        }
    });
}
