//! The index walk: every file of a workspace view, with its stat and owning checkout.
//!
//! Every checkout is traversed with `walkdir`, not following links. In a Git checkout, `gix`
//! answers two questions without starting Git per walk: whether a path is ignored
//! (`.gitignore` files, `info/exclude`, `core.excludesFile`) and whether the index tracks it.
//! Ignore rules apply as Git applies them: an untracked path beneath an ignored directory is
//! never listed, a tracked file always is, and an ignored directory with nothing tracked
//! beneath it is not entered. Git's index is not trusted for content: a file's bytes are
//! learned by reading it (see [`TreeWalker`]). A directory without Git has no ignore rules.
//! Nested checkouts are walked after their parent, each under its own rules, and one that
//! cannot be opened is a gap rather than a failed walk.

use std::collections::VecDeque;
use std::fs;
use std::fs::OpenOptions;
use std::hash::{BuildHasher, Hasher};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crosscut_contracts::host::ProbeError;
use crosscut_contracts::plugin::{LanguageId, LanguagePlugin, WalkExclusion};
use crosscut_contracts::resource::RequestContext;
use crosscut_contracts::revision::TreeId;
use crosscut_contracts::scope::NestedKind;
use crosscut_contracts::settings::SETTINGS_FILE;
use crosscut_contracts::source::WorkspacePath;
use crosscut_contracts::walk::{
    FileStat, Selection, TreeWalker, WalkEvent, WalkGap, WalkGapReason, WalkSummary,
    WalkedCheckout, WalkedFile, WalkedGit,
};
use gix::bstr::ByteSlice;
use gix::index::entry::Mode;
use windows_sys::Win32::Storage::FileSystem::{
    FILE_BASIC_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_STANDARD_INFO,
    FileBasicInfo, FileStandardInfo,
};

use crate::identity::{IdentityRead, query, read_identity};

/// The configuration that decides how Git writes a blob's bytes into a checkout.
const CONVERSION_KEYS: [&str; 3] = ["core.autocrlf", "core.eol", "core.symlinks"];

/// Walks checkouts with `walkdir`, asking `gix` about ignores and the index. Holds nothing
/// between walks: each opens the repositories it needs and drops them when it returns.
#[derive(Clone, Copy, Debug)]
pub struct CheckoutWalker {
    /// Built only through [`CheckoutWalker::new`].
    _private: (),
}

impl CheckoutWalker {
    /// `gix` locates the Git installation once per process, running Git up to twice: `git
    /// config` for the installation's and the system's configuration, and `git --exec-path`
    /// for the system attributes file. Both happen here, so a daemon that builds its walker at
    /// start never makes a walk wait on them.
    pub fn new() -> Self {
        let _ = gix::path::env::installation_config();
        let _ = gix::path::env::system_config();
        let _ = gix::path::env::system_prefix();
        Self { _private: () }
    }
}

impl Default for CheckoutWalker {
    fn default() -> Self {
        Self::new()
    }
}

impl TreeWalker for CheckoutWalker {
    fn walk(
        &self,
        cx: &RequestContext,
        root: &Path,
        selection: Selection<'_>,
        visit: &mut dyn FnMut(WalkEvent),
    ) -> Result<WalkSummary, ProbeError> {
        let rules = Rules::new(selection);
        let mut walk = Walk {
            cx,
            rules: &rules,
            visit,
            checkouts: Vec::new(),
            pending: VecDeque::new(),
        };
        let outcome = walk.run(root);
        if let Some(interruption) = cx.interruption() {
            return Err(ProbeError::Interrupted(interruption));
        }
        outcome?;
        Ok(WalkSummary {
            checkouts: walk.checkouts,
        })
    }
}

/// What the plugins and the workspace's walk settings decide about a path.
pub(crate) struct Rules<'a> {
    plugins: &'a [Arc<dyn LanguagePlugin>],
    /// Each plugin's excluded directory names of either kind, lower-cased, in plugin order.
    exclusions: Vec<Vec<String>>,
    /// Names some plugin declares a dependency or build-output tree, lower-cased.
    trees: Vec<String>,
    include: Patterns,
    exclude: Patterns,
}

