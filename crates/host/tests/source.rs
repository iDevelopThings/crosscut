//! The source reader against real disposable Git repositories: a tree's files are what a fresh
//! checkout writes, and a working file is read whole with its stat.
//!
//! Every scenario runs once per scratch root. `CROSSCUT_TEST_ROOTS` lists the roots as
//! semicolon-separated absolute directories; the default is the system temp directory.

#[path = "../../../tests/support/git_scratch.rs"]
mod git_scratch;

use std::collections::BTreeMap;
use std::fs;
use std::ops::ControlFlow;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crosscut_contracts::analysis::ChangeBase;
use crosscut_contracts::capability::CapabilitySet;
use crosscut_contracts::graph::StructuralRules;
use crosscut_contracts::host::ProbeError;
use crosscut_contracts::plugin::{LanguageId, LanguagePlugin, WalkExclusion};
use crosscut_contracts::project::ProjectDiscovery;
use crosscut_contracts::resource::{CancelSignal, Interruption, RequestContext};
use crosscut_contracts::revision::TreeId;
use crosscut_contracts::semantic::SemanticBackend;
use crosscut_contracts::settings::{SettingValue, SettingsProblem, WalkSettings};
use crosscut_contracts::source::{ContentId, WorkspacePath};
use crosscut_contracts::walk::{
    ChangesError, Selection, SourceReader, TreeEvent, TreeWalker, WalkEvent, WalkGapReason,
};
use crosscut_host::{CheckoutWalker, GitSourceReader};
use git_scratch::{
    add_worktree, for_each_root, git, git_path, init_repository, superproject_with_submodule,
};

/// Owns files ending in `extension`, leaves its own files out beneath `excluded`, and
/// declares `trees`.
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

/// `alpha` owns `.alpha` and excludes its own files beneath `out`; `deps` is a tree. `beta`
/// excludes nothing, so `out` is entered for every other file.
fn plugins() -> Vec<Arc<dyn LanguagePlugin>> {
    vec![
        Arc::new(Toy {
            id: "alpha",
            extension: ".alpha",
            excluded: &["out"],
            trees: &["deps"],
        }),
        Arc::new(Toy {
            id: "beta",
            extension: ".beta",
            excluded: &[],
            trees: &[],
        }),
    ]
}

fn cx() -> RequestContext {
    RequestContext::background()
}

fn content(bytes: &[u8]) -> ContentId {
    ContentId(*blake3::hash(bytes).as_bytes())
}

fn head_tree(repository: &Path) -> TreeId {
    TreeId(
        git(repository, &["rev-parse", "HEAD^{tree}"])
            .trim()
            .to_owned(),
    )
}

/// Every file of the tree, by path, with its language and bytes, and the gaps.
struct Listed {
    files: BTreeMap<String, (Option<LanguageId>, ContentId, Vec<u8>)>,
    order: Vec<String>,
    gaps: Vec<(String, WalkGapReason)>,
}

fn list(repository: &Path, tree: &TreeId, prefix: Option<&str>) -> Listed {
    list_under(repository, tree, prefix, &WalkSettings::default())
}

fn list_under(
    repository: &Path,
    tree: &TreeId,
    prefix: Option<&str>,
    settings: &WalkSettings,
) -> Listed {
    let prefix = prefix.map(|p| WorkspacePath::new(p).unwrap());
    let mut listed = Listed {
        files: BTreeMap::new(),
        order: Vec::new(),
        gaps: Vec::new(),
    };
    GitSourceReader::new()
        .tree(
            &cx(),
            repository,
            tree,
            prefix.as_ref(),
            Selection {
                plugins: &plugins(),
                settings,
            },
            &mut |event| {
                match event {
                    TreeEvent::File(file) => {
                        assert_eq!(file.content, content(&file.bytes));
                        listed.order.push(file.path.as_str().to_owned());
                        listed.files.insert(
                            file.path.as_str().to_owned(),
                            (file.language, file.content, file.bytes),
                        );
                    }
                    TreeEvent::Gap(gap) => listed.gaps.push((gap.path, gap.reason)),
                }
                ControlFlow::Continue(())
            },
        )
        .unwrap();
    listed
}

