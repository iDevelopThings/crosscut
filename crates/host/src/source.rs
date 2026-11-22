//! Source bytes for the indexer: a working file's, read without blocking an editor, and a Git
//! tree's, as a fresh checkout of the tree would write them.
//!
//! A tree's bytes come from `gix` in-process: an index built from the tree, the attributes
//! that index holds (with the repository's and the user's attributes files, as Git reads them),
//! and Git's filter pipeline under the repository's configuration. That is what `git
//! checkout` into an empty directory does, so a base built from a tree holds the bytes a
//! semantic worker's fresh checkout of it holds (ADR 0002 §7). The files listed are those the
//! walk lists for a clean checkout: links, submodules and what the plugins exclude are left
//! out by the walk's own rules.

use std::fs::OpenOptions;
use std::io::{self, Read};
use std::ops::ControlFlow;
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;

use crosscut_contracts::analysis::ChangeBase;
use crosscut_contracts::host::ProbeError;
use crosscut_contracts::resource::RequestContext;
use crosscut_contracts::revision::TreeId;
use crosscut_contracts::source::{ContentId, WorkspacePath};
use crosscut_contracts::walk::{
    ChangesError, CommitFiles, FileStat, GitChange, Selection, SourceBytes, SourceReader,
    TreeEvent, TreeFile, WalkGap, WalkGapReason,
};
use gix::bstr::ByteSlice;
use gix::filter::plumbing::driver::apply::Delay;
use gix::filter::plumbing::pipeline::convert::ToWorktreeOutcome;
use gix::filter::plumbing::pipeline::convert::to_worktree;
use gix::index::entry::Mode;
use windows_sys::Win32::Storage::FileSystem::{
    FILE_BASIC_INFO, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, FILE_STANDARD_INFO, FileBasicInfo, FileStandardInfo,
};

use crate::identity::query;
use crate::walk::Rules;

/// Reads of a working file that a writer keeps changing before one is given up on.
const READ_ATTEMPTS: usize = 3;

/// Reads working files and Git trees for the indexer. Holds nothing between calls.
#[derive(Clone, Copy, Debug, Default)]
pub struct GitSourceReader {
    _private: (),
}

impl GitSourceReader {
    pub fn new() -> Self {
        Self { _private: () }
    }
}

impl SourceReader for GitSourceReader {
    fn read(&self, cx: &RequestContext, path: &Path) -> Result<Option<SourceBytes>, ProbeError> {
        cx.check().map_err(ProbeError::Interrupted)?;
        for _ in 0..READ_ATTEMPTS {
            match read_once(path) {
                Ok(Outcome::Gone) => return Ok(None),
                Ok(Outcome::Stable(bytes, stat, stat_taken_ticks)) => {
                    return Ok(Some(SourceBytes {
                        content: ContentId(*blake3::hash(&bytes).as_bytes()),
                        bytes,
                        stat,
                        stat_taken_ticks,
                    }));
                }
                Ok(Outcome::Changed) => continue,
                Err(error) => return Err(ProbeError::Io(format!("{}: {error}", path.display()))),
            }
        }
        Err(ProbeError::Io(format!(
            "{}: changed during each of {READ_ATTEMPTS} reads",
            path.display()
        )))
    }

    fn stat(&self, path: &Path) -> Result<Option<FileStat>, ProbeError> {
        match crate::walk::read_file_stat(path) {
            Ok(Some(stat)) if !path.is_dir() => Ok(Some(stat)),
            Ok(_) => Ok(None),
            Err(error) => Err(ProbeError::Io(format!("{}: {error}", path.display()))),
        }
    }

    fn tree(
        &self,
        cx: &RequestContext,
        checkout: &Path,
        tree: &TreeId,
        prefix: Option<&WorkspacePath>,
        selection: Selection<'_>,
        visit: &mut dyn FnMut(TreeEvent) -> ControlFlow<()>,
    ) -> Result<(), ProbeError> {
        cx.check().map_err(ProbeError::Interrupted)?;
        with_tree_files(checkout, tree, |repository, index, pipeline| {
            list_tree(cx, repository, index, pipeline, prefix, selection, visit)
        })
    }