/// One list of the walk settings' patterns, compiled.
struct Patterns {
    search: gix_ignore::Search,
    /// Where each positive pattern can match, for deciding whether a directory can hold a
    /// match.
    positive: Vec<Reach>,
    /// The same for each `!` pattern, which takes a path back out of the list.
    negative: Vec<Reach>,
    empty: bool,
}

/// Where a pattern can match: its segments, lower-cased, from the root, or anywhere.
enum Reach {
    Anywhere,
    Anchored(Vec<String>),
}

impl Reach {
    fn of(pattern: &str) -> Self {
        let trimmed = pattern.trim_end_matches('/');
        // Without a slash before its end, gitignore matches the pattern at any depth.
        let rooted = trimmed.strip_prefix('/');
        let body = rooted.unwrap_or(trimmed);
        if (rooted.is_none() && !body.contains('/')) || body.starts_with("**") {
            return Self::Anywhere;
        }
        Self::Anchored(body.split('/').map(str::to_lowercase).collect())
    }

    /// Whether the pattern can match the directory whose segments are `directory`, a
    /// directory above it, or something beneath it.
    fn reaches(&self, directory: &[String]) -> bool {
        let Self::Anchored(pattern) = self else {
            return true;
        };
        for (at, segment) in directory.iter().enumerate() {
            let Some(wanted) = pattern.get(at) else {
                // The pattern names a directory above this one.
                return true;
            };
            if wanted.contains(['*', '?', '[', '\\']) {
                return true;
            }
            if wanted != segment {
                return false;
            }
        }
        true
    }
}

impl Patterns {
    fn new(patterns: &[String]) -> Self {
        let search = gix_ignore::Search::from_overrides(
            patterns.iter().map(String::as_str),
            gix_ignore::search::Ignore::default(),
        );
        let (mut positive, mut negative) = (Vec::new(), Vec::new());
        for pattern in patterns {
            match pattern.strip_prefix('!') {
                Some(negated) => negative.push(Reach::of(negated)),
                None => positive.push(Reach::of(pattern)),
            }
        }
        Self {
            search,
            positive,
            negative,
            empty: patterns.is_empty(),
        }
    }

    /// Whether the path, or a directory above it, matches. The path's own match decides
    /// first, so `!` takes a file beneath a matched directory back out; then each directory
    /// above it, nearest first.
    fn matches(&self, path: &str, is_dir: bool) -> bool {
        if self.empty {
            return false;
        }
        let case = gix_glob::pattern::Case::Fold;
        let mut candidate = path;
        let mut dir = is_dir;
        loop {
            if let Some(found) =
                self.search
                    .pattern_matching_relative_path(candidate.into(), Some(dir), case)
            {
                return !found.pattern.is_negative();
            }
            match candidate.rsplit_once('/') {
                Some((parent, _)) => {
                    candidate = parent;
                    dir = true;
                }
                None => return false,
            }
        }
    }

    /// Whether the directory `path` matches, so everything beneath it does: it matches and no
    /// `!` pattern can take something beneath it back out.
    fn covers(&self, path: &str) -> bool {
        self.matches(path, true) && !reaches(&self.negative, path)
    }

    /// Whether a positive pattern can match the directory `path` or something beneath it.
    fn may_match_beneath(&self, path: &str) -> bool {
        reaches(&self.positive, path)
    }
}

fn reaches(reaches: &[Reach], directory: &str) -> bool {
    if reaches.is_empty() {
        return false;
    }
    let segments: Vec<String> = directory.split('/').map(str::to_lowercase).collect();
    reaches.iter().any(|reach| reach.reaches(&segments))
}