/// The files the walk lists in `root`, with the hash of their working bytes.
fn walked(root: &Path) -> BTreeMap<String, ContentId> {
    walked_under(root, &WalkSettings::default())
}

fn walked_under(root: &Path, settings: &WalkSettings) -> BTreeMap<String, ContentId> {
    let mut files = BTreeMap::new();
    CheckoutWalker::new()
        .walk(
            &cx(),
            root,
            Selection {
                plugins: &plugins(),
                settings,
            },
            &mut |event| {
                if let WalkEvent::File(file) = event {
                    let bytes = fs::read(root.join(file.path.as_str())).unwrap();
                    files.insert(file.path.as_str().to_owned(), content(&bytes));
                }
            },
        )
        .unwrap();
    files
}

/// A repository whose committed files have LF line endings, with an attributes file that
/// pins one of them to LF, a file under each kind of exclusion, a binary file and a file in a
/// directory a plugin's own exclusion applies to.
fn mixed_repository(path: &Path) -> std::path::PathBuf {
    let repository = init_repository(path);
    for (name, bytes) in [
        ("text.alpha", &b"one\ntwo\n"[..]),
        ("pinned.txt", b"lf\nonly\n"),
        ("binary.bin", b"\0\x01\r\n\x02\n"),
        ("deps/vendored.alpha", b"dep\n"),
        ("out/built.alpha", b"built\n"),
        ("out/notes.txt", b"kept\n"),
        ("nested/deeper/leaf.alpha", b"leaf\n"),
    ] {
        let file = repository.join(name);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, bytes).unwrap();
    }
    fs::write(
        repository.join(".gitattributes"),
        "pinned.txt eol=lf\n*.bin binary\n",
    )
    .unwrap();
    git(&repository, &["add", "-A"]);
    git(&repository, &["commit", "-q", "-m", "mixed"]);
    repository
}

#[test]
fn a_trees_files_are_the_bytes_a_fresh_clone_writes_and_the_files_its_walk_lists() {
    for_each_root("source-clone", |scratch| {
        let repository = mixed_repository(&scratch.join("origin"));
        for autocrlf in ["true", "false", "input"] {
            git(&repository, &["config", "core.autocrlf", autocrlf]);
            let clone = scratch.join(&format!("clone-{autocrlf}"));
            git(
                scratch.path.as_path(),
                &[
                    "-c",
                    &format!("core.autocrlf={autocrlf}"),
                    "clone",
                    "-q",
                    &git_path(&repository),
                    &git_path(&clone),
                ],
            );
            git(&clone, &["config", "core.autocrlf", autocrlf]);
            let listed = list(&repository, &head_tree(&repository), None);
            let expected = walked(&clone);
            let got: BTreeMap<String, ContentId> = listed
                .files
                .iter()
                .map(|(path, (_, content, _))| (path.clone(), *content))
                .collect();
            assert_eq!(got, expected, "core.autocrlf={autocrlf}");
            assert!(listed.gaps.is_empty(), "{:?}", listed.gaps);
            // In path order, as the index holds them.
            let mut sorted = listed.order.clone();
            sorted.sort();
            assert_eq!(listed.order, sorted);
            let (language, _, bytes) = &listed.files["text.alpha"];
            assert_eq!(language, &Some(LanguageId("alpha".into())));
            let crlf = autocrlf == "true";
            assert_eq!(
                bytes.as_slice(),
                if crlf {
                    &b"one\r\ntwo\r\n"[..]
                } else {
                    b"one\ntwo\n"
                }
            );
            assert_eq!(listed.files["pinned.txt"].2, b"lf\nonly\n");
            assert_eq!(listed.files["binary.bin"].2, b"\0\x01\r\n\x02\n");
            assert_eq!(listed.files["out/notes.txt"].0, None);
            assert!(!listed.files.contains_key("deps/vendored.alpha"));
            assert!(!listed.files.contains_key("out/built.alpha"));
        }
    });
}

