//! The index walk against real disposable Git repositories and directories.
//!
//! Every scenario runs once per scratch root. `CROSSCUT_TEST_ROOTS` lists the roots as
//! semicolon-separated absolute directories; the default is the system temp directory.

#[path = "../../../tests/support/git_scratch.rs"]
mod git_scratch;

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use crosscut_contracts::capability::CapabilitySet;
use crosscut_contracts::graph::StructuralRules;
use crosscut_contracts::host::ProbeError;
use crosscut_contracts::plugin::{LanguageId, LanguagePlugin, WalkExclusion};
use crosscut_contracts::project::ProjectDiscovery;
use crosscut_contracts::resource::{CancelSignal, Interruption, RequestContext};
use crosscut_contracts::scope::NestedKind;
use crosscut_contracts::semantic::SemanticBackend;
use crosscut_contracts::settings::{SettingValue, SettingsProblem, WalkSettings};
use crosscut_contracts::source::WorkspacePath;
use crosscut_contracts::walk::{
    Selection, TreeWalker, WalkEvent, WalkGapReason, WalkSummary, WalkedFile,
};
use crosscut_host::CheckoutWalker;
use git_scratch::{
    add_worktree, for_each_root, git, git_path, init_repository, superproject_with_submodule,
};

/// A plugin defined only here: it owns files ending in `extension`, leaves its own files out
/// beneath `excluded`, and declares `trees`.
struct Toy {
    id: &'static str,
    extension: &'static str,
    excluded: &'static [&'static str],
    trees: &'static [&'static str],
}