impl<'a> Rules<'a> {
    pub(crate) fn new(selection: Selection<'a>) -> Self {
        let Selection { plugins, settings } = selection;
        let mut trees = Vec::new();
        let exclusions = plugins
            .iter()
            .map(|plugin| {
                plugin
                    .walk_exclusions()
                    .into_iter()
                    .map(|exclusion| match exclusion {
                        WalkExclusion::Tree(name) => {
                            trees.push(name.to_lowercase());
                            name.to_lowercase()
                        }
                        WalkExclusion::OwnFiles(name) => name.to_lowercase(),
                    })
                    .collect()
            })
            .collect();
        Self {
            plugins,
            exclusions,
            trees,
            include: Patterns::new(&settings.include),
            exclude: Patterns::new(&settings.exclude),
        }
    }

    /// Whether an `include` pattern can match the directory at workspace path `path` or
    /// something beneath it, so the walk enters it whatever else would skip it.
    pub(crate) fn included_beneath(&self, path: &str) -> bool {
        self.include.may_match_beneath(path)
    }

    /// Whether an `exclude` pattern matches the directory at workspace path `path`.
    /// A `!` pattern that can match beneath it keeps it entered.
    pub(crate) fn excludes_directory(&self, path: &str) -> bool {
        self.exclude.covers(path)
    }

    /// Whether to list the file at workspace path `path`, which Git ignores if `ignored`.
    /// Its owner and directories are checked too, since an `include` pattern may have led
    /// the walk into a directory that would otherwise be skipped.
    pub(crate) fn lists(&self, path: &WorkspacePath, ignored: bool) -> bool {
        let text = path.as_str();
        if text.eq_ignore_ascii_case(SETTINGS_FILE) || self.include.matches(text, false) {
            return true;
        }
        if ignored || self.exclude.matches(text, false) || self.classify(path).1 {
            return false;
        }
        let directories = text
            .rsplit_once('/')
            .map_or("", |(directories, _)| directories);
        !directories
            .split('/')
            .filter(|name| !name.is_empty())
            .any(|name| self.skips(name))
    }

    /// Whether a directory of this name is not entered at all: some plugin declares it a
    /// tree, or every plugin excludes it. With no plugins nothing is excluded.
    pub(crate) fn skips(&self, name: &str) -> bool {
        let name = name.to_lowercase();
        self.trees.contains(&name)
            || (!self.exclusions.is_empty()
                && self.exclusions.iter().all(|names| names.contains(&name)))
    }

    /// The owning plugin of a file, and whether that plugin excludes one of its directories.
    pub(crate) fn classify(&self, path: &WorkspacePath) -> (Option<LanguageId>, bool) {
        let Some(owner) = self.plugins.iter().position(|p| p.recognizes(path)) else {
            return (None, false);
        };
        let excluded = match path.as_str().rsplit_once('/') {
            Some((directories, _)) => directories
                .split('/')
                .any(|dir| self.exclusions[owner].contains(&dir.to_lowercase())),
            None => false,
        };
        (Some(self.plugins[owner].id()), excluded)
    }
}

/// A checkout found beneath another, walked once its parent is done.
struct Pending {
    path: PathBuf,
    relative_root: WorkspacePath,
    kind: NestedKind,
    /// The Git common directories of every checkout above it, so a linked worktree of any of
    /// those repositories is recognised and skipped.
    ancestors: Vec<PathBuf>,
}

struct Walk<'a, 'v> {
    cx: &'a RequestContext,
    rules: &'a Rules<'a>,
    visit: &'v mut dyn FnMut(WalkEvent),
    checkouts: Vec<WalkedCheckout>,
    pending: VecDeque<Pending>,
}

impl Walk<'_, '_> {
    fn run(&mut self, root: &Path) -> Result<(), ProbeError> {
        // A root that is gone is an error, never a complete empty listing.
        let identity = root_identity(root)?;
        let listed = if has_git_marker(root) {
            let repository = open(root)?;
            self.git(&repository, root, None, None, Vec::new())?
        } else {
            self.checkout(root, None, None, None, &[])
        };
        listed.map_err(ProbeError::Io)?;
        while let Some(next) = self.pending.pop_front() {
            if self.stopped() {
                return Ok(());
            }
            self.nested(next);
        }
        // Removed, or replaced by another directory, while being walked: what was listed may
        // be partial, or mix the two. A replacement is another incarnation, so the walked one
        // is gone.
        if root_identity(root)? != identity {
            return Err(ProbeError::NotFound);
        }
        Ok(())
    }