/// Under walk settings, a tree lists what the walk of a clean clone lists: a base built from
/// the tree must hold exactly the files a checkout's walk would.
#[test]
fn a_tree_lists_what_the_walk_lists_under_the_same_settings() {
    for_each_root("source-settings", |scratch| {
        let repository = mixed_repository(&scratch.join("origin"));
        for (name, bytes) in [
            ("logs/keep.txt", &b"kept\n"[..]),
            ("logs/noise.txt", b"noise\n"),
            ("Assets/big.txt", b"big\n"),
            ("crosscut.toml", b"[walk]\n"),
            ("docs/a/b/Guide.MD", b"guide\n"),
            ("docs/a/b/notes.md", b"notes\n"),
            ("docs/other.md", b"other\n"),
        ] {
            let file = repository.join(name);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, bytes).unwrap();
        }
        git(&repository, &["add", "-A"]);
        git(&repository, &["commit", "-q", "-m", "more"]);
        let clone = scratch.join("clone");
        git(
            scratch.path.as_path(),
            &[
                "-c",
                "core.autocrlf=false",
                "clone",
                "-q",
                &git_path(&repository),
                &git_path(&clone),
            ],
        );
        git(&repository, &["config", "core.autocrlf", "false"]);
        let settings = WalkSettings {
            // Anchored: a pattern without an inner slash would enter every directory.
            include: vec!["deps/vendored.alpha".into(), "/OUT/".into()],
            exclude: vec![
                "nested/".into(),
                "!nested/deeper/leaf.alpha".into(),
                "logs/".into(),
                "!logs/keep.txt".into(),
                "assets/".into(),
                "*.toml".into(),
                // `**` in the middle, in another case than the files, with a re-include.
                "Docs/**/*.md".into(),
                "!docs/A/**/guide.md".into(),
            ],
        };
        let listed = list_under(&repository, &head_tree(&repository), None, &settings);
        let got: BTreeMap<String, ContentId> = listed
            .files
            .iter()
            .map(|(path, (_, content, _))| (path.clone(), *content))
            .collect();
        assert_eq!(got, walked_under(&clone, &settings));
        let paths: Vec<&str> = got.keys().map(String::as_str).collect();
        for path in [
            "deps/vendored.alpha",
            "out/built.alpha",
            "nested/deeper/leaf.alpha",
            "logs/keep.txt",
            "crosscut.toml",
            "docs/a/b/Guide.MD",
        ] {
            assert!(paths.contains(&path), "{path} not in {paths:?}");
        }
        for path in [
            "logs/noise.txt",
            "Assets/big.txt",
            "docs/other.md",
            "docs/a/b/notes.md",
        ] {
            assert!(!paths.contains(&path), "{path} in {paths:?}");
        }
    });
}

/// The attributes that decide a file's bytes are the tree's own, not the worktree's: an
/// unstaged edit to `.gitattributes` changes what the worktree's next checkout writes, not what
/// the tree holds.
#[test]
fn a_trees_bytes_follow_its_own_attributes_not_the_worktrees() {
    for_each_root("source-attributes", |scratch| {
        let repository = mixed_repository(&scratch.join("repo"));
        git(&repository, &["config", "core.autocrlf", "false"]);
        let tree = head_tree(&repository);
        fs::write(
            repository.join(".gitattributes"),
            "pinned.txt eol=crlf\n*.alpha eol=crlf\n",
        )
        .unwrap();
        let listed = list(&repository, &tree, None);
        assert_eq!(listed.files["pinned.txt"].2, b"lf\nonly\n");
        assert_eq!(listed.files["text.alpha"].2, b"one\ntwo\n");
        // Committed, the new attributes are the next tree's.
        git(&repository, &["add", ".gitattributes"]);
        git(&repository, &["commit", "-q", "-m", "crlf"]);
        let listed = list(&repository, &head_tree(&repository), None);
        assert_eq!(listed.files["pinned.txt"].2, b"lf\r\nonly\r\n");
        assert_eq!(listed.files["text.alpha"].2, b"one\r\ntwo\r\n");
    });
}