impl LanguagePlugin for Toy {
    fn id(&self) -> LanguageId {
        LanguageId(self.id.into())
    }
    fn display_name(&self) -> String {
        self.id.into()
    }
    fn recognizes(&self, path: &WorkspacePath) -> bool {
        path.comparison_key().ends_with(self.extension)
    }
    fn capabilities(&self) -> CapabilitySet {
        CapabilitySet::all_unavailable("test plugin")
    }
    fn structural_rules(&self) -> Vec<StructuralRules> {
        Vec::new()
    }
    fn walk_exclusions(&self) -> Vec<WalkExclusion> {
        let own = self
            .excluded
            .iter()
            .map(|&s| WalkExclusion::OwnFiles(s.into()));
        let trees = self.trees.iter().map(|&s| WalkExclusion::Tree(s.into()));
        own.chain(trees).collect()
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

/// `alpha` owns `.alpha`, excludes its own files beneath `out` and `gen`, and declares `deps`
/// a tree; `beta` owns `.beta` and excludes its own beneath `gen`. So `gen` is excluded by
/// every plugin, `out` by one, and `deps` for every file.
fn plugins() -> Vec<Arc<dyn LanguagePlugin>> {
    vec![
        Arc::new(Toy {
            id: "alpha",
            extension: ".alpha",
            excluded: &["out", "gen"],
            trees: &["deps"],
        }),
        Arc::new(Toy {
            id: "beta",
            extension: ".beta",
            excluded: &["gen"],
            trees: &[],
        }),
    ]
}

struct Walked {
    files: BTreeMap<String, WalkedFile>,
    gaps: BTreeMap<String, WalkGapReason>,
    summary: WalkSummary,
}

impl Walked {
    fn file(&self, path: &str) -> &WalkedFile {
        self.files
            .get(path)
            .unwrap_or_else(|| panic!("{path} not listed; listed: {:?}", self.paths()))
    }

    fn paths(&self) -> Vec<&str> {
        self.files.keys().map(String::as_str).collect()
    }

    fn lists(&self, path: &str) -> bool {
        self.files.contains_key(path)
    }

    fn checkout_of(&self, path: &str) -> &crosscut_contracts::walk::WalkedCheckout {
        &self.summary.checkouts[self.file(path).checkout]
    }
}

fn walk_with(root: &Path, plugins: &[Arc<dyn LanguagePlugin>]) -> Walked {
    walk_under(root, plugins, &WalkSettings::default())
}

fn walk_under(root: &Path, plugins: &[Arc<dyn LanguagePlugin>], settings: &WalkSettings) -> Walked {
    let mut files = BTreeMap::new();
    let mut gaps = BTreeMap::new();
    let summary = CheckoutWalker::new()
        .walk(
            &RequestContext::interactive(),
            root,
            Selection { plugins, settings },
            &mut |event| match event {
                WalkEvent::File(file) => {
                    let previous = files.insert(file.path.as_str().to_owned(), file);
                    assert!(previous.is_none(), "a file was listed twice");
                }
                WalkEvent::Gap(gap) => {
                    gaps.insert(gap.path, gap.reason);
                }
            },
        )
        .unwrap_or_else(|error| panic!("walk of {} failed: {error:?}", root.display()));
    Walked {
        files,
        gaps,
        summary,
    }
}

fn walk(root: &Path) -> Walked {
    walk_with(root, &plugins())
}

fn write(path: &Path, text: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, text).unwrap();
}

/// A junction at `link` to `target`; a junction needs no privilege, unlike a symbolic link.
fn junction(link: &Path, target: &Path) {
    let status = Command::new("cmd")
        .args(["/c", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .output()
        .expect("run mklink");
    assert!(status.status.success(), "mklink failed: {status:?}");
}

#[test]
fn a_checkout_lists_tracked_and_untracked_files_with_their_stat_and_drops_ignored_ones() {
    for_each_root("walk-checkout", |scratch| {
        let repo = init_repository(&scratch.join("app"));
        write(&repo.join("code/main.alpha"), "fn main\n");
        write(&repo.join("code/util.beta"), "util\n");
        write(&repo.join("edited.txt"), "before\n");
        write(&repo.join("gone.txt"), "deleted later\n");
        write(
            &repo.join(".gitignore"),
            "*.log\nignored-dir/\n!ignored-dir/keep.txt\n",
        );
        write(&repo.join("ignored-dir/tracked.txt"), "tracked anyway\n");
        git(&repo, &["add", "."]);
        git(&repo, &["add", "-f", "ignored-dir/tracked.txt"]);
        git(&repo, &["commit", "-q", "-m", "files"]);

        fs::write(repo.join("edited.txt"), "after, and longer\n").unwrap();
        fs::remove_file(repo.join("gone.txt")).unwrap();
        write(&repo.join("new.alpha"), "untracked\n");
        write(&repo.join("staged.txt"), "staged\n");
        git(&repo, &["add", "staged.txt"]);
        write(&repo.join("build.log"), "ignored\n");
        write(&repo.join("ignored-dir/inside.alpha"), "ignored\n");
        write(
            &repo.join("ignored-dir/keep.txt"),
            "a parent's exclusion wins\n",
        );
        write(&repo.join("ignored-dir/deeper/x.alpha"), "ignored\n");

        let walked = walk(&repo);

        for listed in [
            "README.txt",
            "src/lib.txt",
            "code/main.alpha",
            "edited.txt",
            "new.alpha",
            "staged.txt",
            "ignored-dir/tracked.txt",
        ] {
            let file = walked.file(listed);
            let metadata = fs::metadata(repo.join(listed)).unwrap();
            assert_eq!(file.stat.size, metadata.len(), "{listed}");
            assert_eq!(
                file.stat.modified_ticks,
                std::os::windows::fs::MetadataExt::last_write_time(&metadata),
                "{listed}"
            );
            assert_ne!(file.stat.changed_ticks, 0, "{listed}");
        }
        assert_eq!(
            walked.file("new.alpha").language,
            Some(LanguageId("alpha".into()))
        );
        assert_eq!(
            walked.file("code/util.beta").language,
            Some(LanguageId("beta".into()))
        );
        assert_eq!(walked.file("README.txt").language, None);
        assert!(walked.lists(".gitignore"));
        for absent in [
            "gone.txt",
            "build.log",
            "ignored-dir/inside.alpha",
            "ignored-dir/keep.txt",
            "ignored-dir/deeper/x.alpha",
        ] {
            assert!(!walked.lists(absent), "{absent} should not be listed");
        }
        assert!(!walked.paths().iter().any(|p| p.starts_with(".git/")));

        assert_eq!(walked.summary.checkouts.len(), 1);
        let root = &walked.summary.checkouts[0];
        assert_eq!(root.relative_root, None);
        assert_eq!(root.nested, None);
        let head_tree = git(&repo, &["rev-parse", "HEAD^{tree}"]);
        let git_info = root.git.as_ref().expect("a Git checkout");
        assert_eq!(git_info.head_tree.as_ref().unwrap().0, head_tree.trim());
        assert!(walked.gaps.is_empty(), "unexpected gaps: {:?}", walked.gaps);
    });
}

#[test]
fn tracked_paths_match_the_index_without_regard_to_case_when_git_ignores_case() {
    for_each_root("walk-case", |scratch| {
        let repo = init_repository(&scratch.join("app"));
        assert_eq!(git(&repo, &["config", "core.ignorecase"]).trim(), "true");
        write(&repo.join(".gitignore"), "*.log\nbuild/\n");
        write(&repo.join("Logs/keep.log"), "tracked, though ignored\n");
        write(&repo.join("Build/out.txt"), "tracked, though ignored\n");
        git(&repo, &["add", ".gitignore"]);
        git(&repo, &["add", "-f", "Logs/keep.log", "Build/out.txt"]);
        git(&repo, &["commit", "-q", "-m", "tracked"]);
        // Renamed on disk only; Git still tracks them under the index's spelling.
        for (from, to) in [("Logs", "logs"), ("Build", "build")] {
            fs::rename(repo.join(from), repo.join("renaming")).unwrap();
            fs::rename(repo.join("renaming"), repo.join(to)).unwrap();
        }
        write(&repo.join("build/stray.txt"), "untracked and ignored\n");
        let status = git(&repo, &["status", "--porcelain"]);
        assert!(status.trim().is_empty(), "Git calls them tracked: {status}");

        let walked = walk(&repo);
        assert!(walked.lists("logs/keep.log"), "{:?}", walked.paths());
        assert!(walked.lists("build/out.txt"), "{:?}", walked.paths());
        assert!(!walked.lists("build/stray.txt"));
    });
}

#[test]
fn tracked_paths_match_the_index_exactly_when_git_heeds_case() {
    for_each_root("walk-case-exact", |scratch| {
        let repo = init_repository(&scratch.join("app"));
        git(&repo, &["config", "core.ignorecase", "false"]);
        write(&repo.join(".gitignore"), "*.log\n");
        write(&repo.join("Logs/keep.log"), "tracked, though ignored\n");
        git(&repo, &["add", ".gitignore"]);
        git(&repo, &["add", "-f", "Logs/keep.log"]);
        git(&repo, &["commit", "-q", "-m", "tracked"]);
        assert!(walk(&repo).lists("Logs/keep.log"));

        // Under another spelling the file is not the tracked one, so the ignore rule drops it.
        fs::rename(repo.join("Logs"), repo.join("renaming")).unwrap();
        fs::rename(repo.join("renaming"), repo.join("logs")).unwrap();
        let walked = walk(&repo);
        assert!(!walked.lists("logs/keep.log"), "{:?}", walked.paths());
        assert!(!walked.lists("Logs/keep.log"), "{:?}", walked.paths());
    });
}

#[test]
fn exclusions_drop_only_their_plugins_files_unless_every_plugin_excludes_the_directory() {
    for_each_root("walk-exclusions", |scratch| {
        let repo = init_repository(&scratch.join("app"));
        write(&repo.join("out/built.alpha"), "excluded for alpha\n");
        write(&repo.join("OUT2/Out/upper.ALPHA"), "excluded, any case\n");
        write(&repo.join("out/kept.beta"), "beta does not exclude out\n");
        write(&repo.join("out/modules.txt"), "no plugin owns this\n");
        write(
            &repo.join("gen/generated.beta"),
            "every plugin excludes gen\n",
        );
        write(
            &repo.join("gen/notes.txt"),
            "inside a directory every plugin excludes\n",
        );
        write(
            &repo.join("src/gen.alpha"),
            "a file named like an exclusion\n",
        );
        git(&repo, &["add", "out/built.alpha", "gen/notes.txt"]);

        let walked = walk(&repo);

        for kept in ["out/kept.beta", "out/modules.txt", "src/gen.alpha"] {
            assert!(walked.lists(kept), "{kept} should be listed");
        }
        for dropped in [
            "out/built.alpha",
            "OUT2/Out/upper.ALPHA",
            "gen/generated.beta",
            "gen/notes.txt",
        ] {
            assert!(!walked.lists(dropped), "{dropped} should be excluded");
        }

        // With no plugins nothing is excluded.
        let unfiltered = walk_with(&repo, &[]);
        for path in ["out/built.alpha", "gen/notes.txt", "gen/generated.beta"] {
            assert!(
                unfiltered.lists(path),
                "{path} should be listed without plugins"
            );
            assert_eq!(unfiltered.file(path).language, None);
        }
    });
}

#[test]
fn a_tree_one_plugin_declares_is_skipped_for_every_file() {
    for_each_root("walk-trees", |scratch| {
        let repo = init_repository(&scratch.join("app"));
        let plain = scratch.join("plain");
        for root in [&repo, &plain] {
            write(&root.join("deps/pkg/index.beta"), "another plugin's file\n");
            write(&root.join("deps/pkg/manifest.txt"), "no plugin owns this\n");
            write(&root.join("src/DEPS/x.txt"), "any case, any depth\n");
            write(&root.join("src/deps.txt"), "a file named like a tree\n");
        }
        git(&repo, &["add", "deps/pkg/manifest.txt"]);

        for root in [&repo, &plain] {
            let walked = walk(root);
            for dropped in [
                "deps/pkg/index.beta",
                "deps/pkg/manifest.txt",
                "src/DEPS/x.txt",
            ] {
                assert!(!walked.lists(dropped), "{dropped} should be skipped");
            }
            assert!(walked.lists("src/deps.txt"));
            // Without the plugin that declares it, the tree is listed.
            let without = walk_with(root, &plugins()[1..]);
            assert!(without.lists("deps/pkg/manifest.txt"));
        }
    });
}

fn patterns(list: &[&str]) -> Vec<String> {
    list.iter().map(|&p| p.to_owned()).collect()
}

/// The workspace's settings decide last: `include` lists a file past Git's ignore rules and
/// every kind of plugin exclusion, `exclude` drops one they would list, `include` wins over
/// `exclude`, `!` takes a file back out of either list, and the settings file is always
/// listed. Matching ignores case, and a pattern without a slash before its end matches at
/// any depth.
#[test]
fn walk_settings_force_files_in_and_out_past_git_and_the_plugins() {
    for_each_root("walk-settings", |scratch| {
        let repo = init_repository(&scratch.join("app"));
        let plain = scratch.join("plain");
        let files = [
            "deps/pkg/cli.alpha",
            "deps/pkg/other.alpha",
            "deps/deeper/x.gen.alpha",
            "out/built.alpha",
            "generated/a.alpha",
            "generated/b.alpha",
            "Assets/big.txt",
            "Assets/keep.txt",
            "src/Form.Designer.alpha",
            "src/Form.alpha",
            "logs/keep.txt",
            "logs/noise.txt",
            "sub/crosscut.toml",
            "crosscut.toml",
        ];
        for root in [&repo, &plain] {
            for file in files {
                write(&root.join(file), "x\n");
            }
        }
        write(&repo.join(".gitignore"), "generated/\ncrosscut.toml\n");
        git(&repo, &["add", "-A"]);
        let settings = WalkSettings {
            include: patterns(&[
                "deps/pkg/cli.alpha",
                "/out/",
                "generated/a.alpha",
                "Assets/keep.txt",
            ]),
            exclude: patterns(&[
                "assets/",
                "**/*.designer.alpha",
                "logs/",
                "!logs/keep.txt",
                "*.toml",
            ]),
        };
        for root in [&repo, &plain] {
            let walked = walk_under(root, &plugins(), &settings);
            let mut listed = vec![
                "deps/pkg/cli.alpha",
                "out/built.alpha",
                "Assets/keep.txt",
                "src/Form.alpha",
                "logs/keep.txt",
                "crosscut.toml",
            ];
            if root == &repo {
                // The repository also holds what `init_repository` commits.
                listed.extend([
                    "generated/a.alpha",
                    ".gitignore",
                    "README.txt",
                    "src/lib.txt",
                ]);
            } else {
                // Without Git nothing ignores `generated`.
                listed.extend(["generated/a.alpha", "generated/b.alpha"]);
            }
            listed.sort();
            assert_eq!(walked.paths(), listed, "{}", root.display());
            assert_eq!(
                walked.file("out/built.alpha").language,
                Some(LanguageId("alpha".into()))
            );
            // A pattern without an inner slash matches at any depth, so it reaches into every
            // directory, a declared tree included.
            let anywhere = WalkSettings {
                include: patterns(&["*.GEN.alpha"]),
                exclude: Vec::new(),
            };
            let walked = walk_under(root, &plugins(), &anywhere);
            assert!(walked.lists("deps/deeper/x.gen.alpha"));
            assert!(!walked.lists("deps/pkg/cli.alpha"));
            // Without settings, the plugins and Git decide as before.
            let plain_walk = walk(root);
            for path in ["deps/pkg/cli.alpha", "out/built.alpha", "generated/a.alpha"] {
                assert_eq!(
                    plain_walk.lists(path),
                    root == &plain && path.starts_with("gen"),
                    "{path}"
                );
            }
            assert!(plain_walk.lists("Assets/big.txt") && plain_walk.lists("logs/noise.txt"));
        }
    });
}

#[test]
fn a_root_that_is_gone_is_an_error_not_an_empty_listing() {
    for_each_root("walk-missing", |scratch| {
        let walk_result = |root: &Path| {
            CheckoutWalker::new().walk(
                &RequestContext::interactive(),
                root,
                Selection {
                    plugins: &plugins(),
                    settings: &WalkSettings::default(),
                },
                &mut |_| {},
            )
        };
        let gone = scratch.join("gone");
        assert!(matches!(walk_result(&gone), Err(ProbeError::NotFound)));
        let file = scratch.join("file.txt");
        write(&file, "not a directory\n");
        assert!(matches!(walk_result(&file), Err(ProbeError::NotADirectory)));
        // A removed worktree: its directory and `.git` file are gone.
        let repo = init_repository(&scratch.join("app"));
        let worktree = scratch.join("wt");
        add_worktree(&repo, &worktree, "wt");
        fs::remove_dir_all(&worktree).unwrap();
        assert!(matches!(walk_result(&worktree), Err(ProbeError::NotFound)));
    });
}

#[test]
fn a_root_that_cannot_be_listed_is_an_error_not_an_empty_listing() {
    for_each_root("walk-unlistable", |scratch| {
        for root in [init_repository(&scratch.join("app")), scratch.join("plain")] {
            write(&root.join("a.txt"), "x\n");
            deny_listing(&root, true);
            let result = CheckoutWalker::new().walk(
                &RequestContext::interactive(),
                &root,
                Selection {
                    plugins: &plugins(),
                    settings: &WalkSettings::default(),
                },
                &mut |_| {},
            );
            deny_listing(&root, false);
            assert!(
                matches!(result, Err(ProbeError::Io(_))),
                "{}: {result:?}",
                root.display()
            );
        }
    });
}

#[test]
fn a_root_removed_or_replaced_while_it_is_walked_is_an_error() {
    for_each_root("walk-removed", |scratch| {
        let roots = [
            (init_repository(&scratch.join("app")), false),
            (scratch.join("plain"), false),
            (init_repository(&scratch.join("replaced-app")), true),
            (scratch.join("replaced-plain"), true),
        ];
        for (root, replace) in roots {
            for name in ["a.txt", "b/c.txt", "d/e.txt"] {
                write(&root.join(name), "x\n");
            }
            let mut removed = false;
            let result = CheckoutWalker::new().walk(
                &RequestContext::interactive(),
                &root,
                Selection {
                    plugins: &plugins(),
                    settings: &WalkSettings::default(),
                },
                &mut |_| {
                    if !removed {
                        fs::remove_dir_all(&root).unwrap();
                        if replace {
                            fs::create_dir(&root).unwrap();
                        }
                        removed = true;
                    }
                },
            );
            assert!(removed);
            assert!(
                matches!(result, Err(ProbeError::NotFound)),
                "{}: {result:?}",
                root.display()
            );
        }
    });
}

#[test]
fn an_ignore_file_that_cannot_be_read_is_a_gap() {
    for_each_root("walk-ignore-unreadable", |scratch| {
        let repo = init_repository(&scratch.join("app"));
        write(&repo.join(".gitignore"), "*.log\n");
        write(
            &repo.join("sub/x.log"),
            "ignored only by the root's rules\n",
        );
        write(&repo.join("top.log"), "ignored\n");
        let in_tree = repo.join("sub/.gitignore");
        write(&in_tree, "!x.log\n");
        let info_exclude = repo.join(".git/info/exclude");
        write(&info_exclude, "secret.txt\n");
        let excludes_file = scratch.join("excludes");
        write(&excludes_file, "private.txt\n");
        git(
            &repo,
            &[
                "config",
                "core.excludesFile",
                excludes_file.to_str().unwrap(),
            ],
        );
        write(&repo.join("secret.txt"), "ignored by info/exclude\n");
        write(&repo.join("private.txt"), "ignored by core.excludesFile\n");

        let unreadable_ignore_gap = |walked: &Walked, source: &Path| {
            let reason = walked.gaps.get("").unwrap_or_else(|| {
                panic!(
                    "{}: no gap at the checkout root: {:?}",
                    source.display(),
                    walked.gaps
                )
            });
            assert!(
                matches!(reason, WalkGapReason::Unreadable(why) if why.starts_with("ignore rules")),
                "{reason:?}"
            );
        };
        for source in [&in_tree, &info_exclude, &excludes_file] {
            deny_reading(source, true);
            let walked = walk(&repo);
            deny_reading(source, false);
            unreadable_ignore_gap(&walked, source);
            assert!(!walked.lists("top.log"));
        }
        // A file another process holds without sharing.
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            let locked = fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(&in_tree)
                .unwrap();
            let walked = walk(&repo);
            drop(locked);
            unreadable_ignore_gap(&walked, &in_tree);
        }
        // Readable again, the same checkout has no gap and every rule applies.
        let walked = walk(&repo);
        assert!(walked.gaps.is_empty(), "{:?}", walked.gaps);
        for ignored in ["top.log", "secret.txt", "private.txt"] {
            assert!(!walked.lists(ignored), "{ignored}");
        }
        assert!(walked.lists("sub/x.log"));
    });
}

/// Makes the file `path` unreadable to everyone, or readable again.
fn deny_reading(path: &Path, deny: bool) {
    deny_access(path, deny, "(R)", "000", "644");
}

/// Makes the directory `path` impossible to list, though its entries can still be opened by
/// name, or listable again.
fn deny_listing(path: &Path, deny: bool) {
    deny_access(path, deny, "(RD)", "300", "755");
}

#[allow(
    unused_variables,
    reason = "each platform reads only its own form of the right"
)]
fn deny_access(path: &Path, deny: bool, right: &str, denied_mode: &str, mode: &str) {
    #[cfg(windows)]
    let status = {
        // `*S-1-1-0` is Everyone, named by SID so the locale does not matter.
        let denied = format!("*S-1-1-0:{right}");
        let rule = if deny {
            ["/deny", denied.as_str()]
        } else {
            ["/remove:d", "*S-1-1-0"]
        };
        Command::new("icacls")
            .arg(path)
            .args(rule)
            .output()
            .unwrap()
    };
    #[cfg(not(windows))]
    let status = Command::new("chmod")
        .arg(if deny { denied_mode } else { mode })
        .arg(path)
        .output()
        .unwrap();
    assert!(status.status.success(), "{status:?}");
}

