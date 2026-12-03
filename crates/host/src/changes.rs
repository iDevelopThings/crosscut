//! What a checkout changed against a base, as `git status` sees it, for change impact
//! ([`SourceReader::changes`](crosscut_contracts::walk::SourceReader::changes)).
//!
//! `gix`'s status compares the index with a tree (`HEAD`'s, or the one named) and the working
//! files with the index, by stat first as Git does, and lists untracked files. Renames are not
//! tracked, so a moved file is a removal and an addition. The base's blobs are converted by
//! the filter pipeline under the checkout's own attributes, so their bytes compare with the
//! working files the index holds.

use std::collections::BTreeMap;
use std::ops::ControlFlow;
use std::path::Path;

use crosscut_contracts::analysis::ChangeBase;
use crosscut_contracts::host::ProbeError;
use crosscut_contracts::resource::RequestContext;
use crosscut_contracts::source::WorkspacePath;
use crosscut_contracts::walk::{ChangesError, CommitFiles, GitChange, GitSide};
use gix::bstr::{BStr, BString, ByteSlice};
use gix::status::index_worktree::Item as WorktreeItem;
use gix::status::plumbing::index_as_worktree::{Change, EntryStatus};

use crate::source::{convert, convert_options, git_error};

/// What one path's base and changed side are, as status reports them.
#[derive(Default)]
struct Seen {
    /// The base's blob: `Some(None)` when the base lacks the path.
    before: Option<Option<gix::ObjectId>>,
    /// The index's blob, for a staged comparison: `Some(None)` when the index lacks it.
    index: Option<Option<gix::ObjectId>>,
    /// Whether the working file is gone.
    removed: bool,
    /// Whether the working file differs from the index, or is untracked.
    worktree: bool,
}

fn probe(error: impl std::fmt::Display) -> ChangesError {
    ChangesError::Probe(git_error(error))
}

/// The length of the run of hex digits that starts `text`.
fn hex_run(text: &str) -> usize {
    text.bytes().take_while(u8::is_ascii_hexdigit).count()
}

/// The object `spec` names, as Git parses it. A spec that starts with, or names a describe
/// output ending in `-g`, a run of hex digits longer than an object ID names nothing, and is
/// refused before the parser sees it: `gix` panics comparing such a prefix with a stored ID.
fn parse_spec<'r>(
    repository: &'r gix::Repository,
    spec: &str,
) -> Result<gix::Id<'r>, ChangesError> {
    let longest = repository.object_hash().len_in_hex();
    let too_long = hex_run(spec) > longest
        || spec
            .match_indices("-g")
            .any(|(at, g)| hex_run(&spec[at + g.len()..]) > longest);
    if too_long {
        return Err(ChangesError::UnknownBase(format!(
            "`{spec}` names no commit: it is longer than an object ID"
        )));
    }
    repository
        .rev_parse_single(spec.as_bytes().as_bstr())
        .map_err(|error| ChangesError::UnknownBase(format!("`{spec}` names no commit: {error}")))
}