/// A tree read through a linked worktree is the repository's, and `prefix` places it beneath
/// the walked root. A submodule's gitlink is walked as its own checkout, so it is not listed.
#[test]
fn a_tree_is_listed_beneath_its_prefix_without_its_submodules() {
    for_each_root("source-prefix", |scratch| {
        let (superproject, submodule) = superproject_with_submodule(scratch);
        let listed = list(&superproject, &head_tree(&superproject), None);
        assert_eq!(
            listed.files.keys().map(String::as_str).collect::<Vec<_>>(),
            [".gitmodules", "README.txt", "src/lib.txt"]
        );
        let listed = list(&submodule, &head_tree(&submodule), Some("libs/lib"));
        assert_eq!(
            listed.files.keys().map(String::as_str).collect::<Vec<_>>(),
            ["libs/lib/README.txt", "libs/lib/src/lib.txt"]
        );
        let linked = scratch.join("linked");
        add_worktree(&superproject, &linked, "side");
        let through_linked = list(&linked, &head_tree(&superproject), None);
        assert_eq!(
            through_linked.files.keys().collect::<Vec<_>>(),
            list(&superproject, &head_tree(&superproject), None)
                .files
                .keys()
                .collect::<Vec<_>>()
        );
    });
}

#[test]
fn a_tree_that_does_not_exist_is_an_error() {
    for_each_root("source-missing-tree", |scratch| {
        let repository = init_repository(&scratch.join("repo"));
        let missing = TreeId("0123456789abcdef0123456789abcdef01234567".into());
        let outcome = GitSourceReader::new().tree(
            &cx(),
            &repository,
            &missing,
            None,
            Selection {
                plugins: &plugins(),
                settings: &WalkSettings::default(),
            },
            &mut |_| ControlFlow::Continue(()),
        );
        assert!(matches!(outcome, Err(ProbeError::Git(_))), "{outcome:?}");
    });
}

/// A hex name longer than an object ID that starts with a real commit's ID made Git's prefix
/// lookup panic (KI-8466); it names no commit.
#[test]
fn a_hex_name_longer_than_an_object_id_names_no_commit() {
    for_each_root("source-long-hex", |scratch| {
        let repository = init_repository(&scratch.join("repo"));
        // The lookup compares the name with the pack index's IDs.
        git(&repository, &["repack", "-q", "-a", "-d"]);
        let head = git(&repository, &["rev-parse", "HEAD"]).trim().to_owned();
        let reader = GitSourceReader::new();
        for spec in [
            format!("{head}0"),
            format!("{head}00"),
            format!("{head}{head}"),
            format!("{head}0~1"),
            format!("{head}0^"),
            format!("{head}0:a.txt"),
            format!("v1-3-g{head}0"),
        ] {
            let outcome = reader.changes(
                &cx(),
                &repository,
                &ChangeBase::Commit(spec.clone()),
                &mut |_| ControlFlow::Continue(()),
            );
            assert!(
                matches!(outcome, Err(ChangesError::UnknownBase(_))),
                "{spec}: {outcome:?}"
            );
            let outcome = reader.at_commit(&cx(), &repository, &spec, &[]);
            assert!(
                matches!(outcome, Err(ChangesError::UnknownBase(_))),
                "{spec}: {outcome:?}"
            );
        }
    });
}

