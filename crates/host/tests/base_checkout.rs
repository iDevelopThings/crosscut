//! Base checkouts against real disposable Git repositories, with preparation steps run as real
//! processes through the job-backed process host.
//!
//! The process host is wrapped to count the steps it starts and, where a test needs two
//! acquisitions to meet one preparation, to hold each step before it starts until the test
//! opens a gate. Every step still runs as a real `cmd.exe` in a job of its own.
//!
//! Every scenario runs once per scratch root. `CROSSCUT_TEST_ROOTS` lists the roots as
//! semicolon-separated absolute directories; the default is the system temp directory.

#[path = "../../../tests/support/git_scratch.rs"]
#[allow(dead_code)] // This includer has no use for the repository fixtures.
mod git_scratch;

use std::collections::BTreeMap;
use std::fs;
use std::future::Future;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::{Duration, Instant};

use crosscut_contracts::BoxFuture;
use crosscut_contracts::error::DomainError;
use crosscut_contracts::host::{BaseCheckoutRequest, BaseCheckouts};
use crosscut_contracts::resource::{
    CancelSignal, ManagedProcess, ProcessHost, ProcessSpec, RequestContext,
};
use crosscut_contracts::revision::TreeId;
use crosscut_contracts::scope::RepositoryId;
use crosscut_contracts::semantic::{BaseCheckoutSpec, CopiedFile, PrepareStep, StepFiles};
use crosscut_contracts::settings::WalkSettings;
use crosscut_contracts::source::WorkspacePath;
use crosscut_contracts::walk::{Selection, SourceReader, TreeEvent, TreeWalker};
use crosscut_host::{
    BaseCheckoutOptions, BaseCheckoutStore, CheckoutWalker, GitSourceReader, JobProcessHost,
};
use git_scratch::{Scratch, for_each_root, git, git_path};
use tokio::sync::{Notify, watch};

/// The real host, counting the steps it is asked to start and holding each until the gate opens.
struct Counting {
    real: JobProcessHost,
    spawned: AtomicUsize,
    gate: watch::Sender<bool>,
    /// Every process started, held so that only the store's own kill ends one early.
    started: Mutex<Vec<Arc<dyn ManagedProcess>>>,
}

impl Counting {
    fn new(open: bool) -> Arc<Self> {
        Arc::new(Self {
            real: JobProcessHost::new(),
            spawned: AtomicUsize::new(0),
            gate: watch::channel(open).0,
            started: Mutex::new(Vec::new()),
        })
    }

    fn spawned(&self) -> usize {
        self.spawned.load(Ordering::SeqCst)
    }

    fn open(&self) {
        self.gate.send_replace(true);
    }
}

impl ProcessHost for Counting {
    fn spawn<'a>(
        &'a self,
        cx: &'a RequestContext,
        spec: ProcessSpec,
    ) -> BoxFuture<'a, Result<Arc<dyn ManagedProcess>, DomainError>> {
        Box::pin(async move {
            self.spawned.fetch_add(1, Ordering::SeqCst);
            let mut gate = self.gate.subscribe();
            while !*gate.borrow_and_update() {
                tokio::select! {
                    changed = gate.changed() => changed.unwrap(),
                    () = cx.cancel.cancelled() => return Err(DomainError::Cancelled),
                }
            }
            let process = self.real.spawn(cx, spec).await?;
            self.started.lock().unwrap().push(process.clone());
            Ok(process)
        })
    }

    fn bundled_program(&self, _: &Path) -> Option<PathBuf> {
        None
    }
}

/// A cancellation the test fires.
#[derive(Default)]
struct Cancel {
    set: AtomicBool,
    notify: Notify,
}

impl Cancel {
    fn fire(&self) {
        self.set.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }
}

impl CancelSignal for Cancel {
    fn is_cancelled(&self) -> bool {
        self.set.load(Ordering::SeqCst)
    }

    fn cancelled(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            loop {
                let notified = self.notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.is_cancelled() {
                    return;
                }
                notified.await;
            }
        })
    }
}

fn cancellable() -> (RequestContext, Arc<Cancel>) {
    let cancel = Arc::new(Cancel::default());
    let mut cx = RequestContext::interactive();
    cx.cancel = cancel.clone();
    (cx, cancel)
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
}

fn store(
    scratch: &Scratch,
    host: Arc<dyn ProcessHost>,
    options: BaseCheckoutOptions,
) -> BaseCheckoutStore {
    BaseCheckoutStore::open(
        scratch.join("bases"),
        host,
        Vec::new(),
        tokio::runtime::Handle::current(),
        options,
    )
    .unwrap()
}

fn options() -> BaseCheckoutOptions {
    BaseCheckoutOptions {
        grace: Duration::from_secs(600),
        disk_budget_bytes: 1 << 30,
        failed_kept: Duration::from_secs(600),
    }
}

fn cmd(label: &str, script: &str) -> PrepareStep {
    PrepareStep {
        label: label.into(),
        program: std::env::var_os("ComSpec")
            .map_or_else(|| PathBuf::from("cmd.exe"), PathBuf::from),
        args: vec!["/d".into(), "/c".into(), script.into()],
        directory: None,
        environment: Vec::new(),
        expected_bytes: 0,
        each: None,
    }
}

fn whole(prepare: Vec<PrepareStep>) -> BaseCheckoutSpec {
    BaseCheckoutSpec {
        copy: Vec::new(),
        copied: Vec::new(),
        include: vec!["/*".into()],
        prepare,
    }
}