    fn changes(
        &self,
        cx: &RequestContext,
        checkout: &Path,
        base: &ChangeBase,
        visit: &mut dyn FnMut(GitChange) -> ControlFlow<()>,
    ) -> Result<(), ChangesError> {
        crate::changes::changes(cx, checkout, base, visit)
    }

    fn at_commit(
        &self,
        cx: &RequestContext,
        checkout: &Path,
        spec: &str,
        paths: &[WorkspacePath],
    ) -> Result<CommitFiles, ChangesError> {
        crate::changes::at_commit(cx, checkout, spec, paths)
    }
}

/// The files of a tree the walk's rules list, converted, for [`SourceReader::tree`].
fn list_tree(
    cx: &RequestContext,
    repository: &gix::Repository,
    index: &gix::index::State,
    pipeline: &mut gix::filter::Pipeline<'_>,
    prefix: Option<&WorkspacePath>,
    selection: Selection<'_>,
    visit: &mut dyn FnMut(TreeEvent) -> ControlFlow<()>,
) -> Result<(), ProbeError> {
    let options = convert_options();
    let rules = Rules::new(selection);
    let mut buffer = Vec::new();
    for entry in index.entries() {
        if let Some(interruption) = cx.interruption() {
            return Err(ProbeError::Interrupted(interruption));
        }
        // A link is a gap to the walk and a submodule is walked as its own checkout.
        if !matches!(entry.mode, Mode::FILE | Mode::FILE_EXECUTABLE) {
            continue;
        }
        let relative = entry.path(index);
        let display = join(prefix, &relative.to_str_lossy());
        let Some(path) = relative
            .to_str()
            .ok()
            .and_then(|relative| WorkspacePath::new(&join(prefix, relative)).ok())
        else {
            if visit(TreeEvent::Gap(WalkGap {
                path: display,
                reason: WalkGapReason::UnrepresentableName,
            }))
            .is_break()
            {
                return Ok(());
            }
            continue;
        };
        // Git tracks every entry of a tree, so its ignore rules leave none out.
        if !rules.lists(&path, false) {
            continue;
        }
        let event = match convert(
            repository,
            pipeline,
            entry.id,
            relative,
            options,
            &mut buffer,
        ) {
            Ok(bytes) => TreeEvent::File(TreeFile {
                language: rules.classify(&path).0,
                content: ContentId(*blake3::hash(&bytes).as_bytes()),
                bytes,
                path,
            }),
            Err(reason) => TreeEvent::Gap(WalkGap {
                path: display,
                reason: WalkGapReason::Unreadable(reason),
            }),
        };
        if visit(event).is_break() {
            return Ok(());
        }
    }
    Ok(())
}

/// Opens `tree` through the Git objects and configuration of the checkout at `checkout`, and
/// gives `body` the tree's index and the filter pipeline that converts its blobs as a checkout
/// of it into an empty directory would. Both the base map's bytes and a base checkout's files
/// come from here, so they cannot disagree. The pipeline reads attributes from the index as it
/// was built, so `body` may mark entries in it.
pub(crate) fn with_tree_files<T>(
    checkout: &Path,
    tree: &TreeId,
    body: impl FnOnce(
        &gix::Repository,
        &mut gix::index::File,
        &mut gix::filter::Pipeline<'_>,
    ) -> Result<T, ProbeError>,
) -> Result<T, ProbeError> {
    let repository = gix::open(checkout).map_err(git_error)?;
    let id = gix::ObjectId::from_hex(tree.0.as_bytes()).map_err(git_error)?;
    // As a checkout into an empty directory: the attributes come from the tree itself.
    let mut index = repository.index_from_tree(&id).map_err(git_error)?;
    let attributes = repository
        .attributes_only(
            &index,
            gix::worktree::stack::state::attributes::Source::IdMapping,
        )
        .map_err(git_error)?
        .detach();
    let mut pipeline = gix::filter::Pipeline::new(&repository, attributes).map_err(git_error)?;
    body(&repository, &mut index, &mut pipeline)
}