/// Histories that share no commit have no merge base: the base is refused with its reason.
#[test]
fn a_merge_base_of_unrelated_histories_is_an_unknown_base() {
    for_each_root("source-no-merge-base", |scratch| {
        let repository = init_repository(&scratch.join("repo"));
        git(&repository, &["branch", "first"]);
        git(&repository, &["checkout", "-q", "--orphan", "second"]);
        git(
            &repository,
            &["commit", "-q", "--allow-empty", "-m", "unrelated"],
        );
        let outcome = GitSourceReader::new().changes(
            &cx(),
            &repository,
            &ChangeBase::MergeBase("first".into()),
            &mut |_| ControlFlow::Continue(()),
        );
        match outcome {
            Err(ChangesError::UnknownBase(why)) => assert!(why.contains("no merge base"), "{why}"),
            other => panic!("{other:?}"),
        }
    });
}

/// Cancelled once the reader has seen `after` checks.
struct CancelAfter {
    checks: AtomicUsize,
    after: usize,
}

impl CancelSignal for CancelAfter {
    fn is_cancelled(&self) -> bool {
        self.checks.fetch_add(1, Ordering::Relaxed) >= self.after
    }
    fn cancelled(&self) -> crosscut_contracts::BoxFuture<'_, ()> {
        Box::pin(std::future::pending())
    }
}

#[test]
fn a_tree_read_stops_when_cancelled_or_when_the_visitor_breaks() {
    for_each_root("source-stop", |scratch| {
        let repository = mixed_repository(&scratch.join("repo"));
        let tree = head_tree(&repository);
        let mut cx = cx();
        cx.cancel = Arc::new(CancelAfter {
            checks: AtomicUsize::new(0),
            after: 3,
        });
        let mut seen = 0;
        let outcome = GitSourceReader::new().tree(
            &cx,
            &repository,
            &tree,
            None,
            Selection {
                plugins: &plugins(),
                settings: &WalkSettings::default(),
            },
            &mut |_| {
                seen += 1;
                ControlFlow::Continue(())
            },
        );
        assert_eq!(
            outcome,
            Err(ProbeError::Interrupted(Interruption::Cancelled))
        );
        assert!(seen < 3, "{seen} files after the cancellation");
        let mut seen = 0;
        GitSourceReader::new()
            .tree(
                &RequestContext::background(),
                &repository,
                &tree,
                None,
                Selection {
                    plugins: &plugins(),
                    settings: &WalkSettings::default(),
                },
                &mut |_| {
                    seen += 1;
                    ControlFlow::Break(())
                },
            )
            .unwrap();
        assert_eq!(seen, 1);
    });
}

#[test]
fn a_working_file_is_read_whole_with_its_stat_and_a_missing_one_is_none() {
    for_each_root("source-read", |scratch| {
        let path = scratch.join("file.txt");
        let bytes: Vec<u8> = (0..200_000u32).flat_map(|n| n.to_le_bytes()).collect();
        fs::write(&path, &bytes).unwrap();
        // Held open for writing by another handle, as an editor would.
        let _writer = fs::OpenOptions::new().append(true).open(&path).unwrap();
        let read = GitSourceReader::new().read(&cx(), &path).unwrap().unwrap();
        assert_eq!(read.bytes, bytes);
        assert_eq!(read.content, content(&bytes));
        assert_eq!(read.stat.size, bytes.len() as u64);
        let mut walked = None;
        CheckoutWalker::new()
            .walk(
                &cx(),
                &scratch.path,
                Selection {
                    plugins: &[],
                    settings: &WalkSettings::default(),
                },
                &mut |event| {
                    if let WalkEvent::File(file) = event {
                        walked = Some(file.stat);
                    }
                },
            )
            .unwrap();
        assert_eq!(walked, Some(read.stat));
        assert_eq!(
            GitSourceReader::new().read(&cx(), &scratch.join("gone.txt")),
            Ok(None)
        );
        let mut cancelled = cx();
        cancelled.cancel = Arc::new(CancelAfter {
            checks: AtomicUsize::new(0),
            after: 0,
        });
        assert_eq!(
            GitSourceReader::new().read(&cancelled, &path),
            Err(ProbeError::Interrupted(Interruption::Cancelled))
        );
    });
}