    fn stopped(&self) -> bool {
        self.cx.interruption().is_some()
    }

    /// Walks a nested checkout. Anything that keeps it from being read is a gap at its root,
    /// reported before any of its files.
    fn nested(&mut self, next: Pending) {
        let walked = open(&next.path).and_then(|repository| {
            if next
                .ancestors
                .iter()
                .any(|above| same_directory(above, repository.common_dir()))
            {
                // Another checkout of a repository above it: a workspace of its own.
                return Ok(Ok(()));
            }
            self.git(
                &repository,
                &next.path,
                Some(next.relative_root.clone()),
                Some(next.kind),
                next.ancestors.clone(),
            )
        });
        let reason = match walked {
            Ok(Ok(())) => return,
            Ok(Err(unlisted)) => unlisted,
            Err(error) => reason(error),
        };
        self.gap(
            next.relative_root.as_str(),
            WalkGapReason::Unreadable(reason),
        );
    }

    /// Walks one Git checkout. Fails only before listing anything; the inner result is
    /// [`checkout`](Self::checkout)'s.
    fn git(
        &mut self,
        repository: &gix::Repository,
        dir: &Path,
        prefix: Option<WorkspacePath>,
        nested: Option<NestedKind>,
        mut ancestors: Vec<PathBuf>,
    ) -> Result<Result<(), String>, ProbeError> {
        let index = repository.index_or_empty().map_err(git_error)?;
        let git = GitCheckout::prepare(repository, &index)?;
        ancestors.push(repository.common_dir().to_path_buf());
        Ok(self.checkout(dir, prefix, nested, Some(git), &ancestors))
    }

    fn gap(&mut self, path: &str, reason: WalkGapReason) {
        (self.visit)(WalkEvent::Gap(WalkGap {
            path: path.to_owned(),
            reason,
        }));
    }

    /// Records one checkout and lists its files. Whatever cannot be read beneath it is a gap;
    /// `Err` is the reason its own directory could not be listed, so nothing in it was.
    /// `ancestors` are the common directories of this checkout and every Git checkout above
    /// it.
    fn checkout(
        &mut self,
        dir: &Path,
        prefix: Option<WorkspacePath>,
        nested: Option<NestedKind>,
        mut git: Option<GitCheckout<'_>>,
        ancestors: &[PathBuf],
    ) -> Result<(), String> {
        let checkout = self.checkouts.len();
        self.checkouts.push(WalkedCheckout {
            relative_root: prefix.clone(),
            nested,
            git: git.as_ref().map(|git| WalkedGit {
                head_tree: git.head_tree.clone(),
                // Filled in below, once every attributes file has been seen.
                conversion: [0; 32],
            }),
        });
        let listed = self.traverse(dir, prefix.as_ref(), checkout, git.as_mut(), ancestors);
        if listed.is_err() {
            // Nothing in it was listed, and nothing was pushed after it.
            self.checkouts.truncate(checkout);
            return listed;
        }
        let Some(git) = git else {
            return listed;
        };
        if let Some(failure) = &git.ignore_failure {
            // Where the rules could not be read the listing may differ from Git's, either way:
            // an unread file may have excluded or re-included paths.
            self.gap(
                &join_display(prefix.as_ref(), ""),
                WalkGapReason::Unreadable(format!("ignore rules: {failure}")),
            );
        }
        if !self.stopped()
            && let Some(walked) = &mut self.checkouts[checkout].git
        {
            walked.conversion = git.conversion();
        }
        listed
    }

