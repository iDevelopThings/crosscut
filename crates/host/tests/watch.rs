//! The checkout watch and its cookie barrier against real directories and Git repositories
//! (ADR 0006 §3).
//!
//! Every scenario runs once per scratch root. `CROSSCUT_TEST_ROOTS` lists the roots as
//! semicolon-separated absolute directories; the default is the system temp directory.

#[path = "../../../tests/support/git_scratch.rs"]
mod git_scratch;

use std::fs;
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crosscut_contracts::capability::CapabilitySet;
use crosscut_contracts::graph::StructuralRules;
use crosscut_contracts::host::{
    BarrierError, ChangeSink, ChangeWatcher, RescanReason, Unwatched, WatchGuard, WatchRules,
};
use crosscut_contracts::plugin::{LanguageId, LanguagePlugin, WalkExclusion};
use crosscut_contracts::project::ProjectDiscovery;
use crosscut_contracts::resource::RequestContext;
use crosscut_contracts::semantic::SemanticBackend;
use crosscut_contracts::settings::{SettingValue, SettingsProblem};
use crosscut_contracts::source::WorkspacePath;
use crosscut_host::{COOKIE_PREFIX, DirectoryWatcher, WatchOptions, is_remote};
use git_scratch::{add_worktree, for_each_root, git, init_repository};

/// Owns `.alpha` and declares `bin` and `obj` build trees.
struct Toy;

impl LanguagePlugin for Toy {
    fn id(&self) -> LanguageId {
        LanguageId("alpha".into())
    }
    fn display_name(&self) -> String {
        "alpha".into()
    }
    fn recognizes(&self, path: &WorkspacePath) -> bool {
        path.comparison_key().ends_with(".alpha")
    }
    fn capabilities(&self) -> CapabilitySet {
        CapabilitySet::all_unavailable("test plugin")
    }
    fn structural_rules(&self) -> Vec<StructuralRules> {
        Vec::new()
    }
    fn walk_exclusions(&self) -> Vec<WalkExclusion> {
        vec![
            WalkExclusion::Tree("bin".into()),
            WalkExclusion::Tree("obj".into()),
        ]
    }
    fn check_settings(&self, _: &SettingValue) -> Vec<SettingsProblem> {
        Vec::new()
    }
    fn architecture(&self) -> crosscut_contracts::analysis::ArchitectureRules {
        crosscut_contracts::analysis::ArchitectureRules::default()
    }

    fn projects(&self) -> Option<&dyn ProjectDiscovery> {
        None
    }
    fn semantic(&self) -> Option<&dyn SemanticBackend> {
        None
    }
}

fn rules() -> WatchRules {
    WatchRules {
        plugins: vec![Arc::new(Toy)],
        ..WatchRules::default()
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Seen {
    Changed(Vec<String>),
    Rescan(RescanReason),
}

/// Records what it is handed, after an optional delay per delivery of changes. While
/// `stall` holds `true`, a rescan waits in the sink until it is set back to `false`, with
/// `stalled` counting the rescans that began waiting.
#[derive(Default)]
struct Recorder {
    seen: Mutex<Vec<Seen>>,
    delay: Mutex<Duration>,
    stall: Mutex<bool>,
    stalled: Mutex<usize>,
    stalls: Condvar,
}

impl Recorder {
    fn delayed(delay: Duration) -> Arc<Self> {
        let recorder = Self::default();
        *recorder.delay.lock().unwrap() = delay;
        Arc::new(recorder)
    }

    fn changed(&self) -> Vec<String> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter_map(|seen| match seen {
                Seen::Changed(paths) => Some(paths.clone()),
                Seen::Rescan(_) => None,
            })
            .flatten()
            .collect()
    }

    fn rescans(&self) -> Vec<RescanReason> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter_map(|seen| match seen {
                Seen::Rescan(reason) => Some(reason.clone()),
                Seen::Changed(_) => None,
            })
            .collect()
    }

    fn clear(&self) {
        self.seen.lock().unwrap().clear();
    }

    fn set_stall(&self, stall: bool) {
        *self.stall.lock().unwrap() = stall;
        self.stalls.notify_all();
    }

    /// Waits up to ten seconds for a rescan to be waiting in the sink.
    fn wait_stalled(&self) -> bool {
        let stalled = self.stalled.lock().unwrap();
        let (stalled, _) = self
            .stalls
            .wait_timeout_while(stalled, Duration::from_secs(10), |n| *n == 0)
            .unwrap();
        *stalled > 0
    }
}