#[test]
fn a_conflicted_file_is_listed() {
    for_each_root("walk-conflict", |scratch| {
        let repo = init_repository(&scratch.join("app"));
        write(&repo.join("both.txt"), "base\n");
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "base"]);
        git(&repo, &["checkout", "-q", "-b", "other"]);
        fs::write(repo.join("both.txt"), "other\n").unwrap();
        git(&repo, &["commit", "-q", "-am", "other"]);
        git(&repo, &["checkout", "-q", "main"]);
        fs::write(repo.join("both.txt"), "main\n").unwrap();
        git(&repo, &["commit", "-q", "-am", "main"]);
        let merge = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@localhost",
                "merge",
                "other",
            ])
            .output()
            .unwrap();
        assert!(!merge.status.success(), "the merge should conflict");

        let walked = walk(&repo);
        let conflicted = walked.file("both.txt");
        assert_eq!(
            conflicted.stat.size,
            fs::metadata(repo.join("both.txt")).unwrap().len()
        );
        assert!(walked.lists("README.txt"));
    });
}

#[test]
fn nested_checkouts_are_walked_under_their_own_rules_and_another_worktree_is_not_entered() {
    for_each_root("walk-nested", |scratch| {
        let (superproject, _) = superproject_with_submodule(scratch);
        // An independent repository beneath the checkout, untracked by it.
        let vendored = init_repository(&superproject.join("vendor/tool"));
        write(&vendored.join(".gitignore"), "secret.txt\n");
        write(
            &vendored.join("secret.txt"),
            "ignored by the nested repository only\n",
        );
        write(
            &superproject.join("secret.txt"),
            "not ignored by the superproject\n",
        );
        // An independent repository the superproject ignores.
        write(&superproject.join(".gitignore"), "hidden/\n");
        init_repository(&superproject.join("hidden/repo"));
        // A linked worktree of the superproject placed inside it.
        add_worktree(&superproject, &superproject.join("wt"), "inner");
        // Another, placed inside the nested repository.
        add_worktree(&superproject, &vendored.join("wt"), "deeper");

        let walked = walk(&superproject);

        let sub_checkout = walked.checkout_of("libs/lib/src/lib.txt");
        assert_eq!(sub_checkout.nested, Some(NestedKind::Submodule));
        assert_eq!(
            sub_checkout.relative_root.as_ref().unwrap().as_str(),
            "libs/lib"
        );
        assert!(sub_checkout.git.is_some());

        let tool = walked.checkout_of("vendor/tool/README.txt");
        assert_eq!(tool.nested, Some(NestedKind::Repository));
        assert!(!walked.lists("vendor/tool/secret.txt"));
        assert!(walked.lists("secret.txt"));

        assert!(!walked.paths().iter().any(|p| p.starts_with("hidden/")));
        for worktree in ["wt/", "vendor/tool/wt/"] {
            assert!(
                !walked.paths().iter().any(|p| p.starts_with(worktree)),
                "{:?}",
                walked.paths()
            );
        }
        assert_eq!(
            walked.summary.checkouts.len(),
            3,
            "{:?}",
            walked.summary.checkouts
        );
        assert_eq!(walked.checkout_of("README.txt").relative_root, None);
        assert!(
            !walked
                .paths()
                .iter()
                .any(|p| p.contains("/.git/") || p.ends_with("/.git"))
        );
    });
}