pub(crate) fn convert_options() -> to_worktree::Options {
    to_worktree::Options {
        can_delay: Delay::Forbid,
        ..Default::default()
    }
}

/// The bytes a checkout writes for one blob.
pub(crate) fn convert(
    repository: &gix::Repository,
    pipeline: &mut gix::filter::Pipeline<'_>,
    id: gix::ObjectId,
    relative: &gix::bstr::BStr,
    options: to_worktree::Options,
    buffer: &mut Vec<u8>,
) -> Result<Vec<u8>, String> {
    let blob = repository
        .find_object(id)
        .map_err(|error| error.to_string())?
        .detach();
    buffer.clear();
    match pipeline
        .convert_to_worktree(&blob.data, relative, options)
        .map_err(|error| error.to_string())?
    {
        ToWorktreeOutcome::Unchanged(bytes) | ToWorktreeOutcome::Buffer(bytes) => {
            Ok(bytes.to_vec())
        }
        mut process @ ToWorktreeOutcome::Process(_) => {
            process
                .read_to_end(buffer)
                .map_err(|error| error.to_string())?;
            Ok(std::mem::take(buffer))
        }
    }
}

fn join(prefix: Option<&WorkspacePath>, relative: &str) -> String {
    match prefix {
        Some(prefix) => format!("{}/{relative}", prefix.as_str()),
        None => relative.to_owned(),
    }
}

pub(crate) fn git_error(error: impl std::fmt::Display) -> ProbeError {
    ProbeError::Git(error.to_string())
}

enum Outcome {
    Gone,
    /// The bytes, their stat and when it was taken.
    Stable(Vec<u8>, FileStat, u64),
    /// Written while it was read.
    Changed,
}

/// One read of a working file, with its stat through the same handle before and after.
/// Opened sharing read, write and delete, so an editor saving or renaming it is never
/// refused, and without following a link.
fn read_once(path: &Path) -> io::Result<Outcome> {
    let mut file = match OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Outcome::Gone),
        Err(error) => return Err(error),
    };
    let before = stat(&file)?;
    let mut bytes = Vec::with_capacity(usize::try_from(before.size).unwrap_or(0));
    file.read_to_end(&mut bytes)?;
    let after = stat(&file)?;
    let taken = now_ticks();
    if before != after || bytes.len() as u64 != after.size {
        return Ok(Outcome::Changed);
    }
    Ok(Outcome::Stable(bytes, after, taken))
}

/// 100 ns ticks since 1601 by the system's precise clock (`SystemTime` reads
/// `GetSystemTimePreciseAsFileTime`), the clock a file's stamps are coarse readings of.
fn now_ticks() -> u64 {
    /// From 1601-01-01 to 1970-01-01.
    const UNIX_EPOCH_TICKS: u64 = 116_444_736_000_000_000;
    let since = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    u64::try_from(since.as_nanos() / 100)
        .unwrap_or(u64::MAX)
        .saturating_add(UNIX_EPOCH_TICKS)
}

fn stat(file: &std::fs::File) -> io::Result<FileStat> {
    let basic: FILE_BASIC_INFO = query(file, FileBasicInfo)?;
    let standard: FILE_STANDARD_INFO = query(file, FileStandardInfo)?;
    Ok(FileStat {
        size: u64::try_from(standard.EndOfFile).unwrap_or(0),
        modified_ticks: u64::try_from(basic.LastWriteTime).unwrap_or(0),
        changed_ticks: u64::try_from(basic.ChangeTime).unwrap_or(0),
    })
}