    /// Lists everything beneath `dir`, the root of checkout `checkout`.
    fn traverse(
        &mut self,
        dir: &Path,
        prefix: Option<&WorkspacePath>,
        checkout: usize,
        mut git: Option<&mut GitCheckout<'_>>,
        ancestors: &[PathBuf],
    ) -> Result<(), String> {
        let mut entries = walkdir::WalkDir::new(dir)
            .follow_links(false)
            .sort_by_file_name()
            .into_iter();
        // The root itself is the first entry.
        if let Some(Err(error)) = entries.next() {
            return Err(error.to_string());
        }
        while let Some(entry) = entries.next() {
            if self.stopped() {
                return Ok(());
            }
            let entry = match entry {
                Ok(entry) => entry,
                // The checkout's own directory could not be listed.
                Err(error) if error.depth() == 0 => return Err(error.to_string()),
                // Deleted while being walked: absent, like any deleted file.
                Err(error)
                    if error
                        .io_error()
                        .is_some_and(|e| e.kind() == io::ErrorKind::NotFound) =>
                {
                    continue;
                }
                Err(error) => {
                    let path = error
                        .path()
                        .and_then(|p| p.strip_prefix(dir).ok())
                        .map(display_relative)
                        .unwrap_or_default();
                    let path = join_display(prefix, &path);
                    self.gap(&path, WalkGapReason::Unreadable(error.to_string()));
                    continue;
                }
            };
            let file_type = entry.file_type();
            let is_dir = file_type.is_dir();
            if entry.file_name().eq_ignore_ascii_case(".git") {
                // A checkout's own Git directory or file; Git never tracks it.
                if is_dir {
                    entries.skip_current_dir();
                }
                continue;
            }
            let relative = entry.path().strip_prefix(dir).unwrap_or(entry.path());
            let display = join_display(prefix, &display_relative(relative));
            let Some((rel, path)) = relative
                .to_str()
                .map(|rel| rel.replace('\\', "/"))
                .and_then(|rel| workspace_path(&display).map(|path| (rel, path)))
            else {
                self.gap(&display, WalkGapReason::UnrepresentableName);
                if is_dir {
                    entries.skip_current_dir();
                }
                continue;
            };

            if is_dir {
                let name = entry.file_name().to_string_lossy();
                // A directory an `include` pattern reaches into is entered whatever else would
                // skip it; each file beneath is then decided on its own.
                let forced = self.rules.included_beneath(path.as_str());
                if !forced
                    && (self.rules.skips(&name) || self.rules.excludes_directory(path.as_str()))
                {
                    entries.skip_current_dir();
                    continue;
                }
                // An ignored directory is entered only for the tracked files beneath it.
                let tracked_beneath = git.as_deref().is_none_or(|git| git.tracked_beneath(&rel));
                let ignored = !forced
                    && !tracked_beneath
                    && git
                        .as_deref_mut()
                        .is_some_and(|git| git.is_excluded(&rel, true));
                if has_git_marker(entry.path()) {
                    entries.skip_current_dir();
                    let submodule = git.as_deref().is_some_and(|git| git.is_gitlink(&rel));
                    if submodule || !ignored {
                        self.pending.push_back(Pending {
                            path: entry.path().to_path_buf(),
                            relative_root: path,
                            kind: if submodule {
                                NestedKind::Submodule
                            } else {
                                NestedKind::Repository
                            },
                            ancestors: ancestors.to_vec(),
                        });
                    }
                    continue;
                }
                if ignored {
                    entries.skip_current_dir();
                }
                continue;
            }

            // Beneath an ignored directory every path is excluded too: `gix` matches each
            // path against the excluded directories above it, as Git does.
            let tracked = git.as_deref().is_some_and(|git| git.tracked(&rel));
            let dropped = !tracked
                && git
                    .as_deref_mut()
                    .is_some_and(|git| git.is_excluded(&rel, false));
            if file_type.is_file()
                && let Some(git) = git.as_deref_mut()
                && entry.file_name().eq_ignore_ascii_case(".gitattributes")
            {
                // Git reads an attributes file whether or not it is ignored.
                git.record_attributes(&rel, entry.path());
            }
            if file_type.is_file()
                && let Some(git) = git.as_deref_mut()
                && entry.file_name().eq_ignore_ascii_case(".gitignore")
            {
                git.check_ignore_file(&rel, entry.path());
            }
            if !self.rules.lists(&path, dropped) {
                continue;
            }
            if file_type.is_symlink() {
                self.gap(&display, WalkGapReason::Link);
                continue;
            }
            if !file_type.is_file() {
                self.gap(&display, WalkGapReason::NotAFile);
                continue;
            }
            self.file(entry.path(), path, checkout);
        }
        Ok(())
    }

