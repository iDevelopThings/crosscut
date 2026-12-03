//! The index walk: every file of a workspace view, as the host lists it for the indexer.

use std::ops::ControlFlow;
use std::path::Path;
use std::sync::Arc;

use crate::analysis::ChangeBase;
use crate::host::ProbeError;
use crate::plugin::{LanguageId, LanguagePlugin};
use crate::resource::RequestContext;
use crate::revision::TreeId;
use crate::scope::NestedKind;
use crate::settings::WalkSettings;
use crate::source::{ContentId, WorkspacePath};

/// Size and times of a file, read without following a link.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FileStat {
    pub size: u64,
    /// Last write time in 100 ns ticks since 1601, as Windows reports it.
    pub modified_ticks: u64,
    /// Metadata change time in the same ticks, which a tool that restores timestamps cannot
    /// set back.
    pub changed_ticks: u64,
}

/// How far before the moment its stat was taken a file's last write must be for the stat to
/// prove its bytes: 31.25 ms, in 100 ns ticks. NTFS and ReFS stamp a write with the system
/// time as of the last clock interrupt, which advances once per timer period: 15.625 ms by
/// default and never coarser, finer only while some process raises the timer resolution. A
/// second write in the same period gets the same stamps, so a file stamped within one period
/// of its stat can still change without its stat changing, as Git treats a racy index entry.
/// Two periods leave room for an interrupt that is served late.
pub const RACY_MARGIN_TICKS: u64 = 312_500;

impl FileStat {
    /// Whether this stat, taken at `taken_ticks` (100 ns ticks since 1601 by the system's
    /// precise clock), cannot prove the file's bytes: its last write or metadata change is not
    /// [`RACY_MARGIN_TICKS`] before it, so a later write could have left every value as it is.
    pub fn racy(&self, taken_ticks: u64) -> bool {
        self.modified_ticks
            .max(self.changed_ticks)
            .saturating_add(RACY_MARGIN_TICKS)
            > taken_ticks
    }
}

/// A file of the walked tree. Its content is learned by reading it: a Git index entry that
/// looks clean does not prove the bytes, since a file checked out under earlier line-ending
/// settings stays clean to Git's stat check after they change (ADR 0002 §7).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WalkedFile {
    /// Relative to the walked root, also for a file of a nested checkout.
    pub path: WorkspacePath,
    /// Position of its checkout in [`WalkSummary::checkouts`].
    pub checkout: usize,
    /// The first plugin, in the order given to the walk, that recognizes the file. `None` for
    /// a file no plugin owns, such as a project or configuration file, which is still listed.
    pub language: Option<LanguageId>,
    pub stat: FileStat,
}

/// Why part of the tree was not listed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WalkGapReason {
    /// A symbolic link or junction. The walk does not follow links.
    Link,
    /// The name cannot be a [`WorkspacePath`]: not valid Unicode, or containing `:`.
    UnrepresentableName,
    /// Neither a file nor a directory, such as a socket.
    NotAFile,
    /// It could not be read; the text is the operating system's or Git's.
    Unreadable(String),
}

/// Something under the root the walk saw but did not list.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WalkGap {
    /// Relative to the walked root, with forward slashes; lossy where the name is not Unicode.
    /// Empty for the walked root itself.
    pub path: String,
    pub reason: WalkGapReason,
}

pub enum WalkEvent {
    File(WalkedFile),
    Gap(WalkGap),
}

/// What Git says about one checkout of the walk.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WalkedGit {
    /// The tree `HEAD` names. `None` before the first commit.
    pub head_tree: Option<TreeId>,
    /// Hash of everything that decides how a blob's bytes are converted when checked out: the
    /// line-ending and filter configuration (`core.autocrlf`, `core.eol`, `core.symlinks`,
    /// every `filter.*` key) and every attributes source: each `.gitattributes` in the index,
    /// each one on disk in a directory the walk enters (ignored or not), `info/attributes`, and
    /// the user's, system and Git installation's attributes files. One beneath a skipped
    /// directory counts only through the index, as Git would check it out. A source that cannot
    /// be read contributes bytes unique to this walk. One value per checkout, so two checkouts
    /// share it only when those inputs are equal; it keys a base checkout's bytes
    /// ([`SnapshotBase`](crate::revision::SnapshotBase)).
    pub conversion: [u8; 32],
    /// The repository state files that decide this checkout's walk or its base, with their
    /// stat as the walk began (ADR 0006 §2). A later stat that differs means the walk or the
    /// base may differ too.
    pub state: Vec<StateFile>,
}

/// What a repository state file decides.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StateRole {
    /// What the walk includes or how it reads bytes: `info/exclude`, `info/attributes`,
    /// `info/sparse-checkout`, `config`, `core.excludesFile`.
    Rules,
    /// Which tree `HEAD` names: `HEAD`, the ref it names, `packed-refs`.
    Head,
    /// Git's index, listed only when the walk entered an ignored directory for the tracked
    /// files beneath it, since only then does the index change what the walk lists.
    Index,
}