pub(crate) fn changes(
    cx: &RequestContext,
    checkout: &Path,
    base: &ChangeBase,
    visit: &mut dyn FnMut(GitChange) -> ControlFlow<()>,
) -> Result<(), ChangesError> {
    let interrupted = |cx: &RequestContext| {
        cx.interruption()
            .map(|why| ChangesError::Probe(ProbeError::Interrupted(why)))
    };
    if let Some(error) = interrupted(cx) {
        return Err(error);
    }
    let repository = gix::open(checkout).map_err(probe)?;
    let tree = match base {
        ChangeBase::Unstaged => None,
        ChangeBase::Staged => Some(repository.head_tree_id_or_empty().map_err(probe)?.detach()),
        ChangeBase::Commit(spec) => {
            let unknown = |error: &dyn std::fmt::Display| {
                ChangesError::UnknownBase(format!("`{spec}` names no commit: {error}"))
            };
            let id = parse_spec(&repository, spec)?;
            let tree = id
                .object()
                .map_err(|e| unknown(&e))?
                .peel_to_tree()
                .map_err(|e| unknown(&e))?;
            Some(tree.id)
        }
        ChangeBase::MergeBase(spec) => {
            let unknown = |error: &dyn std::fmt::Display| {
                ChangesError::UnknownBase(format!("`{spec}` names no commit: {error}"))
            };
            let commit = parse_spec(&repository, spec)?
                .object()
                .map_err(|e| unknown(&e))?
                .peel_to_commit()
                .map_err(|e| unknown(&e))?;
            let head = repository.head_id().map_err(|error| {
                ChangesError::UnknownBase(format!("HEAD names no commit: {error}"))
            })?;
            let shared = repository
                .merge_base(head.detach(), commit.id)
                .map_err(probe)?
                .ok_or_else(|| {
                    ChangesError::UnknownBase(format!("HEAD and `{spec}` have no merge base"))
                })?;
            let tree = shared
                .object()
                .map_err(probe)?
                .peel_to_tree()
                .map_err(probe)?;
            Some(tree.id)
        }
    };
    let worktree = !matches!(base, ChangeBase::Staged);
    let mut status = repository
        .status(gix::progress::Discard)
        .map_err(probe)?
        .index_worktree_submodules(None)
        .tree_index_track_renames(gix::status::tree_index::TrackRenames::Disabled)
        .index_worktree_rewrites(None)
        .untracked_files(if worktree {
            gix::status::UntrackedFiles::Files
        } else {
            gix::status::UntrackedFiles::None
        });
    // The tree the index is compared with: the base's; unstaged changes compare none.
    let items: Box<dyn Iterator<Item = Result<gix::status::Item, ChangesError>>> = match tree {
        Some(tree) => {
            status = status.head_tree(tree);
            Box::new(
                status
                    .into_iter(Vec::<BString>::new())
                    .map_err(probe)?
                    .map(|item| item.map_err(probe)),
            )
        }
        None => Box::new(
            status
                .into_index_worktree_iter(Vec::<BString>::new())
                .map_err(probe)?
                .map(|item| item.map(gix::status::Item::IndexWorktree).map_err(probe)),
        ),
    };
    let mut seen: BTreeMap<BString, Seen> = BTreeMap::new();
    let mut index_ids: BTreeMap<BString, gix::ObjectId> = BTreeMap::new();
    for item in items {
        if let Some(error) = interrupted(cx) {
            return Err(error);
        }
        let item = item?;
        match item {
            gix::status::Item::TreeIndex(change) if tree.is_some() => {
                use gix::diff::index::ChangeRef;
                let owned = |location: &BStr| BString::from(location.as_bytes());
                let (path, before, index) = match &change {
                    ChangeRef::Addition { location, id, .. } => {
                        (owned(location), None, Some(id.as_ref().to_owned()))
                    }
                    ChangeRef::Deletion { location, id, .. } => {
                        (owned(location), Some(id.as_ref().to_owned()), None)
                    }
                    ChangeRef::Modification {
                        location,
                        previous_id,
                        id,
                        ..
                    } => (
                        owned(location),
                        Some(previous_id.as_ref().to_owned()),
                        Some(id.as_ref().to_owned()),
                    ),
                    // Rename tracking is off, so a rewrite is never reported.
                    ChangeRef::Rewrite { .. } => continue,
                };
                let entry = seen.entry(path).or_default();
                entry.before = Some(before);
                entry.index = Some(index);
            }
            gix::status::Item::TreeIndex(_) => {}
            gix::status::Item::IndexWorktree(_) if !worktree => {}
            gix::status::Item::IndexWorktree(WorktreeItem::Modification {
                entry,
                rela_path,
                status,
                ..
            }) => {
                let removed = match status {
                    EntryStatus::Change(Change::Removed) => true,
                    EntryStatus::Change(Change::SubmoduleModification(_)) => continue,
                    EntryStatus::NeedsUpdate(_) => continue,
                    _ => false,
                };
                // Gitlinks are checkouts of their own.
                if entry.mode == gix::index::entry::Mode::COMMIT {
                    continue;
                }
                index_ids.insert(rela_path.clone(), entry.id);
                let seen = seen.entry(rela_path).or_default();
                seen.worktree = true;
                seen.removed = removed;
            }
            gix::status::Item::IndexWorktree(WorktreeItem::DirectoryContents { entry, .. }) => {
                if entry.status == gix::dir::entry::Status::Untracked
                    && entry.disk_kind == Some(gix::dir::entry::Kind::File)
                {
                    // Untracked: the index lacks it, and so does the base unless the
                    // comparison with the tree says otherwise.
                    seen.entry(entry.rela_path).or_default().worktree = true;
                }
            }
            gix::status::Item::IndexWorktree(WorktreeItem::Rewrite { .. }) => {}
        }
    }
    let index = repository.index_or_empty().map_err(probe)?;
    let attributes = repository
        .attributes_only(
            &index,
            gix::worktree::stack::state::attributes::Source::IdMapping,
        )
        .map_err(probe)?
        .detach();
    let mut pipeline = gix::filter::Pipeline::new(&repository, attributes).map_err(probe)?;
    let options = convert_options();
    let mut buffer = Vec::new();
    let mut bytes_of = |id: gix::ObjectId, path: &gix::bstr::BStr| {
        convert(&repository, &mut pipeline, id, path, options, &mut buffer)
            .map_err(|e| ChangesError::Probe(ProbeError::Io(format!("{path}: {e}"))))
    };
    for (path, seen) in seen {
        if let Some(error) = interrupted(cx) {
            return Err(error);
        }
        let Some(workspace_path) = path.to_str().ok().and_then(|p| WorkspacePath::new(p).ok())
        else {
            continue;
        };
        let change = match base {
            ChangeBase::Staged => {
                let (Some(before), Some(index)) = (seen.before, seen.index) else {
                    continue;
                };
                GitChange {
                    path: workspace_path,
                    before: before.map(|id| bytes_of(id, path.as_bstr())).transpose()?,
                    after: match index {
                        Some(id) => GitSide::Index(bytes_of(id, path.as_bstr())?),
                        None => GitSide::Removed,
                    },
                }
            }
            ChangeBase::Unstaged => {
                if !seen.worktree {
                    continue;
                }
                GitChange {
                    before: index_ids
                        .get(&path)
                        .map(|id| bytes_of(*id, path.as_bstr()))
                        .transpose()?,
                    path: workspace_path,
                    after: if seen.removed {
                        GitSide::Removed
                    } else {
                        GitSide::Worktree
                    },
                }
            }
            ChangeBase::Commit(_) | ChangeBase::MergeBase(_) => {
                // The tree's blob: the comparison with the index names it when they differ;
                // otherwise the index holds the tree's, if it holds the path at all.
                let before = match seen.before {
                    Some(before) => before,
                    None => index_ids.get(&path).copied(),
                };
                // Gone when the working file is, or when the index dropped it and the
                // working files do not hold it untracked.
                let removed = seen.removed || (seen.index == Some(None) && !seen.worktree);
                GitChange {
                    before: before.map(|id| bytes_of(id, path.as_bstr())).transpose()?,
                    path: workspace_path,
                    after: if removed {
                        GitSide::Removed
                    } else {
                        GitSide::Worktree
                    },
                }
            }
        };
        if visit(change).is_break() {
            break;
        }
    }
    Ok(())
}