    /// Lists one file found on disk, with its stat.
    fn file(&mut self, absolute: &Path, path: WorkspacePath, checkout: usize) {
        let language = self.rules.classify(&path).0;
        let stat = match read_file_stat(absolute) {
            Ok(Some(stat)) => stat,
            // Deleted between being listed and being read: absent, like any deleted file.
            Ok(None) => return,
            Err(error) => {
                self.gap(path.as_str(), WalkGapReason::Unreadable(error.to_string()));
                return;
            }
        };
        (self.visit)(WalkEvent::File(WalkedFile {
            path,
            checkout,
            language,
            stat,
        }));
    }
}

/// What `gix` knows about one checkout, all read before any of its files is listed.
struct GitCheckout<'r> {
    index: &'r gix::index::State,
    /// Case-folding lookups into `index`, built only when `core.ignorecase` is set.
    folded: Option<gix::index::AccelerateLookup<'r>>,
    /// Ignore rules. An ignore file the index tracks but the disk lacks is read from the index.
    excludes: gix::AttributeStack<'r>,
    head_tree: Option<TreeId>,
    /// Why an ignore file could not be read, the first time one could not.
    ignore_failure: Option<String>,
    /// The conversion hash so far: configuration and the attributes sources outside the
    /// checkout's tree.
    hasher: blake3::Hasher,
    /// Repository-relative path and bytes of each `.gitattributes` on disk.
    attributes: Vec<(String, Vec<u8>)>,
}

impl<'r> GitCheckout<'r> {
    fn prepare(
        repository: &'r gix::Repository,
        index: &'r gix::index::State,
    ) -> Result<Self, ProbeError> {
        let head = repository.head().map_err(git_error)?;
        let head_tree = if head.is_unborn() {
            None
        } else {
            let tree = repository.head_tree_id().map_err(git_error)?;
            Some(TreeId(tree.to_hex().to_string()))
        };
        let excludes = repository
            .excludes(
                index,
                None,
                gix::worktree::stack::state::ignore::Source::WorktreeThenIdMappingIfNotSkipped,
            )
            .map_err(git_error)?;
        let config = repository.config_snapshot();
        // The two ignore files read here, resolved as `gix` resolves them. Reading neither
        // fails in `gix` on Windows when access is denied, so each is probed.
        let excludes_file = config
            .trusted_path("core.excludesFile")
            .ok()
            .flatten()
            .or_else(|| gix::path::env::xdg_config("ignore", &mut |name| std::env::var_os(name)));
        let ignore_failure = [
            Some(repository.common_dir().join("info").join("exclude")),
            excludes_file,
        ]
        .into_iter()
        .flatten()
        .find_map(|path| unreadable_ignore_file(&path));
        let ignore_case = config.boolean("core.ignorecase").unwrap_or(false);
        let mut hasher = blake3::Hasher::new();
        for key in CONVERSION_KEYS {
            let value = config.string(key).unwrap_or_default();
            part(&mut hasher, key.as_bytes(), &value);
        }
        if let Some(sections) = config.plumbing().sections_by_name("filter") {
            for section in sections {
                part(&mut hasher, b"filter", &section.to_bstring());
            }
        }
        // The Git installation's, the system's and the user's attributes files, in the order
        // Git reads them, then `info/attributes`. Each is labelled by its role, not its path: a
        // linked worktree reaches the shared `info/attributes` through another spelling.
        let mut sources: Vec<(&[u8], PathBuf)> = repository
            .attribute_global_paths()
            .map_err(git_error)?
            .into_iter()
            .map(|path| (&b"global attributes"[..], path))
            .collect();
        sources.push((
            b"info/attributes",
            repository.common_dir().join("info").join("attributes"),
        ));
        for (label, source) in sources {
            part(&mut hasher, label, &read_source(&source));
        }
        Ok(Self {
            index,
            folded: ignore_case.then(|| index.prepare_icase_backing()),
            excludes,
            head_tree,
            ignore_failure,
            hasher,
            attributes: Vec::new(),
        })
    }