#[test]
fn a_plain_directory_lists_everything_and_walks_a_repository_inside_it() {
    for_each_root("walk-plain", |scratch| {
        let plain = scratch.join("plain");
        write(&plain.join("a.alpha"), "alpha\n");
        write(&plain.join("deep/er/b.txt"), "text\n");
        write(&plain.join("out/c.alpha"), "excluded for alpha\n");
        write(&plain.join("gen/d.txt"), "excluded by every plugin\n");
        write(&plain.join("x.log"), "Git's rules do not apply here\n");
        write(&plain.join(".gitignore"), "*.log\n");
        init_repository(&plain.join("inner"));

        let walked = walk(&plain);

        for listed in ["a.alpha", "deep/er/b.txt", "x.log", ".gitignore"] {
            assert_ne!(walked.file(listed).stat.changed_ticks, 0);
        }
        assert!(!walked.lists("out/c.alpha"));
        assert!(!walked.lists("gen/d.txt"));
        assert!(walked.summary.checkouts[0].git.is_none());
        assert_eq!(
            walked.checkout_of("inner/README.txt").nested,
            Some(NestedKind::Repository)
        );
    });
}

#[test]
fn links_are_reported_as_gaps_and_not_followed() {
    for_each_root("walk-links", |scratch| {
        let target = scratch.join("target");
        write(&target.join("outside.alpha"), "outside the checkout\n");
        let repo = init_repository(&scratch.join("app"));
        junction(&repo.join("linked"), &target);
        let plain = scratch.join("plain");
        write(&plain.join("own.txt"), "own\n");
        junction(&plain.join("linked"), &target);

        for root in [&repo, &plain] {
            let walked = walk(root);
            assert_eq!(
                walked.gaps.get("linked"),
                Some(&WalkGapReason::Link),
                "{:?}",
                walked.gaps
            );
            assert!(!walked.paths().iter().any(|p| p.starts_with("linked")));
        }
    });
}