impl ChangeSink for Recorder {
    fn changed(&self, paths: Vec<WorkspacePath>) {
        std::thread::sleep(*self.delay.lock().unwrap());
        self.seen.lock().unwrap().push(Seen::Changed(
            paths.iter().map(|p| p.as_str().to_owned()).collect(),
        ));
    }

    fn rescan(&self, reason: RescanReason) {
        self.seen.lock().unwrap().push(Seen::Rescan(reason));
        let stall = self.stall.lock().unwrap();
        if *stall {
            *self.stalled.lock().unwrap() += 1;
            self.stalls.notify_all();
            drop(self.stalls.wait_while(stall, |stall| *stall).unwrap());
        }
    }
}

/// A watch whose barriers wait 10 s instead of ADR 0006's 1 s. Only the timeout test is
/// about that bound; with the whole workspace's tests running at once a cookie can take
/// longer than a second, and the others would fail on what they do not test.
fn watch(root: &Path, sink: Arc<Recorder>) -> Box<dyn WatchGuard> {
    let options = WatchOptions {
        barrier_timeout: Duration::from_secs(10),
        ..WatchOptions::default()
    };
    watch_with(root, sink, options)
}

fn watch_with(root: &Path, sink: Arc<Recorder>, options: WatchOptions) -> Box<dyn WatchGuard> {
    DirectoryWatcher::new(options)
        .watch(root, rules(), sink)
        .unwrap_or_else(|why| panic!("cannot watch {}: {why:?}", root.display()))
}

fn cx() -> RequestContext {
    RequestContext::interactive()
}

fn write(path: &Path, text: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, text).unwrap();
}