    /// The index's entry at `rel`, in any stage, matching case as `core.ignorecase` says.
    fn entry(&self, rel: &str) -> Option<&gix::index::Entry> {
        let path = rel.as_bytes().as_bstr();
        match &self.folded {
            Some(folded) => self.index.entry_by_path_icase(path, true, folded),
            None => self
                .index
                .entry_range(path)
                .map(|range| &self.index.entries()[range.start]),
        }
    }

    /// Whether the index has an entry at `rel`.
    fn tracked(&self, rel: &str) -> bool {
        self.entry(rel).is_some()
    }

    /// Whether the index has an entry beneath the directory `rel`, or a submodule at it.
    fn tracked_beneath(&self, rel: &str) -> bool {
        let path = rel.as_bytes().as_bstr();
        match &self.folded {
            Some(folded) => self.index.path_is_directory_icase(path, true, folded),
            None => self.index.path_is_directory(path),
        }
    }

    /// Whether the index records a submodule at `rel`.
    fn is_gitlink(&self, rel: &str) -> bool {
        self.entry(rel)
            .is_some_and(|entry| entry.mode == Mode::COMMIT)
    }

    /// Whether Git's ignore rules exclude `rel`. Where an ignore file cannot be read nothing
    /// is excluded, so the walk lists more rather than less, and the failure is kept for a gap.
    fn is_excluded(&mut self, rel: &str, is_dir: bool) -> bool {
        match self
            .excludes
            .at_path(Path::new(rel), is_dir.then_some(Mode::DIR))
        {
            Ok(platform) => platform.is_excluded(),
            Err(error) => {
                self.ignore_failure.get_or_insert_with(|| error.to_string());
                false
            }
        }
    }

    /// Checks that an ignore file the walk passes can be read; see [`unreadable_ignore_file`].
    fn check_ignore_file(&mut self, rel: &str, absolute: &Path) {
        if self.ignore_failure.is_none()
            && let Some(failure) = unreadable_ignore_file(absolute)
        {
            self.ignore_failure = Some(format!("{rel}: {failure}"));
        }
    }

    fn record_attributes(&mut self, rel: &str, absolute: &Path) {
        self.attributes
            .push((rel.to_owned(), read_source(absolute)));
    }

    /// The finished conversion hash: what [`prepare`](Self::prepare) hashed, then every
    /// `.gitattributes` in the index by blob and on disk by bytes.
    fn conversion(mut self) -> [u8; 32] {
        for entry in self.index.entries() {
            let path = entry.path(self.index);
            let name = path.rsplit_str("/").next().unwrap_or(path);
            if name.eq_ignore_ascii_case(b".gitattributes") {
                let mut label = b"index ".to_vec();
                label.extend_from_slice(path);
                part(&mut self.hasher, &label, entry.id.as_bytes());
            }
        }
        self.attributes.sort();
        for (path, bytes) in &self.attributes {
            part(&mut self.hasher, path.as_bytes(), bytes);
        }
        *self.hasher.finalize().as_bytes()
    }
}