#[test]
fn a_name_that_cannot_be_a_workspace_path_is_a_gap() {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    for_each_root("walk-names", |scratch| {
        // An unpaired surrogate: a valid Windows name that is not Unicode.
        let name = OsString::from_wide(&[0xD800, u16::from(b'x')]);
        let plain = scratch.join("plain");
        write(&plain.join("fine.txt"), "fine\n");
        fs::write(plain.join(&name), "odd\n").unwrap();
        let repo = init_repository(&scratch.join("app"));
        fs::write(repo.join(&name), "odd\n").unwrap();
        let odd_dir = repo.join("dir").join(&name);
        fs::create_dir_all(&odd_dir).unwrap();
        fs::write(odd_dir.join("inside.txt"), "beneath an odd name\n").unwrap();

        let walked = walk(&plain);
        assert!(walked.lists("fine.txt"));
        assert_eq!(walked.files.len(), 1, "{:?}", walked.paths());
        let unrepresentable = |walked: &Walked| {
            walked
                .gaps
                .values()
                .filter(|r| **r == WalkGapReason::UnrepresentableName)
                .count()
        };
        assert_eq!(unrepresentable(&walked), 1, "{:?}", walked.gaps);

        // Inside a checkout the rest is still walked.
        let walked = walk(&repo);
        assert!(walked.lists("README.txt") && walked.lists("src/lib.txt"));
        assert_eq!(unrepresentable(&walked), 2, "{:?}", walked.gaps);
        assert!(!walked.paths().iter().any(|p| p.contains("inside.txt")));
    });
}