pub(crate) fn at_commit(
    cx: &RequestContext,
    checkout: &Path,
    spec: &str,
    paths: &[WorkspacePath],
) -> Result<CommitFiles, ChangesError> {
    cx.check()
        .map_err(|why| ChangesError::Probe(ProbeError::Interrupted(why)))?;
    let repository = gix::open(checkout).map_err(probe)?;
    let unknown = |error: &dyn std::fmt::Display| {
        ChangesError::UnknownBase(format!("`{spec}` names no commit: {error}"))
    };
    let commit = parse_spec(&repository, spec)?
        .object()
        .map_err(|e| unknown(&e))?
        .peel_to_commit()
        .map_err(|e| unknown(&e))?;
    let tree = commit.tree().map_err(|e| unknown(&e))?;
    let mut files = Vec::with_capacity(paths.len());
    if !paths.is_empty() {
        // Converted under the checkout's own attributes, as `changes` converts a base.
        let index = repository.index_or_empty().map_err(probe)?;
        let attributes = repository
            .attributes_only(
                &index,
                gix::worktree::stack::state::attributes::Source::IdMapping,
            )
            .map_err(probe)?
            .detach();
        let mut pipeline = gix::filter::Pipeline::new(&repository, attributes).map_err(probe)?;
        let options = convert_options();
        let mut buffer = Vec::new();
        for path in paths {
            cx.check()
                .map_err(|why| ChangesError::Probe(ProbeError::Interrupted(why)))?;
            let entry = tree
                .lookup_entry_by_path(path.as_str())
                .map_err(probe)?
                .filter(|entry| entry.mode().is_blob());
            files.push(match entry {
                Some(entry) => Some(
                    convert(
                        &repository,
                        &mut pipeline,
                        entry.object_id(),
                        path.as_str().into(),
                        options,
                        &mut buffer,
                    )
                    .map_err(|e| ChangesError::Probe(ProbeError::Io(format!("{path}: {e}"))))?,
                ),
                None => None,
            });
        }
    }
    Ok(CommitFiles {
        commit: commit.id.to_hex().to_string(),
        files,
    })
}