fn head_tree(repository: &Path) -> TreeId {
    TreeId(
        git(repository, &["rev-parse", "HEAD^{tree}"])
            .trim()
            .to_owned(),
    )
}

/// A request for `source`'s `HEAD` tree under its conversion hash as the walk reports it now.
fn request(source: &Path, spec: BaseCheckoutSpec) -> BaseCheckoutRequest {
    request_with(source, conversion(source), spec)
}

fn request_with(
    source: &Path,
    conversion: [u8; 32],
    spec: BaseCheckoutSpec,
) -> BaseCheckoutRequest {
    BaseCheckoutRequest {
        repository: RepositoryId(7),
        source: source.to_path_buf(),
        tree: head_tree(source),
        conversion,
        spec,
    }
}

/// Only `src/`: a second key for the same tree and conversion.
fn sources_only() -> BaseCheckoutSpec {
    BaseCheckoutSpec {
        copy: Vec::new(),
        copied: Vec::new(),
        include: vec!["/src/".into()],
        prepare: Vec::new(),
    }
}

/// A repository with line-ending rules, a binary file and files a sparse spec leaves out.
fn repository(path: &Path) -> PathBuf {
    fs::create_dir_all(path.join("src")).unwrap();
    fs::create_dir_all(path.join("docs")).unwrap();
    git(path, &["init", "-q"]);
    let files: [(&str, &[u8]); 6] = [
        (
            ".gitattributes",
            b"docs/*.txt text\n*.lf text eol=lf\n*.bin binary\n",
        ),
        ("src/main.txt", b"one\ntwo\n"),
        ("src/skip.txt", b"skipped\n"),
        ("docs/guide.txt", b"guide\nline\n"),
        ("pinned.lf", b"lf\nonly\n"),
        ("data.bin", b"\0\x01\r\n\x02\n"),
    ];
    for (name, bytes) in files {
        fs::write(path.join(name), bytes).unwrap();
    }
    git(path, &["add", "-A"]);
    git(path, &["commit", "-q", "-m", "initial"]);
    path.to_path_buf()
}

/// A repository whose one commit holds `bytes` bytes in `blob.bin`.
fn sized_repository(path: &Path, bytes: usize, seed: u8) -> PathBuf {
    fs::create_dir_all(path).unwrap();
    git(path, &["init", "-q"]);
    fs::write(path.join(".gitattributes"), "*.bin binary\n").unwrap();
    let data: Vec<u8> = (0..bytes)
        .map(|i| (i as u8).wrapping_mul(31) ^ seed)
        .collect();
    fs::write(path.join("blob.bin"), data).unwrap();
    git(path, &["add", "-A"]);
    git(path, &["commit", "-q", "-m", "sized"]);
    path.to_path_buf()
}

/// Every file beneath `root`, by forward-slash relative path, but for the `.git` that links
/// a checkout to its repository.
fn files_under(root: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut files = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(directory) = stack.pop() {
        for entry in fs::read_dir(&directory).unwrap() {
            let path = entry.unwrap().path();
            if path == root.join(".git") {
                continue;
            }
            if path.is_dir() {
                stack.push(path);
            } else {
                let relative = path.strip_prefix(root).unwrap();
                files.insert(
                    relative.to_string_lossy().replace('\\', "/"),
                    fs::read(&path).unwrap(),
                );
            }
        }
    }
    files
}

/// What the base map of `tree` read through `source` holds: every file with its bytes.
fn base_map(source: &Path, tree: &TreeId) -> BTreeMap<String, Vec<u8>> {
    let mut files = BTreeMap::new();
    GitSourceReader::new()
        .tree(
            &RequestContext::background(),
            source,
            tree,
            None,
            Selection {
                plugins: &[],
                settings: &WalkSettings::default(),
            },
            &mut |event| {
                match event {
                    TreeEvent::File(file) => {
                        files.insert(file.path.as_str().to_owned(), file.bytes);
                    }
                    TreeEvent::Gap(gap) => panic!("unexpected gap {gap:?}"),
                }
                ControlFlow::Continue(())
            },
        )
        .unwrap();
    files
}

/// The conversion hash the walk reports for the checkout at `root`.
fn conversion(root: &Path) -> [u8; 32] {
    let summary = CheckoutWalker::new()
        .walk(
            &RequestContext::background(),
            root,
            Selection {
                plugins: &[],
                settings: &WalkSettings::default(),
            },
            &mut |_| {},
        )
        .unwrap();
    summary.checkouts[0].git.as_ref().unwrap().conversion
}

/// Polls `future` once, so an acquisition joins or starts its preparation before the test goes
/// on.
async fn poll_once<T>(future: &mut Pin<Box<impl Future<Output = T> + ?Sized>>) -> Poll<T> {
    std::future::poll_fn(|cx| Poll::Ready(future.as_mut().poll(cx))).await
}

async fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Directories and markers beneath the store's directory.
fn store_contents(scratch: &Scratch) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(scratch.join("bases"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn two_concurrent_acquisitions_of_one_key_prepare_once() {
    for_each_root("base-coalesce", |scratch| {
        let source = repository(&scratch.join("origin"));
        runtime().block_on(async {
            let host = Counting::new(false);
            let store = store(scratch, host.clone(), options());
            let spec = whole(vec![cmd("mark", "echo prepared>> prepared.txt")]);
            let cx = RequestContext::interactive();
            let mut first = Box::pin(store.acquire(&cx, request(&source, spec.clone())));
            assert!(poll_once(&mut first).await.is_pending());
            wait_until("the first step", || host.spawned() == 1).await;
            let mut second = Box::pin(store.acquire(&cx, request(&source, spec)));
            assert!(poll_once(&mut second).await.is_pending());
            host.open();
            let first = first.await.unwrap();
            let second = second.await.unwrap();
            assert_eq!(first.root(), second.root());
            assert_eq!(host.spawned(), 1, "one preparation, one step");
            assert_eq!(
                fs::read(first.root().join("prepared.txt")).unwrap(),
                b"prepared\r\n"
            );
            let usage = store.usage();
            assert_eq!((usage.checkouts, usage.held, usage.preparing), (1, 1, 0));
        });
    });
}

#[test]
fn a_cancelled_waiter_leaves_the_others_preparation_running() {
    for_each_root("base-cancel", |scratch| {
        let source = repository(&scratch.join("origin"));
        runtime().block_on(async {
            let host = Counting::new(false);
            let store = store(scratch, host.clone(), options());
            let spec = whole(vec![cmd("mark", "echo prepared> prepared.txt")]);
            let (leaving, cancel) = cancellable();
            let staying = RequestContext::interactive();
            let mut first = Box::pin(store.acquire(&leaving, request(&source, spec.clone())));
            assert!(poll_once(&mut first).await.is_pending());
            wait_until("the first step", || host.spawned() == 1).await;
            let mut second = Box::pin(store.acquire(&staying, request(&source, spec.clone())));
            assert!(poll_once(&mut second).await.is_pending());
            cancel.fire();
            assert_eq!(first.await.err(), Some(DomainError::Cancelled));
            host.open();
            let held = second.await.unwrap();
            assert!(held.root().join("prepared.txt").is_file());
            assert_eq!(host.spawned(), 1);

            // When every waiter leaves, the preparation stops and leaves nothing behind.
            let gated = Counting::new(false);
            let other = BaseCheckoutStore::open(
                scratch.join("other-bases"),
                gated.clone(),
                Vec::new(),
                tokio::runtime::Handle::current(),
                options(),
            )
            .unwrap();
            let (alone, cancel) = cancellable();
            let mut only = Box::pin(other.acquire(&alone, request(&source, spec)));
            assert!(poll_once(&mut only).await.is_pending());
            wait_until("the abandoned step", || gated.spawned() == 1).await;
            cancel.fire();
            assert_eq!(only.await.err(), Some(DomainError::Cancelled));
            wait_until("the abandoned checkout's removal", || {
                fs::read_dir(scratch.join("other-bases"))
                    .unwrap()
                    .next()
                    .is_none()
            })
            .await;
            assert_eq!(other.usage().preparing, 0);
        });
    });
}

/// A clone of `origin` checked out under `autocrlf`.
fn clone_with(scratch: &Scratch, origin: &Path, autocrlf: &str) -> PathBuf {
    let clone = scratch.join(&format!("clone-{autocrlf}"));
    git(
        &scratch.path,
        &[
            "-c",
            &format!("core.autocrlf={autocrlf}"),
            "clone",
            "-q",
            &git_path(origin),
            &git_path(&clone),
        ],
    );
    git(&clone, &["config", "core.autocrlf", autocrlf]);
    clone
}

#[test]
fn a_different_conversion_hash_gets_another_checkout() {
    for_each_root("base-conversion", |scratch| {
        let origin = repository(&scratch.join("origin"));
        let crlf = clone_with(scratch, &origin, "true");
        let lf = clone_with(scratch, &origin, "false");
        runtime().block_on(async {
            let host = Counting::new(true);
            let store = store(scratch, host.clone(), options());
            let cx = RequestContext::interactive();
            let spec = whole(vec![cmd("mark", "echo prepared> prepared.txt")]);
            let (one, two) = (request(&crlf, spec.clone()), request(&lf, spec.clone()));
            assert_eq!(one.tree, two.tree);
            assert_ne!(one.conversion, two.conversion);
            let one = store.acquire(&cx, one).await.unwrap();
            let two = store.acquire(&cx, two).await.unwrap();
            let again = store
                .acquire(&cx, request(&crlf, spec.clone()))
                .await
                .unwrap();
            assert_ne!(one.root(), two.root());
            assert_eq!(one.root(), again.root());
            assert_eq!(host.spawned(), 2);
            assert_eq!(store.usage().checkouts, 2);

            // A hash from before the source's settings changed is refused: the files would be
            // written under settings it does not describe.
            let stale = request(&lf, whole(vec![]));
            git(&lf, &["config", "core.autocrlf", "true"]);
            match store.acquire(&cx, stale).await {
                Err(DomainError::InvalidArgument(message)) => {
                    assert!(message.contains("walk it again"), "{message}");
                }
                other => panic!("expected a refusal, got {:?}", other.map(|_| ())),
            }
            assert_eq!(store.usage().checkouts, 2);
        });
    });
}

#[test]
fn a_checkout_is_deleted_after_its_grace_period_and_not_before() {
    for_each_root("base-grace", |scratch| {
        let source = repository(&scratch.join("origin"));
        runtime().block_on(async {
            let grace = Duration::from_millis(1500);
            let store = store(
                scratch,
                Counting::new(true),
                BaseCheckoutOptions { grace, ..options() },
            );
            let cx = RequestContext::interactive();
            let held = store
                .acquire(&cx, request(&source, whole(vec![])))
                .await
                .unwrap();
            let kept = store
                .acquire(&cx, request(&source, sources_only()))
                .await
                .unwrap();
            let (held_root, kept_root) = (held.root().to_path_buf(), kept.root().to_path_buf());
            // A second acquisition of `held` that outlives the first.
            let also = store
                .acquire(&cx, request(&source, whole(vec![])))
                .await
                .unwrap();
            drop(held);
            drop(kept);
            let released = Instant::now();
            tokio::time::sleep(grace / 2).await;
            assert!(
                kept_root.join("src/main.txt").is_file(),
                "deleted before its grace period"
            );
            wait_until("the idle checkout's deletion", || !kept_root.exists()).await;
            assert!(
                released.elapsed() >= grace,
                "deleted after {:?}",
                released.elapsed()
            );
            assert!(!kept_root.with_extension("prepared").exists());
            // Held past the grace period by its other acquisition.
            tokio::time::sleep(grace).await;
            assert!(held_root.join("src/main.txt").is_file());
            assert_eq!(store.usage().held, 1);
            drop(also);
            wait_until("the second checkout's deletion", || !held_root.exists()).await;
            assert_eq!(store.usage().checkouts, 0);
        });
    });
}

#[test]
fn its_disk_use_is_reported_and_counted_against_the_budget() {
    for_each_root("base-disk", |scratch| {
        let a = sized_repository(&scratch.join("a"), 100_000, 1);
        let b = sized_repository(&scratch.join("b"), 100_000, 2);
        let c = sized_repository(&scratch.join("c"), 100_000, 3);
        let huge = sized_repository(&scratch.join("huge"), 300_000, 4);
        runtime().block_on(async {
            let store = store(
                scratch,
                Counting::new(true),
                BaseCheckoutOptions {
                    disk_budget_bytes: 250_000,
                    ..options()
                },
            );
            let cx = RequestContext::interactive();
            let take = |source: &Path| request(source, whole(vec![]));
            let first = store.acquire(&cx, take(&a)).await.unwrap();
            let usage = store.usage();
            assert_eq!(
                (usage.checkouts, usage.held, usage.budget_bytes),
                (1, 1, 250_000)
            );
            // The tree's files and the `.git` linking the checkout to its repository.
            let linked: u64 = fs::read_dir(first.root().join(".git"))
                .unwrap()
                .map(|entry| entry.unwrap().metadata().unwrap().len())
                .sum();
            let written: u64 = files_under(first.root())
                .values()
                .map(|f| f.len() as u64)
                .sum();
            assert_eq!(usage.bytes, written + linked);
            assert!(written >= 100_000);
            let second = store.acquire(&cx, take(&b)).await.unwrap();
            // Both held: a third does not fit and nothing can be evicted.
            assert!(matches!(
                store.acquire(&cx, take(&c)).await.err(),
                Some(DomainError::Busy(_))
            ));
            // The refusal stands as the tree's failure, so its views read the workspace's
            // own checkout meanwhile...
            assert_eq!(
                store.failed(&take(&c)).as_deref(),
                Some(crosscut_host::BUDGET_FULL)
            );
            assert!(
                fs::read_dir(scratch.join("bases"))
                    .unwrap()
                    .filter(|e| e.as_ref().unwrap().path().is_dir())
                    .count()
                    == 2,
                "a refused checkout leaves no directory: {:?}",
                store_contents(scratch)
            );
            // A backend writes build output beneath the first; once released it is measured
            // again with it.
            let first_root = first.root().to_path_buf();
            fs::create_dir_all(first_root.join("obj")).unwrap();
            fs::write(first_root.join("obj/out.dat"), vec![7u8; 40_000]).unwrap();
            drop(first);
            // ...until a release makes room.
            assert_eq!(store.failed(&take(&c)), None);
            wait_until("the released checkout's measurement", || {
                store.usage().bytes == (written + linked) * 2 + 40_000
            })
            .await;
            // Idle now, the first is evicted to make room for the third.
            let third = store.acquire(&cx, take(&c)).await.unwrap();
            assert!(!first_root.exists());
            assert!(third.root().join("blob.bin").is_file());
            let usage = store.usage();
            assert_eq!((usage.checkouts, usage.held), (2, 2));
            assert!(usage.bytes <= usage.budget_bytes);
            // Larger than the whole budget: never fits.
            assert!(matches!(
                store.acquire(&cx, take(&huge)).await.err(),
                Some(DomainError::OverBudget { requested_bytes, total_bytes: 250_000 })
                    if requested_bytes >= 300_000
            ));
            drop((second, third));
        });
    });
}

#[test]
fn a_written_files_bytes_equal_the_base_maps_under_two_autocrlf_settings() {
    for_each_root("base-bytes", |scratch| {
        let origin = repository(&scratch.join("origin"));
        runtime().block_on(async {
            let store = store(scratch, Counting::new(true), options());
            let cx = RequestContext::interactive();
            let mut roots = Vec::new();
            for autocrlf in ["true", "false"] {
                let clone = clone_with(scratch, &origin, autocrlf);
                let tree = head_tree(&clone);
                let expected = base_map(&clone, &tree);
                let held = store
                    .acquire(&cx, request(&clone, whole(vec![])))
                    .await
                    .unwrap();
                assert_eq!(
                    files_under(held.root()),
                    expected,
                    "core.autocrlf={autocrlf}"
                );
                // The base map holds what Git's own checkout of the clone wrote.
                for (path, bytes) in &expected {
                    assert_eq!(&fs::read(clone.join(path)).unwrap(), bytes, "{path}");
                }
                let main = &expected["src/main.txt"];
                if autocrlf == "true" {
                    assert_eq!(main, b"one\r\ntwo\r\n");
                } else {
                    assert_eq!(main, b"one\ntwo\n");
                }
                assert_eq!(expected["pinned.lf"], b"lf\nonly\n");
                assert_eq!(expected["data.bin"], b"\0\x01\r\n\x02\n");

                // Non-cone sparse patterns, with a negation.
                let sparse = BaseCheckoutSpec {
                    copy: Vec::new(),
                    copied: Vec::new(),
                    include: vec!["/src/".into(), "!/src/skip.txt".into(), "*.lf".into()],
                    prepare: Vec::new(),
                };
                let partial = store.acquire(&cx, request(&clone, sparse)).await.unwrap();
                let written = files_under(partial.root());
                let wanted: BTreeMap<String, Vec<u8>> = expected
                    .iter()
                    .filter(|(path, _)| ["src/main.txt", "pinned.lf"].contains(&path.as_str()))
                    .map(|(path, bytes)| (path.clone(), bytes.clone()))
                    .collect();
                assert_eq!(written, wanted, "sparse, core.autocrlf={autocrlf}");
                roots.push(held);
            }
            assert_ne!(
                roots[0].root(),
                roots[1].root(),
                "two conversions, two checkouts"
            );
        });
    });
}

/// A step with `each` runs once per file the checkout wrote that its pattern matches, in path
/// order and without regard to case, with the path among its arguments; an untracked file of the
/// source is not among them, a pattern matching nothing runs nothing, and the pattern is part of
/// the checkout's identity (ADR 0005 §4).
#[test]
fn a_step_for_each_matching_file_runs_once_per_written_file_in_path_order() {
    for_each_root("base-each", |scratch| {
        let source = repository(&scratch.join("origin"));
        fs::write(
            source.join("src").join("untracked.txt"),
            "no
",
        )
        .unwrap();
        runtime().block_on(async {
            let host = Counting::new(false);
            host.open();
            let store = store(scratch, host.clone(), options());
            let cx = RequestContext::interactive();
            let each = |label: &str, pattern: &str| {
                let mut step = cmd(label, "");
                step.args = vec![
                    "/d".into(),
                    "/c".into(),
                    "echo".into(),
                    ">>".into(),
                    format!("{label}.txt"),
                ];
                step.each = Some(StepFiles {
                    pattern: pattern.into(),
                    at: 3,
                });
                step
            };
            let spec = whole(vec![
                each("ran", "**/*.TXT"),
                each("none", "*.missing"),
                cmd("after", "echo after>> ran.txt"),
            ]);
            let held = store.acquire(&cx, request(&source, spec)).await.unwrap();
            let ran = fs::read_to_string(held.root().join("ran.txt")).unwrap();
            let lines: Vec<&str> = ran.lines().map(str::trim).collect();
            assert_eq!(
                lines,
                ["docs/guide.txt", "src/main.txt", "src/skip.txt", "after"]
            );
            assert!(!held.root().join("none.txt").exists());
            assert_eq!(host.spawned(), 4, "three matching files and the plain step");
            // The same steps but for one pattern.
            let other = whole(vec![
                each("ran", "src/*.txt"),
                each("none", "*.missing"),
                cmd("after", "echo after>> ran.txt"),
            ]);
            let second = store.acquire(&cx, request(&source, other)).await.unwrap();
            assert_ne!(second.root(), held.root(), "the pattern keys the checkout");
            let ran = fs::read_to_string(second.root().join("ran.txt")).unwrap();
            assert_eq!(
                ran.lines().map(str::trim).collect::<Vec<_>>(),
                ["src/main.txt", "src/skip.txt", "after"]
            );
        });
    });
}

/// A prepare step that asks Git about its repository is answered as in a worktree on the
/// checkout's tree: the repository's common directory and that tree (ADR 0003 §1). A build that
/// keeps a tool cache in the common directory finds it there, as GameEngine's does. Nothing it
/// runs registers a worktree or touches the source's index; once the source has moved to
/// another commit, a checkout of the old tree is linked to no repository.
#[test]
fn a_prepare_step_sees_the_repository_of_its_tree_without_touching_the_source() {
    for_each_root("base-git", |scratch| {
        let origin = repository(&scratch.join("origin"));
        let source = scratch.join("linked");
        git(
            &origin,
            &["worktree", "add", "-q", "-b", "linked", &git_path(&source)],
        );
        let common = git(
            &source,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        );
        let worktrees = git(&origin, &["worktree", "list", "--porcelain"]);
        let index = git(&source, &["rev-parse", "--git-path", "index"]);
        let index = source.join(index.trim());
        let index_bytes = fs::read(&index).unwrap();
        let asks = cmd(
            "ask git",
            "git rev-parse --path-format=absolute --git-common-dir > common.out && \
             git rev-parse HEAD: > tree.out && git status --porcelain > status.out",
        );
        runtime().block_on(async {
            let store = store(scratch, Arc::new(JobProcessHost::new()), options());
            let cx = RequestContext::interactive();
            let held = store
                .acquire(&cx, request(&source, whole(vec![asks.clone()])))
                .await
                .unwrap();
            let read = |name: &str| fs::read_to_string(held.root().join(name)).unwrap();
            assert_eq!(read("common.out").trim(), common.trim());
            assert_eq!(read("tree.out").trim(), head_tree(&source).0);
            assert_eq!(
                git(&origin, &["worktree", "list", "--porcelain"]),
                worktrees,
                "no worktree registered"
            );
            assert_eq!(fs::read(&index).unwrap(), index_bytes, "the source's index");

            // The source moves on; a checkout of its previous tree has no repository.
            let previous = request(&source, whole(vec![cmd("nothing", "rem")]));
            fs::write(
                source.join("src").join("main.txt"),
                "moved
",
            )
            .unwrap();
            git(&source, &["commit", "-q", "-am", "moved"]);
            let old = store.acquire(&cx, previous).await.unwrap();
            assert!(!old.root().join(".git").exists());
        });
    });
}

#[test]
fn a_failed_prepare_step_leaves_nothing_and_stands_until_it_lapses() {
    for_each_root("base-failed", |scratch| {
        let source = repository(&scratch.join("origin"));
        let flag = scratch.join("fail-now");
        fs::write(&flag, "").unwrap();
        let check = scratch.join("check.cmd");
        fs::write(
            &check,
            format!(
                "@echo off\r\nif not exist {} exit /b 0\r\necho noise one\r\n\
                 echo %CD%\\src\\A.x(3,5): error E1002: ; expected\r\necho noise two\r\nexit /b 3\r\n",
                flag.display()
            ),
        )
        .unwrap();
        runtime().block_on(async {
            let host = Counting::new(true);
            // Long enough that the second acquisition comes well within it.
            let kept = Duration::from_secs(3);
            let store = store(
                scratch,
                host.clone(),
                BaseCheckoutOptions {
                    failed_kept: kept,
                    ..options()
                },
            );
            let cx = RequestContext::interactive();
            let spec = whole(vec![
                cmd("half", "echo half> half.txt"),
                // Unquoted: Rust's argument quoting garbles quotes for `cmd`. Scratch roots
                // have no spaces. The step prints a build tool's error line among others, as
                // a build of a commit that does not compile does.
                cmd("check", &check.display().to_string()),
            ]);
            let failed = store.acquire(&cx, request(&source, spec.clone())).await;
            let reason = match failed {
                Err(DomainError::Io(message)) => message,
                other => panic!("expected the step's failure, got {:?}", other.map(|_| ())),
            };
            assert!(reason.contains("`check` exited with code 3"), "{reason}");
            // The error quotes the line naming the error, not the rest of the output.
            assert!(
                reason.ends_with(r"src\A.x(3,5): error E1002: ; expected"),
                "{reason}"
            );
            assert!(!reason.contains("noise"), "{reason}");
            // The step printed the line with the checkout's absolute path; it is quoted
            // relative to the checkout.
            assert_eq!(
                reason.split("exited with code 3: ").nth(1),
                Some(r"src\A.x(3,5): error E1002: ; expected"),
                "{reason}"
            );
            assert_eq!(host.spawned(), 2);
            // The failure stands: the next acquisition answers it without running a step,
            // even though the step would pass now.
            fs::remove_file(&flag).unwrap();
            assert_eq!(
                store.failed(&request(&source, spec.clone())),
                Some(reason.clone())
            );
            match store.acquire(&cx, request(&source, spec.clone())).await {
                Err(DomainError::Io(message)) => assert_eq!(message, reason),
                other => panic!("expected the standing failure, got {:?}", other.map(|_| ())),
            }
            assert_eq!(host.spawned(), 2, "no step ran again");
            std::thread::sleep(kept);
            assert_eq!(store.failed(&request(&source, spec.clone())), None);
            assert!(
                store_contents(scratch).is_empty(),
                "{:?}",
                store_contents(scratch)
            );
            assert_eq!(
                store.usage(),
                crosscut_host::BaseCheckoutUsage {
                    budget_bytes: 1 << 30,
                    ..Default::default()
                }
            );
            let held = store.acquire(&cx, request(&source, spec)).await.unwrap();
            assert_eq!(host.spawned(), 4, "once lapsed, both steps ran again");
            assert!(held.root().join("half.txt").is_file());
        });
    });
}

#[test]
fn a_prepared_checkout_outlives_its_store_and_an_unprepared_one_does_not() {
    for_each_root("base-reopen", |scratch| {
        let source = repository(&scratch.join("origin"));
        runtime().block_on(async {
            let host = Counting::new(true);
            let spec = whole(vec![cmd("mark", "echo prepared> prepared.txt")]);
            let cx = RequestContext::interactive();
            let root = {
                let first = store(scratch, host.clone(), options());
                let held = first
                    .acquire(&cx, request(&source, spec.clone()))
                    .await
                    .unwrap();
                held.root().to_path_buf()
            };
            // What a daemon stopped mid-preparation leaves: a directory with no marker.
            let half = scratch.join("bases").join("00112233445566778899-aabbccdd");
            fs::create_dir_all(half.join("src")).unwrap();
            fs::write(half.join("src/main.txt"), "half\n").unwrap();
            let second = store(scratch, host.clone(), options());
            assert_eq!(second.usage().checkouts, 1);
            let held = second.acquire(&cx, request(&source, spec)).await.unwrap();
            assert_eq!(held.root(), root);
            assert_eq!(host.spawned(), 1, "not prepared again");
            wait_until("the unprepared directory's removal", || !half.exists()).await;
        });
    });
}

#[test]
fn grace_at_least_lengthens_the_grace_period_and_never_shortens_it() {
    for_each_root("base-grace-raise", |scratch| {
        let source = repository(&scratch.join("origin"));
        runtime().block_on(async {
            let store = store(
                scratch,
                Counting::new(true),
                BaseCheckoutOptions {
                    grace: Duration::from_millis(100),
                    ..options()
                },
            );
            let raised = Duration::from_millis(1500);
            store.grace_at_least(raised);
            store.grace_at_least(Duration::from_millis(10));
            let cx = RequestContext::interactive();
            let held = store
                .acquire(&cx, request(&source, whole(vec![])))
                .await
                .unwrap();
            let root = held.root().to_path_buf();
            drop(held);
            let released = Instant::now();
            tokio::time::sleep(Duration::from_millis(600)).await;
            assert!(
                root.join("src/main.txt").is_file(),
                "kept only the first grace period"
            );
            wait_until("the idle checkout's deletion", || !root.exists()).await;
            assert!(
                released.elapsed() >= raised,
                "deleted after {:?}",
                released.elapsed()
            );
        });
    });
}

#[test]
fn the_idle_checkout_released_longest_ago_is_evicted_first() {
    for_each_root("base-evict-order", |scratch| {
        let a = sized_repository(&scratch.join("a"), 100_000, 1);
        let b = sized_repository(&scratch.join("b"), 100_000, 2);
        let c = sized_repository(&scratch.join("c"), 100_000, 3);
        runtime().block_on(async {
            let store = store(
                scratch,
                Counting::new(true),
                BaseCheckoutOptions {
                    disk_budget_bytes: 250_000,
                    ..options()
                },
            );
            let cx = RequestContext::interactive();
            let take = |source: &Path| request(source, whole(vec![]));
            let older = store.acquire(&cx, take(&a)).await.unwrap();
            let newer = store.acquire(&cx, take(&b)).await.unwrap();
            let (older_root, newer_root) = (older.root().to_path_buf(), newer.root().to_path_buf());
            drop(older);
            tokio::time::sleep(Duration::from_millis(50)).await;
            drop(newer);
            let third = store.acquire(&cx, take(&c)).await.unwrap();
            assert!(!older_root.exists(), "the older idle checkout is evicted");
            assert!(
                newer_root.join("blob.bin").is_file(),
                "the newer one is kept"
            );
            assert_eq!(store.usage().checkouts, 2);
            drop(third);
        });
    });
}

/// `git mktree` with `entries` (mode, type, ID, name), returning the tree.
fn mktree(repository: &Path, entries: &[(&str, &str, &str, &str)]) -> String {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let mut child = Command::new("git")
        .arg("-C")
        .arg(repository)
        .arg("mktree")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = Vec::new();
    for (mode, kind, id, name) in entries {
        input.extend_from_slice(format!("{mode} {kind} {id}\t{name}\n").as_bytes());
    }
    child.stdin.take().unwrap().write_all(&input).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

#[test]
fn a_tree_entry_that_cannot_be_written_as_itself_is_refused() {
    for_each_root("base-names", |scratch| {
        let source = repository(&scratch.join("origin"));
        let blob = git(&source, &["rev-parse", "HEAD:src/main.txt"])
            .trim()
            .to_owned();
        let inner = mktree(&source, &[("100644", "blob", &blob, "escaped.txt")]);
        let mut trees = Vec::new();
        for name in [
            "..", ".", ".git", ".GIT", "GIT~1", "a:b", "C:", "a\\b", "nul",
        ] {
            trees.push((
                name.to_owned(),
                mktree(&source, &[("100644", "blob", &blob, name)]),
            ));
        }
        // A directory named `..`: its file would land beside the checkout.
        trees.push((
            "../escaped.txt".into(),
            mktree(&source, &[("040000", "tree", &inner, "..")]),
        ));
        runtime().block_on(async {
            let host = Counting::new(true);
            let store = store(scratch, host.clone(), options());
            let cx = RequestContext::interactive();
            for (name, tree) in trees {
                let mut asked = request(&source, whole(vec![cmd("never", "exit 0")]));
                asked.tree = TreeId(tree);
                match store.acquire(&cx, asked).await {
                    Err(DomainError::InvalidArgument(message)) => {
                        assert!(message.contains("cannot write"), "{name}: {message}");
                    }
                    other => panic!("{name}: expected a refusal, got {:?}", other.map(|_| ())),
                }
                assert!(
                    store_contents(scratch).is_empty(),
                    "{name}: {:?}",
                    store_contents(scratch)
                );
            }
            assert!(!scratch.join("escaped.txt").exists());
            assert!(!scratch.join("bases").join("escaped.txt").exists());
            assert_eq!(host.spawned(), 0);
        });
    });
}

/// A host whose every start panics, as a defect in a preparation would.
struct Panicking;

impl ProcessHost for Panicking {
    fn spawn<'a>(
        &'a self,
        _: &'a RequestContext,
        _: ProcessSpec,
    ) -> BoxFuture<'a, Result<Arc<dyn ManagedProcess>, DomainError>> {
        Box::pin(async { panic!("a defect in the preparation") })
    }

    fn bundled_program(&self, _: &Path) -> Option<PathBuf> {
        None
    }
}

#[test]
fn a_preparation_that_panics_fails_its_waiters_and_is_not_joined_later() {
    for_each_root("base-panic", |scratch| {
        let source = repository(&scratch.join("origin"));
        runtime().block_on(async {
            let store = store(scratch, Arc::new(Panicking), options());
            let cx = RequestContext::interactive();
            let spec = whole(vec![cmd("mark", "exit 0")]);
            for attempt in 0..2 {
                let outcome = tokio::time::timeout(
                    Duration::from_secs(20),
                    store.acquire(&cx, request(&source, spec.clone())),
                )
                .await
                .unwrap_or_else(|_| panic!("attempt {attempt} waited on a dead preparation"));
                assert!(
                    matches!(outcome, Err(DomainError::Internal(_))),
                    "attempt {attempt}: {:?}",
                    outcome.map(|_| ())
                );
            }
            assert_eq!(store.usage().preparing, 0);
            wait_until("the panicked checkout's removal", || {
                store_contents(scratch).is_empty()
            })
            .await;
        });
    });
}

#[test]
fn the_last_waiter_leaving_ends_a_running_step_and_removes_its_checkout() {
    for_each_root("base-cancel-step", |scratch| {
        let source = repository(&scratch.join("origin"));
        runtime().block_on(async {
            let host = Counting::new(true);
            let store = store(scratch, host.clone(), options());
            let (cx, cancel) = cancellable();
            let spec = whole(vec![cmd("long", "ping -n 120 127.0.0.1")]);
            let mut waiting = Box::pin(store.acquire(&cx, request(&source, spec)));
            assert!(poll_once(&mut waiting).await.is_pending());
            wait_until("the step to start", || {
                !host.started.lock().unwrap().is_empty()
            })
            .await;
            let step = host.started.lock().unwrap()[0].clone();
            assert_eq!(step.try_exit_code(), None, "the step is running");
            cancel.fire();
            assert_eq!(waiting.await.err(), Some(DomainError::Cancelled));
            // The test holds the process, so only the store's kill can have ended it.
            wait_until("the step's exit", || step.try_exit_code().is_some()).await;
            wait_until("the abandoned checkout's removal", || {
                store_contents(scratch).is_empty()
            })
            .await;
            let usage = store.usage();
            assert_eq!((usage.preparing, usage.bytes), (0, 0));
        });
    });
}

/// ADR 0005 §4's `copy`: a pattern lists only the directories its segments name, a wildcard
/// segment matches without regard to case, earlier segments are directories and the last a
/// file; the copied files reach the base after the tree, never over a file the tree wrote; and
/// the bytes are in the key, so other bytes get another checkout and the same ones share it.
#[test]
fn copies_reach_the_base_by_their_bytes_and_never_replace_the_trees_files() {
    for_each_root("base-copy", |scratch| {
        let source = repository(&scratch.join("origin"));
        let write = |relative: &str, text: &str| {
            let path = source.join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        };
        write("samples/A/.kiln/Kiln.Plugins.targets", "a");
        write("samples/b/.kiln/Kiln.Plugins.targets", "b");
        fs::create_dir_all(source.join("samples/C/.kiln")).unwrap();
        fs::create_dir_all(source.join("samples/D/.kiln/Kiln.Plugins.targets")).unwrap();
        write("other/x/.kiln/Kiln.Plugins.targets", "elsewhere");
        runtime().block_on(async {
            let store = store(scratch, Counting::new(true), options());
            let paths = |patterns: &[&str]| -> Vec<String> {
                let patterns: Vec<String> = patterns.iter().map(|p| (*p).to_owned()).collect();
                store
                    .copies(&source, &patterns)
                    .unwrap()
                    .into_iter()
                    .map(|file| file.path.as_str().to_owned())
                    .collect()
            };
            let both = [
                "samples/A/.kiln/Kiln.Plugins.targets",
                "samples/b/.kiln/Kiln.Plugins.targets",
            ];
            assert_eq!(paths(&["samples/*/.kiln/Kiln.Plugins.targets"]), both);
            assert_eq!(paths(&["samples/*/.kiln/*.TARGETS"]), both);
            assert_eq!(
                paths(&["samples/?/.kiln/*.targets", "samples/A/.kiln/*"]),
                both,
                "each file once"
            );
            assert!(paths(&["samples/*/missing.targets"]).is_empty());

            let cx = RequestContext::interactive();
            let copied = |text: &str| {
                let mut spec = whole(Vec::new());
                spec.copy = vec!["any".into()];
                spec.copied = vec![
                    CopiedFile {
                        path: WorkspacePath::new("src/main.txt").unwrap(),
                        bytes: b"not the tree's".to_vec(),
                    },
                    CopiedFile {
                        path: WorkspacePath::new("samples/A/.kiln/Kiln.Plugins.targets").unwrap(),
                        bytes: text.as_bytes().to_vec(),
                    },
                ];
                spec
            };
            let one = store
                .acquire(&cx, request(&source, copied("a")))
                .await
                .unwrap();
            assert_ne!(
                fs::read(one.root().join("src/main.txt")).unwrap(),
                b"not the tree's",
                "the tree's file stays"
            );
            assert_eq!(
                fs::read_to_string(one.root().join("samples/A/.kiln/Kiln.Plugins.targets"))
                    .unwrap(),
                "a"
            );
            let same = store
                .acquire(&cx, request(&source, copied("a")))
                .await
                .unwrap();
            assert_eq!(same.root(), one.root());
            let other = store
                .acquire(&cx, request(&source, copied("changed")))
                .await
                .unwrap();
            assert_ne!(other.root(), one.root());
            let plain = store
                .acquire(&cx, request(&source, whole(Vec::new())))
                .await
                .unwrap();
            assert_ne!(plain.root(), one.root());
            assert!(!plain.root().join("samples").exists());
        });
    });
}