#[test]
fn conversion_settings_differ_exactly_when_their_inputs_do() {
    for_each_root("walk-conversion", |scratch| {
        let repo = init_repository(&scratch.join("app"));
        git(&repo, &["config", "core.autocrlf", "false"]);
        write(&repo.join(".gitattributes"), "*.txt text\n");
        git(&repo, &["add", ".gitattributes"]);
        git(&repo, &["commit", "-q", "-m", "attributes"]);
        let sibling = scratch.join("sibling");
        add_worktree(&repo, &sibling, "sibling");
        let conversion = |root: &Path| {
            walk(root).summary.checkouts[0]
                .git
                .as_ref()
                .unwrap()
                .conversion
        };

        let first = conversion(&repo);
        assert_eq!(
            first,
            conversion(&sibling),
            "same settings, same conversion"
        );

        write(&sibling.join("src/.gitattributes"), "*.txt eol=crlf\n");
        assert_ne!(
            first,
            conversion(&sibling),
            "an added attributes file changes it"
        );
        fs::remove_file(sibling.join("src/.gitattributes")).unwrap();
        assert_eq!(first, conversion(&sibling));

        git(&repo, &["config", "core.autocrlf", "true"]);
        assert_ne!(first, conversion(&repo), "core.autocrlf changes it");
        git(&repo, &["config", "core.autocrlf", "false"]);
        git(&repo, &["config", "core.symlinks", "false"]);
        assert_ne!(first, conversion(&repo), "core.symlinks changes it");
        git(&repo, &["config", "--unset", "core.symlinks"]);
        git(&repo, &["config", "filter.demo.clean", "cat"]);
        assert_ne!(first, conversion(&repo), "a filter driver changes it");
        git(&repo, &["config", "--unset", "filter.demo.clean"]);
        fs::create_dir_all(repo.join(".git/info")).unwrap();
        fs::write(repo.join(".git/info/attributes"), "*.md text\n").unwrap();
        assert_ne!(
            first,
            conversion(&sibling),
            "info/attributes in the common directory changes it"
        );
        assert!(git(&repo, &["worktree", "list"]).contains(&git_path(&sibling)));
    });
}

#[test]
fn a_nested_repository_inside_a_tracked_directory_is_its_own_checkout() {
    for_each_root("walk-nested-tracked", |scratch| {
        let repo = init_repository(&scratch.join("app"));
        // The parent tracks a file inside the directory before it becomes a repository.
        write(&repo.join("tools/inner/old.txt"), "tracked by the parent\n");
        write(&repo.join("tools/a.txt"), "tracked by the parent\n");
        git(&repo, &["add", "tools"]);
        git(&repo, &["commit", "-q", "-m", "tools"]);
        init_repository(&repo.join("tools/inner"));

        let walked = walk(&repo);
        assert_eq!(walked.checkout_of("tools/a.txt").relative_root, None);
        let nested = walked.checkout_of("tools/inner/README.txt");
        assert_eq!(
            nested.relative_root.as_ref().map(WorkspacePath::as_str),
            Some("tools/inner")
        );
        // Tracked paths beneath it do not make it a submodule; only a gitlink does.
        assert_eq!(nested.nested, Some(NestedKind::Repository));
        assert_eq!(
            walked.checkout_of("tools/inner/old.txt").relative_root,
            nested.relative_root,
            "{:?}",
            walked.paths()
        );
        assert_eq!(walked.summary.checkouts.len(), 2);
    });
}

#[test]
fn a_nested_checkout_that_cannot_be_read_is_a_gap_and_the_rest_is_walked() {
    for_each_root("walk-nested-broken", |scratch| {
        let repo = init_repository(&scratch.join("app"));
        let corrupt = init_repository(&repo.join("corrupt"));
        fs::write(corrupt.join(".git/index"), b"not an index").unwrap();
        let headless = init_repository(&repo.join("headless"));
        let branch = git(&headless, &["symbolic-ref", "HEAD"]);
        fs::write(
            headless.join(".git").join(branch.trim()),
            "0123456789012345678901234567890123456789\n",
        )
        .unwrap();

        let walked = walk(&repo);
        assert!(walked.lists("README.txt"));
        for broken in ["corrupt", "headless"] {
            assert!(
                matches!(walked.gaps.get(broken), Some(WalkGapReason::Unreadable(_))),
                "{broken}: {:?}",
                walked.gaps
            );
            assert!(
                !walked.paths().iter().any(|p| p.starts_with(broken)),
                "{:?}",
                walked.paths()
            );
        }
        assert_eq!(walked.summary.checkouts.len(), 1);

        // One whose directory cannot be listed is a gap too, and no checkout of the walk.
        let unlistable = init_repository(&repo.join("unlistable"));
        for broken in [&corrupt, &headless] {
            fs::remove_dir_all(broken).unwrap();
        }
        deny_listing(&unlistable, true);
        let walked = walk(&repo);
        deny_listing(&unlistable, false);
        assert!(
            matches!(
                walked.gaps.get("unlistable"),
                Some(WalkGapReason::Unreadable(_))
            ),
            "{:?}",
            walked.gaps
        );
        assert_eq!(walked.summary.checkouts.len(), 1);
    });
}