/// Waits up to two seconds for `done`.
fn eventually(done: impl Fn() -> bool) -> bool {
    let until = Instant::now() + Duration::from_secs(2);
    while Instant::now() < until {
        if done() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    done()
}

/// The negative control of ADR 0006's acceptance: with a sink that takes 50 ms per
/// delivery, a barrier after a write returns only once the sink has the write, and without
/// the barrier the sink does not have it yet.
#[test]
fn a_barrier_returns_after_the_delayed_sink_has_every_earlier_change() {
    for_each_root("watch-barrier", |scratch| {
        let repo = init_repository(&scratch.join("app"));
        let sink = Recorder::delayed(Duration::from_millis(50));
        let guard = watch(&repo, sink.clone());

        write(&repo.join("src/without.alpha"), "one\n");
        assert!(
            !sink.changed().contains(&"src/without.alpha".to_owned()),
            "without a barrier the delayed sink has not seen the write yet"
        );

        write(&repo.join("src/with.alpha"), "two\n");
        guard.barrier(&cx()).expect("the barrier passes");
        assert!(
            sink.changed().contains(&"src/with.alpha".to_owned()),
            "after the barrier the sink has the write: {:?}",
            sink.changed()
        );
        assert_eq!(guard.unwatched(), None);
    });
}

/// A barrier that arrives while an earlier barrier's cookie is in flight never joins that
/// cookie: a change made between the two is delivered before the later barrier returns.
/// Calls arriving after a cookie's create was issued share the next one instead.
#[test]
fn a_barrier_never_joins_a_cookie_issued_before_it_arrived() {
    for_each_root("watch-coalesce", |scratch| {
        let repo = init_repository(&scratch.join("app"));
        let sink = Recorder::delayed(Duration::from_millis(150));
        let guard: Arc<dyn WatchGuard> = Arc::from(watch(&repo, sink.clone()));
        // The classifier is busy with this delivery while the first cookie waits behind it.
        write(
            &repo.join("src/busy.alpha"),
            "busy
",
        );
        std::thread::sleep(Duration::from_millis(50));
        let first = {
            let guard = guard.clone();
            std::thread::spawn(move || guard.barrier(&cx()))
        };
        std::thread::sleep(Duration::from_millis(50));
        write(
            &repo.join("src/between.alpha"),
            "between
",
        );
        guard.barrier(&cx()).expect("the later barrier passes");
        assert!(
            sink.changed().contains(&"src/between.alpha".to_owned()),
            "the later barrier returned before a change made after the first cookie: {:?}",
            sink.changed()
        );
        first.join().unwrap().expect("the first barrier passes");
    });
}

/// A main checkout's cookie goes in `.git`, a linked worktree's in its root, and neither is
/// ever handed to the sink nor left behind for `git status`.
#[test]
fn cookies_are_never_counted_and_leave_nothing_behind() {
    for_each_root("watch-cookies", |scratch| {
        let repo = init_repository(&scratch.join("app"));
        let linked = scratch.join("linked");
        add_worktree(&repo, &linked, "feature");
        for root in [&repo, &linked] {
            let before = git(root, &["status", "--porcelain", "--ignored"]);
            let sink = Arc::new(Recorder::default());
            let guard = watch(root, sink.clone());
            let started = Instant::now();
            for _ in 0..1000 {
                guard.barrier(&cx()).expect("the barrier passes");
            }
            let elapsed = started.elapsed();
            assert!(
                sink.changed().iter().all(|p| !p.contains(COOKIE_PREFIX)),
                "{:?}",
                sink.changed()
            );
            assert!(sink.rescans().is_empty(), "{:?}", sink.rescans());
            let left: Vec<_> = fs::read_dir(root)
                .unwrap()
                .chain(fs::read_dir(repo.join(".git")).unwrap())
                .filter_map(Result::ok)
                .filter(|e| e.file_name().to_string_lossy().starts_with(COOKIE_PREFIX))
                .collect();
            assert!(left.is_empty(), "cookies left behind: {left:?}");
            assert_eq!(git(root, &["status", "--porcelain", "--ignored"]), before);
            eprintln!("1000 barriers on {}: {elapsed:?}", root.display());
        }
    });
}

/// Build output, the Git directory and another worktree inside the root do not count; a
/// source file and a directory rename do; an ignore file marks a rescan, after which every
/// change counts until the rules are set again.
#[test]
fn changes_are_classified_by_the_walks_rules_and_gits() {
    for_each_root("watch-classify", |scratch| {
        let repo = init_repository(&scratch.join("app"));
        write(&repo.join(".gitignore"), "*.log\nignored/\n");
        git(&repo, &["add", ".gitignore"]);
        git(&repo, &["commit", "-q", "-m", "ignore"]);
        add_worktree(&repo, &repo.join("wt"), "inner");
        write(&repo.join("src/moved/a.alpha"), "a\n");
        let sink = Arc::new(Recorder::default());
        let mut rules = rules();
        rules.skipped = vec![WorkspacePath::new("wt").unwrap()];
        let guard = DirectoryWatcher::default()
            .watch(&repo, rules.clone(), sink.clone())
            .unwrap();

        write(&repo.join("bin/Debug/out.dll"), "built\n");
        write(&repo.join("src/obj/x.alpha"), "built\n");
        write(&repo.join("app.log"), "log\n");
        write(&repo.join("ignored/a.alpha"), "ignored\n");
        write(&repo.join("wt/src/inner.alpha"), "another workspace\n");
        git(&repo, &["status"]);
        write(&repo.join("src/b.alpha"), "counted\n");
        fs::rename(repo.join("src/moved"), repo.join("src/renamed")).unwrap();
        guard.barrier(&cx()).unwrap();
        let changed = sink.changed();
        for counted in ["src/b.alpha", "src/moved", "src/renamed"] {
            assert!(
                changed.contains(&counted.to_owned()),
                "{counted}: {changed:?}"
            );
        }
        for path in &changed {
            assert!(
                !path.starts_with("bin")
                    && !path.contains("/obj")
                    && !path.ends_with(".log")
                    && !path.starts_with("ignored")
                    && !path.starts_with("wt")
                    && !path.starts_with(".git"),
                "{path} was counted: {changed:?}"
            );
        }
        // A directory whose entries change is not itself a change.
        assert!(!changed.contains(&"src".to_owned()), "{changed:?}");
        assert!(sink.rescans().is_empty());

        sink.clear();
        write(&repo.join(".gitignore"), "*.log\n");
        guard.barrier(&cx()).unwrap();
        // One write may be reported as more than one event.
        let rescans = sink.rescans();
        assert!(!rescans.is_empty());
        assert!(
            rescans.iter().all(
                |r| *r == RescanReason::RulesChanged(WorkspacePath::new(".gitignore").unwrap())
            ),
            "{rescans:?}"
        );
        write(
            &repo.join("bin/stale.dll"),
            "counts while the rules are stale\n",
        );
        guard.barrier(&cx()).unwrap();
        assert!(sink.changed().contains(&"bin/stale.dll".to_owned()));

        guard.set_rules(rules);
        sink.clear();
        write(&repo.join("bin/fresh.dll"), "built\n");
        write(&repo.join("ignored/now.alpha"), "un-ignored\n");
        guard.barrier(&cx()).unwrap();
        let changed = sink.changed();
        assert!(
            !changed.contains(&"bin/fresh.dll".to_owned()),
            "{changed:?}"
        );
        assert!(
            changed.contains(&"ignored/now.alpha".to_owned()),
            "{changed:?}"
        );
    });
}

/// A buffer that overflows marks a rescan and resolves the barriers waiting at once,
/// never as a timeout, and the watch stays live.
#[test]
fn an_overflow_marks_a_rescan_and_resolves_waiting_barriers_and_the_watch_stays_live() {
    for_each_root("watch-overflow", |scratch| {
        let repo = init_repository(&scratch.join("app"));
        let sink = Arc::new(Recorder::default());
        let guard: Arc<dyn WatchGuard> = Arc::from(watch_with(
            &repo,
            sink.clone(),
            WatchOptions {
                // One cookie's entry fits; a burst of writes does not.
                buffer: 128,
                // This test is about what an overflow resolves, not the 1 s bound, which a
                // loaded machine classifying the burst can exceed.
                barrier_timeout: Duration::from_secs(10),
                ..WatchOptions::default()
            },
        ));
        // Writes until the watch reports an overflow, however fast this machine reads, and
        // a little past it so barriers are also waiting while it lands.
        let writer = {
            let repo = repo.clone();
            let sink = sink.clone();
            std::thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(30);
                let mut last = None;
                for n in 0.. {
                    write(&repo.join(format!("src/f{n}.alpha")), "x\n");
                    if last.is_none() && sink.rescans().contains(&RescanReason::Overflow) {
                        last = Some(n + 500);
                    }
                    if last.is_some_and(|last| n >= last) || Instant::now() > deadline {
                        break;
                    }
                }
            })
        };
        let mut outcomes = Vec::new();
        while !writer.is_finished() {
            let started = Instant::now();
            let outcome = guard.barrier(&cx());
            outcomes.push((outcome, started.elapsed()));
        }
        writer.join().unwrap();
        assert!(
            sink.rescans().contains(&RescanReason::Overflow),
            "a 128-byte buffer overflowed: {:?}",
            sink.rescans()
        );
        for (outcome, took) in &outcomes {
            assert!(
                matches!(outcome, Ok(()) | Err(BarrierError::Lost)),
                "{outcome:?}"
            );
            // Resolved by its cookie or the overflow, never by waiting out the bound.
            assert!(*took < Duration::from_secs(5), "{took:?}");
        }
        assert_eq!(guard.unwatched(), None);
        // Once the burst is over a barrier passes again on the same watch.
        assert!(
            (0..20).any(|_| guard.barrier(&cx()).is_ok()),
            "the watch is live after the overflow"
        );
        eprintln!(
            "{} barriers during the burst; {} lost",
            outcomes.len(),
            outcomes
                .iter()
                .filter(|(o, _)| *o == Err(BarrierError::Lost))
                .count()
        );

        // A barrier that is waiting when an overflow lands is resolved by it, as lost.
        // The sink holds the overflow's rescan, which comes before the barriers are
        // resolved. A barrier issued meanwhile writes its cookie after the overflowed
        // read, so only the overflow can resolve it until the sink lets go.
        sink.set_stall(true);
        // One entry larger than the whole buffer overflows it, however fast it is read.
        write(&repo.join(format!("{}.alpha", "o".repeat(120))), "x\n");
        assert!(sink.wait_stalled(), "the long name overflowed the buffer");
        let waiting = {
            let guard = guard.clone();
            std::thread::spawn(move || {
                let started = Instant::now();
                (guard.barrier(&cx()), started.elapsed())
            })
        };
        // Long enough for the barrier to register its cookie; the cookie cannot resolve
        // it while the sink stalls, so the wait only has to outlast that registration.
        std::thread::sleep(Duration::from_millis(500));
        assert!(!waiting.is_finished(), "the barrier waits behind the stall");
        sink.set_stall(false);
        let (outcome, took) = waiting.join().unwrap();
        assert_eq!(outcome, Err(BarrierError::Lost), "after {took:?}");
        assert!(took < Duration::from_secs(5), "{took:?}");
        assert_eq!(guard.unwatched(), None);
        assert!(
            (0..20).any(|_| guard.barrier(&cx()).is_ok()),
            "the watch is live after the second overflow"
        );
    });
}