/// Hashes one labelled part, length-prefixed so parts cannot run together.
fn part(hasher: &mut blake3::Hasher, label: &[u8], bytes: &[u8]) {
    hasher.update(&(label.len() as u64).to_le_bytes());
    hasher.update(label);
    hasher.update(&(bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

/// The bytes of an attributes source for the conversion hash: its content, a marker when it
/// does not exist, and bytes unique to this call when it cannot be read, so a checkout whose
/// settings are unknown shares its hash with no other.
fn read_source(path: &Path) -> Vec<u8> {
    match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => b"\0absent".to_vec(),
        Err(_) => {
            let mut unique = b"\0unreadable".to_vec();
            let random = std::collections::hash_map::RandomState::new()
                .build_hasher()
                .finish();
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            unique.extend_from_slice(&random.to_le_bytes());
            unique.extend_from_slice(&now.to_le_bytes());
            unique
        }
    }
}

fn open(path: &Path) -> Result<gix::Repository, ProbeError> {
    gix::open(path).map_err(|error| ProbeError::Git(error.to_string()))
}

/// Why the ignore file at `path` cannot be read, if it exists and cannot. On Windows `gix`
/// takes a file it is denied access to for a directory, so for absent, and never reports it.
fn unreadable_ignore_file(path: &Path) -> Option<String> {
    match fs::File::open(path) {
        Ok(_) => None,
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        // A directory of that name is no ignore file, to `gix` and Git alike.
        Err(_) if fs::metadata(path).is_ok_and(|metadata| metadata.is_dir()) => None,
        Err(error) => Some(format!("{}: {error}", path.display())),
    }
}

/// The walked root's identity, or why it cannot be walked.
fn root_identity(root: &Path) -> Result<crosscut_contracts::scope::RootIdentity, ProbeError> {
    match read_identity(root) {
        Ok(IdentityRead::Directory(identity)) => Ok(identity),
        Ok(IdentityRead::Missing) => Err(ProbeError::NotFound),
        Ok(IdentityRead::NotADirectory) => Err(ProbeError::NotADirectory),
        Err(error) => Err(ProbeError::Io(format!("{}: {error}", root.display()))),
    }
}

/// Whether a directory is the top of a checkout: it holds a `.git` directory or file. A marker
/// that exists but cannot be read still counts, so opening it fails visibly rather than the
/// checkout being walked as a directory without Git.
fn has_git_marker(dir: &Path) -> bool {
    match fs::symlink_metadata(dir.join(".git")) {
        Ok(_) => true,
        Err(error) => error.kind() != io::ErrorKind::NotFound,
    }
}

fn same_directory(a: &Path, b: &Path) -> bool {
    match (dunce::canonicalize(a), dunce::canonicalize(b)) {
        (Ok(a), Ok(b)) => a.as_os_str().eq_ignore_ascii_case(b.as_os_str()),
        _ => false,
    }
}

fn workspace_path(display: &str) -> Option<WorkspacePath> {
    WorkspacePath::new(display).ok()
}

/// A relative path with forward slashes; lossy where a name is not Unicode.
fn display_relative(relative: &Path) -> String {
    relative
        .components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

fn join_display(prefix: Option<&WorkspacePath>, relative: &str) -> String {
    match prefix {
        Some(prefix) if relative.is_empty() => prefix.as_str().to_owned(),
        Some(prefix) => format!("{}/{relative}", prefix.as_str()),
        None => relative.to_owned(),
    }
}

/// The text of a failure that becomes a gap.
fn reason(error: ProbeError) -> String {
    match error {
        ProbeError::Io(reason) | ProbeError::Git(reason) => reason,
        other => format!("{other:?}"),
    }
}

fn git_error(error: impl std::fmt::Display) -> ProbeError {
    ProbeError::Git(error.to_string())
}

/// Size, last write time and metadata change time of the file at `path`, without following a
/// link. `None` when it does not exist. Opens the file for attribute access only, sharing
/// read, write and delete, so it never blocks an editor or Git.
pub(crate) fn read_file_stat(path: &Path) -> io::Result<Option<FileStat>> {
    let file = match OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let basic: FILE_BASIC_INFO = query(&file, FileBasicInfo)?;
    let standard: FILE_STANDARD_INFO = query(&file, FileStandardInfo)?;
    Ok(Some(FileStat {
        size: u64::try_from(standard.EndOfFile).unwrap_or(0),
        modified_ticks: u64::try_from(basic.LastWriteTime).unwrap_or(0),
        changed_ticks: u64::try_from(basic.ChangeTime).unwrap_or(0),
    }))
}