#[test]
fn ignored_and_index_only_attributes_files_count_toward_the_conversion() {
    for_each_root("walk-conversion-sources", |scratch| {
        let repo = init_repository(&scratch.join("app"));
        write(&repo.join(".gitignore"), "/src/.gitattributes\n");
        git(&repo, &["add", ".gitignore"]);
        git(&repo, &["commit", "-q", "-m", "ignore"]);
        let sibling = scratch.join("sibling");
        add_worktree(&repo, &sibling, "sibling");
        let conversion = |root: &Path| {
            walk(root).summary.checkouts[0]
                .git
                .as_ref()
                .unwrap()
                .conversion
        };
        let first = conversion(&repo);
        assert_eq!(first, conversion(&sibling));

        // Git applies an attributes file that is itself ignored.
        write(&repo.join("src/.gitattributes"), "* text\n");
        assert_ne!(first, conversion(&repo));
        fs::remove_file(repo.join("src/.gitattributes")).unwrap();
        assert_eq!(first, conversion(&repo));

        // A tracked attributes file deleted from disk still applies from the index, so this
        // checkout's settings differ from its sibling's, which never had one.
        write(&repo.join(".gitattributes"), "* text\n");
        git(&repo, &["add", ".gitattributes"]);
        fs::remove_file(repo.join(".gitattributes")).unwrap();
        assert_ne!(conversion(&repo), conversion(&sibling));
    });
}

struct Flag(AtomicBool);

impl CancelSignal for Flag {
    fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    fn cancelled(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(std::future::poll_fn(
            |context: &mut std::task::Context<'_>| {
                if self.is_cancelled() {
                    std::task::Poll::Ready(())
                } else {
                    context.waker().wake_by_ref();
                    std::task::Poll::Pending
                }
            },
        ))
    }
}

#[test]
fn a_cancelled_walk_stops_and_reports_the_interruption() {
    for_each_root("walk-cancel", |scratch| {
        let repo = init_repository(&scratch.join("app"));
        for i in 0..2000 {
            write(&repo.join(format!("many/d{}/f{i}.txt", i % 40)), "x\n");
        }
        let plain = scratch.join("plain");
        for i in 0..2000 {
            write(&plain.join(format!("d{}/f{i}.txt", i % 40)), "x\n");
        }
        for root in [&repo, &plain] {
            let flag = Arc::new(Flag(AtomicBool::new(false)));
            let mut cx = RequestContext::interactive();
            cx.cancel = flag.clone();
            let seen = AtomicUsize::new(0);
            let after_cancel = AtomicUsize::new(0);
            let started = Instant::now();
            let result = CheckoutWalker::new().walk(
                &cx,
                root,
                Selection {
                    plugins: &plugins(),
                    settings: &WalkSettings::default(),
                },
                &mut |_| {
                    if flag.is_cancelled() {
                        after_cancel.fetch_add(1, Ordering::Relaxed);
                    }
                    if seen.fetch_add(1, Ordering::Relaxed) == 100 {
                        flag.0.store(true, Ordering::Relaxed);
                    }
                },
            );
            assert!(
                matches!(
                    result,
                    Err(ProbeError::Interrupted(Interruption::Cancelled))
                ),
                "{result:?}"
            );
            assert!(
                seen.load(Ordering::Relaxed) < 2000,
                "the walk ran to the end"
            );
            assert_eq!(
                after_cancel.load(Ordering::Relaxed),
                0,
                "visits continued after the stop"
            );
            assert!(started.elapsed() < Duration::from_secs(10));
        }
    });
}

/// Walks the checkout `CROSSCUT_WALK_ROOT` names and prints what it found and how long it
/// took. With `CROSSCUT_WALK_READ` set it then reads and hashes every listed file, the cost a
/// new worktree pays once. Writes nothing. Not run by default.
#[test]
#[ignore = "needs CROSSCUT_WALK_ROOT; a measurement, not a check"]
fn walk_a_named_checkout() {
    let root = std::env::var_os("CROSSCUT_WALK_ROOT").expect("set CROSSCUT_WALK_ROOT");
    for run in 0..3 {
        let started = Instant::now();
        let walked = walk_with(Path::new(&root), &[]);
        eprintln!(
            "run {run}: {} files, {} gaps, {} checkouts, {:?}",
            walked.files.len(),
            walked.gaps.len(),
            walked.summary.checkouts.len(),
            started.elapsed()
        );
        if std::env::var_os("CROSSCUT_WALK_READ").is_some() {
            let started = Instant::now();
            let mut bytes = 0u64;
            for path in walked.files.keys() {
                let content = fs::read(Path::new(&root).join(path)).unwrap_or_default();
                bytes += content.len() as u64;
                std::hint::black_box(blake3::hash(&content));
            }
            eprintln!(
                "run {run}: read and hashed {bytes} bytes in {:?}",
                started.elapsed()
            );
        }
    }
}

/// What a walk of `paths` lists, keyed by path.
fn walk_paths_under(
    root: &Path,
    settings: &WalkSettings,
    paths: &[&str],
) -> BTreeMap<String, WalkedFile> {
    let plugins = plugins();
    let paths: Vec<WorkspacePath> = paths
        .iter()
        .map(|p| WorkspacePath::new(p).expect("a workspace path"))
        .collect();
    let mut files = BTreeMap::new();
    CheckoutWalker::new()
        .walk_paths(
            &RequestContext::interactive(),
            root,
            Selection {
                plugins: &plugins,
                settings,
            },
            &paths,
            &mut |event| {
                if let WalkEvent::File(file) = event {
                    files.insert(file.path.as_str().to_owned(), file);
                }
            },
        )
        .unwrap_or_else(|error| panic!("walk of paths failed: {error:?}"));
    files
}