/// A cookie whose event does not come through within a second fails its barrier and marks
/// a rescan; three in a row and the checkout is unwatched.
#[test]
fn a_late_cookie_times_out_at_a_second_and_three_in_a_row_unwatch_the_checkout() {
    for_each_root("watch-timeout", |scratch| {
        let repo = init_repository(&scratch.join("app"));
        // Each delivery holds the classification thread for longer than a barrier waits.
        let sink = Recorder::delayed(Duration::from_millis(1500));
        let guard = watch_with(&repo, sink.clone(), WatchOptions::default());
        for round in 1..=3 {
            write(&repo.join(format!("src/r{round}.alpha")), "x\n");
            let started = Instant::now();
            let outcome = guard.barrier(&cx());
            let took = started.elapsed();
            assert_eq!(outcome, Err(BarrierError::Timeout), "round {round}");
            assert!(
                took >= Duration::from_millis(950) && took < Duration::from_millis(1400),
                "{took:?}"
            );
        }
        assert!(eventually(|| sink
            .rescans()
            .contains(&RescanReason::BarrierTimedOut)));
        assert_eq!(guard.unwatched(), Some(Unwatched::TimedOut));
        assert_eq!(
            guard.barrier(&cx()),
            Err(BarrierError::Unwatched(Unwatched::TimedOut))
        );
    });
}