/// A file outside the walked tree, or under the Git directory the walk never lists, whose
/// change the walk would see.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StateFile {
    pub path: std::path::PathBuf,
    pub role: StateRole,
    /// `None` when it did not exist.
    pub stat: Option<FileStat>,
}

/// One checkout the walk covered.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WalkedCheckout {
    /// `None` for the walked root itself.
    pub relative_root: Option<WorkspacePath>,
    /// `None` for the walked root itself.
    pub nested: Option<NestedKind>,
    /// `None` for a directory without Git.
    pub git: Option<WalkedGit>,
}

/// Every checkout the walk covered: the root first, then each nested checkout it entered.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WalkSummary {
    pub checkouts: Vec<WalkedCheckout>,
    /// Checkouts beneath the root the walk found and did not enter: other worktrees of a
    /// repository above them, each a workspace of its own.
    pub skipped: Vec<WorkspacePath>,
}

/// What decides which files a walk or a tree listing includes: the plugins, as
/// [`LanguagePlugin::walk_exclusions`] describes, and the workspace's walk settings, which
/// override them and Git's ignore rules as [`WalkSettings`] describes.
#[derive(Clone, Copy)]
pub struct Selection<'a> {
    pub plugins: &'a [Arc<dyn LanguagePlugin>],
    pub settings: &'a WalkSettings,
}

pub trait TreeWalker: Send + Sync {
    /// Lists every file of the workspace view rooted at `root` (ADR 0002 §1): the root's
    /// checkout and every submodule and nested repository beneath it that its parent does not
    /// ignore, each under its own ignore rules. Another checkout of the root's own repository
    /// placed beneath it (a linked worktree) is a workspace of its own and is not entered.
    /// A file absent from disk is absent from the listing, so a deleted tracked file is not
    /// listed. `selection` decides what is excluded: a directory the plugins or Git's ignore
    /// rules would skip is entered only when an `include` pattern can match beneath it. The
    /// workspace's settings file is always listed. Reads no source file's content, only
    /// Git's own: configuration, the index, `HEAD`, and ignore and attributes files.
    ///
    /// `visit` is called once per file and per gap, in no particular order. Stops with
    /// [`ProbeError::Interrupted`] once the request is interrupted, checking before each
    /// directory entry; a Git read under way (opening a repository, loading its index, reading
    /// one directory) finishes first. Fails with [`ProbeError::NotFound`] when the root is
    /// gone at the start or the end, and with another error when the root itself cannot be
    /// listed, so an empty success always means an empty tree.
    fn walk(
        &self,
        cx: &RequestContext,
        root: &Path,
        selection: Selection<'_>,
        visit: &mut dyn FnMut(WalkEvent),
    ) -> Result<WalkSummary, ProbeError>;

    /// Lists what [`walk`](Self::walk) would list at or beneath each of `paths`, by the same
    /// per-path rules and nothing else: a path that is a file is listed or not; one that is
    /// a directory has its subtree walked; one that is gone lists nothing. Each path is
    /// placed in the checkout that holds it, and one inside a checkout the walk skips lists
    /// nothing. What a changed rule file would change is not this call's concern: the
    /// caller walks the whole root then. Stops like `walk` when the request is interrupted,
    /// and fails with [`ProbeError::NotFound`] when the root is gone.
    fn walk_paths(
        &self,
        cx: &RequestContext,
        root: &Path,
        selection: Selection<'_>,
        paths: &[WorkspacePath],
        visit: &mut dyn FnMut(WalkEvent),
    ) -> Result<(), ProbeError>;
}

/// A working file's bytes as one read saw them.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SourceBytes {
    /// The BLAKE3 hash of `bytes`.
    pub content: ContentId,
    pub bytes: Vec<u8>,
    /// The file's stat before and after the read, which were equal, so a stat cache may map
    /// it to `content`. A file written during the read is read again.
    pub stat: FileStat,
    /// When `stat` was taken, after the read, in 100 ns ticks since 1601 by the system's
    /// precise clock. A stat cache trusts `stat` only once it is not
    /// [racy](FileStat::racy) at this time.
    pub stat_taken_ticks: u64,
}

/// One file of a Git tree, with the bytes a fresh checkout of the tree writes for it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TreeFile {
    /// Relative to the walked root: the checkout's own path beneath it, then the file's.
    pub path: WorkspacePath,
    /// The first plugin, in the order given, that recognizes the file, as in [`WalkedFile`].
    pub language: Option<LanguageId>,
    /// The BLAKE3 hash of `bytes`.
    pub content: ContentId,
    pub bytes: Vec<u8>,
}

/// One file Git sees changed against a base ([`SourceReader::changes`]), with the base's
/// bytes as a checkout writes them.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GitChange {
    /// Relative to the checkout.
    pub path: WorkspacePath,
    /// The base's bytes; `None` when the base lacks the file.
    pub before: Option<Vec<u8>>,
    pub after: GitSide,
}

/// The changed side of a [`GitChange`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum GitSide {
    /// The working file, which the workspace's revision holds.
    Worktree,
    /// Git's index holds these bytes, as a checkout writes them.
    Index(Vec<u8>),
    /// The file is gone from the changed side.
    Removed,
}