/// A walk of paths lists exactly what the whole walk lists at or beneath each path, through
/// every rule the whole walk applies: Git's ignores, tracked files beneath an ignored
/// directory, the plugins' exclusions and trees, the settings' patterns, nested checkouts
/// under their own rules, an ignored nested repository and worktrees that are not entered.
#[test]
fn a_walk_of_paths_lists_what_the_whole_walk_lists_beneath_each_path() {
    for_each_root("walk-paths", |scratch| {
        let (superproject, _) = superproject_with_submodule(scratch);
        let vendored = init_repository(&superproject.join("vendor/tool"));
        write(&vendored.join(".gitignore"), "secret.txt\n");
        write(&vendored.join("secret.txt"), "ignored by the nested one\n");
        write(&superproject.join("secret.txt"), "not ignored here\n");
        write(&superproject.join(".gitignore"), "hidden/\nbuild/\n*.log\n");
        init_repository(&superproject.join("hidden/repo"));
        write(
            &superproject.join("build/kept.alpha"),
            "tracked though ignored\n",
        );
        git(&superproject, &["add", "-f", "build/kept.alpha"]);
        write(&superproject.join("build/dropped.alpha"), "ignored\n");
        write(&superproject.join("app.log"), "ignored\n");
        write(&superproject.join("src/a.alpha"), "a\n");
        write(
            &superproject.join("src/out/b.alpha"),
            "excluded for alpha\n",
        );
        write(&superproject.join("src/out/b.beta"), "kept for beta\n");
        write(&superproject.join("deps/pkg/c.alpha"), "a tree\n");
        write(&superproject.join("deps/pkg/keep.alpha"), "included\n");
        write(
            &superproject.join("gen/d.txt"),
            "excluded by every plugin\n",
        );
        write(
            &superproject.join("logs/noise.txt"),
            "excluded by settings\n",
        );
        write(&superproject.join("crosscut.toml"), "\n");
        add_worktree(&superproject, &superproject.join("wt"), "inner");
        let settings = WalkSettings {
            include: patterns(&["deps/pkg/keep.alpha"]),
            exclude: patterns(&["logs/"]),
        };
        let whole = walk_under(&superproject, &plugins(), &settings);

        let mut probes: Vec<String> = Vec::new();
        for path in whole.paths() {
            let mut at = String::new();
            for segment in path.split('/') {
                if !at.is_empty() {
                    at.push('/');
                }
                at.push_str(segment);
                probes.push(at.clone());
            }
        }
        for extra in [
            "build",
            "build/dropped.alpha",
            "app.log",
            "hidden",
            "hidden/repo/README.txt",
            "wt",
            "wt/README.txt",
            "vendor/tool/secret.txt",
            "src/out",
            "deps",
            "deps/pkg/c.alpha",
            "gen/d.txt",
            "logs",
            "logs/noise.txt",
            "missing/file.alpha",
            "src/missing.alpha",
        ] {
            probes.push(extra.into());
        }
        probes.sort();
        probes.dedup();
        for probe in &probes {
            let expected: Vec<&str> = whole
                .paths()
                .into_iter()
                .filter(|p| p == probe || p.starts_with(&format!("{probe}/")))
                .collect();
            let listed = walk_paths_under(&superproject, &settings, &[probe]);
            let listed: Vec<&str> = listed.keys().map(String::as_str).collect();
            assert_eq!(listed, expected, "walk of {probe}");
        }
        let all: Vec<&str> = probes.iter().map(String::as_str).collect();
        let listed = walk_paths_under(&superproject, &settings, &all);
        assert_eq!(
            listed.keys().map(String::as_str).collect::<Vec<_>>(),
            whole.paths()
        );
        for (path, file) in &listed {
            assert_eq!(file.stat, whole.file(path).stat, "{path}");
            assert_eq!(file.language, whole.file(path).language, "{path}");
        }
        assert_eq!(
            whole
                .summary
                .skipped
                .iter()
                .map(WorkspacePath::as_str)
                .collect::<Vec<_>>(),
            ["wt"]
        );
    });
}

/// A whole walk records the repository state files with their stat as it began, Git's index
/// only where the index decided what was listed.
#[test]
fn a_walk_records_the_repository_state_files_it_depends_on() {
    use crosscut_contracts::walk::StateRole;
    for_each_root("walk-state", |scratch| {
        let repo = init_repository(&scratch.join("app"));
        let walked = walk(&repo);
        let git_state = &walked.summary.checkouts[0].git.as_ref().unwrap().state;
        let named = |end: &str| {
            git_state
                .iter()
                .find(|f| f.path.to_string_lossy().replace('\\', "/").ends_with(end))
                .unwrap_or_else(|| panic!("{end} not recorded: {git_state:?}"))
        };
        assert_eq!(named(".git/HEAD").role, StateRole::Head);
        assert!(named(".git/HEAD").stat.is_some());
        assert_eq!(named("refs/heads/main").role, StateRole::Head);
        assert_eq!(named("info/exclude").role, StateRole::Rules);
        assert_eq!(named(".git/config").role, StateRole::Rules);
        assert!(
            !git_state.iter().any(|f| f.role == StateRole::Index),
            "nothing tracked is ignored, so the index decides nothing"
        );

        write(&repo.join(".gitignore"), "build/\n");
        write(&repo.join("build/kept.txt"), "tracked\n");
        git(&repo, &["add", "-f", "build/kept.txt"]);
        let walked = walk(&repo);
        let git_state = &walked.summary.checkouts[0].git.as_ref().unwrap().state;
        assert!(git_state.iter().any(|f| f.role == StateRole::Index));
    });
}