/// A root deleted while watched has its handle closed at once, so a worktree recreated at
/// the same path succeeds, and the watch reports the root gone.
#[test]
fn a_deleted_root_is_released_at_once_and_reported_gone() {
    for_each_root("watch-root-gone", |scratch| {
        let repo = init_repository(&scratch.join("app"));
        let linked = scratch.join("linked");
        add_worktree(&repo, &linked, "feature");
        let sink = Arc::new(Recorder::default());
        let guard = watch(&linked, sink.clone());
        guard.barrier(&cx()).unwrap();

        git(&repo, &["worktree", "remove", "--force", "linked"]);
        let started = Instant::now();
        add_worktree_retrying(&repo, &linked);
        let recreated = started.elapsed();
        assert!(
            recreated < Duration::from_secs(2),
            "recreating took {recreated:?}"
        );
        assert!(eventually(|| guard.unwatched() == Some(Unwatched::RootGone)));
        assert_eq!(
            guard.barrier(&cx()),
            Err(BarrierError::Unwatched(Unwatched::RootGone))
        );
        eprintln!("recreated after {recreated:?}");
    });
}

/// `git worktree add` at a path whose old directory may still be held; retries for two
/// seconds, which is the bound the test asserts.
fn add_worktree_retrying(repo: &Path, path: &Path) {
    let until = Instant::now() + Duration::from_secs(2);
    loop {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["worktree", "add", "-q", "-B", "feature"])
            .arg(path)
            .output()
            .unwrap();
        if output.status.success() {
            return;
        }
        assert!(
            Instant::now() < until,
            "cannot recreate the worktree: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A UNC path is remote and a local directory is not.
#[test]
fn a_unc_path_is_remote_and_a_local_one_is_not() {
    assert!(is_remote(Path::new(r"\\server\share\repo")));
    assert!(is_remote(Path::new(r"\\?\UNC\server\share\repo")));
    assert!(!is_remote(&std::env::temp_dir()));
    // The local machine's administrative share, where it is reachable, is a remote volume.
    let share = Path::new(r"\\localhost\C$\Windows");
    if share.is_dir() {
        assert!(is_remote(share));
        assert_eq!(
            DirectoryWatcher::default()
                .watch(share, rules(), Arc::new(Recorder::default()))
                .err(),
            Some(Unwatched::Remote)
        );
    } else {
        eprintln!(
            "{} is not reachable here; skipped that case",
            share.display()
        );
    }
}

/// A change inside a nested checkout is classified under that checkout's own ignore rules,
/// and its Git directory never counts.
#[test]
fn a_nested_checkout_is_classified_under_its_own_ignore_rules() {
    for_each_root("watch-nested", |scratch| {
        let (superproject, submodule) = git_scratch::superproject_with_submodule(scratch);
        write(&submodule.join(".gitignore"), "local.alpha\n");
        let sink = Arc::new(Recorder::default());
        let mut rules = rules();
        rules.nested = vec![WorkspacePath::new("libs/lib").unwrap()];
        let guard = DirectoryWatcher::default()
            .watch(&superproject, rules, sink.clone())
            .unwrap();
        write(&submodule.join("src/kept.alpha"), "counted\n");
        write(&submodule.join("local.alpha"), "ignored by the submodule\n");
        write(&superproject.join("local.alpha"), "not ignored here\n");
        guard.barrier(&cx()).unwrap();
        let changed = sink.changed();
        assert!(
            changed.contains(&"libs/lib/src/kept.alpha".to_owned()),
            "{changed:?}"
        );
        assert!(changed.contains(&"local.alpha".to_owned()), "{changed:?}");
        assert!(
            !changed.contains(&"libs/lib/local.alpha".to_owned()),
            "{changed:?}"
        );
        assert!(!changed.iter().any(|p| p.contains(".git/")), "{changed:?}");
    });
}