/// A commit and some of its files ([`SourceReader::at_commit`]).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CommitFiles {
    /// The commit's full object ID, in lowercase hexadecimal.
    pub commit: String,
    /// Each asked path's bytes in the commit's tree as a checkout writes them, in the order
    /// asked; `None` where the tree holds no file at the path.
    pub files: Vec<Option<Vec<u8>>>,
}

/// Why [`SourceReader::changes`] or [`SourceReader::at_commit`] answered nothing.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ChangesError {
    /// Git names no commit by the base's text, or the checkout has no commit yet.
    UnknownBase(String),
    Probe(ProbeError),
}

pub enum TreeEvent {
    File(TreeFile),
    /// A file of the tree that could not be converted, or whose name cannot be a
    /// [`WorkspacePath`].
    Gap(WalkGap),
}

/// Reads source bytes for the indexer: a working file's, and a tree's as Git checks it out.
/// Content is always learned from bytes, never from a Git blob ID (ADR 0002 §7).
pub trait SourceReader: Send + Sync {
    /// Reads a working file whole, opened so that an editor writing, renaming or deleting it
    /// meanwhile is never refused. `None` when the file is gone. Checks the request before it
    /// starts.
    fn read(&self, cx: &RequestContext, path: &Path) -> Result<Option<SourceBytes>, ProbeError>;

    /// A file's size and times, without following a link. `None` when it is gone or is a
    /// directory. One filesystem query.
    fn stat(&self, path: &Path) -> Result<Option<FileStat>, ProbeError>;

    /// Visits every file of `tree`, read through the repository of the checkout at
    /// `checkout`, with the bytes a fresh checkout of `tree` would write: converted by Git's
    /// filters under the repository's configuration and the attributes `tree` itself holds,
    /// as Git does when it checks a tree out into an empty directory. Paths are `prefix`
    /// (the checkout's place beneath the walked root) joined with the file's path in the
    /// tree. Visits in path order, and lists what [`TreeWalker::walk`] would list for a clean
    /// checkout of `tree` under the same `selection`: links, submodules and excluded files
    /// are left out.
    ///
    /// A filter driver the configuration names runs as Git would run it. Checks the request
    /// before each file; stops when `visit` breaks.
    fn tree(
        &self,
        cx: &RequestContext,
        checkout: &Path,
        tree: &TreeId,
        prefix: Option<&WorkspacePath>,
        selection: Selection<'_>,
        visit: &mut dyn FnMut(TreeEvent) -> ControlFlow<()>,
    ) -> Result<(), ProbeError>;

    /// Visits each file of the checkout at `checkout` that differs from `base`, in path
    /// order, as `git status` sees it: against the index for [`ChangeBase::Unstaged`] (an
    /// untracked file has no `before`), the index against `HEAD` for [`ChangeBase::Staged`],
    /// the working files against the commit's tree for [`ChangeBase::Commit`], and against
    /// the tree of its merge base with `HEAD` for [`ChangeBase::MergeBase`]. Renames
    /// are a removal and an addition. Files of submodules and nested repositories are not
    /// visited. The base's bytes, and the index's, are converted by Git's filters as a
    /// checkout writes them, so they compare with a working file's. Checks the request before
    /// each file; stops when `visit` breaks.
    fn changes(
        &self,
        cx: &RequestContext,
        checkout: &Path,
        base: &ChangeBase,
        visit: &mut dyn FnMut(GitChange) -> ControlFlow<()>,
    ) -> Result<(), ChangesError>;

    /// The commit `spec` names, as Git names one (`HEAD`, a branch, an ID), read through the
    /// repository of the checkout at `checkout`, with the bytes each of `paths` has in its
    /// tree, converted by Git's filters as [`SourceReader::changes`] converts a base's.
    /// [`ChangesError::UnknownBase`] when `spec` names no commit, as before the first one.
    fn at_commit(
        &self,
        cx: &RequestContext,
        checkout: &Path,
        spec: &str,
        paths: &[WorkspacePath],
    ) -> Result<CommitFiles, ChangesError>;
}

#[cfg(test)]
mod tests {
    use super::{FileStat, RACY_MARGIN_TICKS};

    /// A stat proves the bytes only once it was taken a full margin after the file's last
    /// write or metadata change, whichever is later.
    #[test]
    fn a_stat_is_racy_until_a_margin_after_the_last_write_or_change() {
        let stat = |modified_ticks, changed_ticks| FileStat {
            size: 1,
            modified_ticks,
            changed_ticks,
        };
        let written = 1_000_000_000;
        assert_eq!(RACY_MARGIN_TICKS, 312_500, "two 15.625 ms timer periods");
        for (stat, taken, racy) in [
            (stat(written, 0), written + RACY_MARGIN_TICKS - 1, true),
            (stat(written, 0), written + RACY_MARGIN_TICKS, false),
            (stat(0, written), written + RACY_MARGIN_TICKS - 1, true),
            (
                stat(written, written - 1),
                written + RACY_MARGIN_TICKS,
                false,
            ),
            (stat(written, 0), written - 1, true),
        ] {
            assert_eq!(stat.racy(taken), racy, "{stat:?} taken at {taken}");
        }
    }
}
