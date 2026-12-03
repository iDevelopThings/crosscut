//! A workspace's changes against a base, for change impact: Git's list of changed files
//! ([`SourceReader::changes`]), each with both versions' bytes and facts.
//!
//! The changed side is the revision's own file when it is the working file, so its facts are
//! the stored ones the graph answers from; the index's bytes and the base's are extracted
//! under the rules the walk would give the path, read from the fact store first when the
//! same bytes were indexed before.

use std::ops::ControlFlow;
use std::sync::Arc;

use crosscut_contracts::analysis::{ChangeBase, ChangeSet, ChangedFile, FileVersion};
use crosscut_contracts::error::DomainError;
use crosscut_contracts::evidence::{CoverageGap, GapReason};
use crosscut_contracts::graph::{ExtractError, ExtractInput, FactKey, ProfileChoice};
use crosscut_contracts::resource::RequestContext;
use crosscut_contracts::revision::{FileEntry, Snapshot, SnapshotError};
use crosscut_contracts::source::{ContentId, WorkspacePath};
use crosscut_contracts::walk::{ChangesError, GitChange, GitSide};

use crate::indexer::Indexer;
use crate::semantic::snapshot_error;
use crate::unsupported::unowned;

/// Most changed files one answer reads.
pub const MAX_CHANGED_FILES: usize = 256;

/// One file a checkout changed against a base, with the bytes of each side.
pub(crate) struct ChangedBytes {
    pub(crate) path: WorkspacePath,
    /// The base's bytes; `None` when the base lacks the file.
    pub(crate) before: Option<Vec<u8>>,
    pub(crate) after: ChangedSide,
}

pub(crate) enum ChangedSide {
    Removed,
    /// Git's index holds these bytes.
    Index(Vec<u8>),
    /// The revision's own working file.
    Worktree(FileEntry, Arc<[u8]>),
}

impl Indexer {
    /// The files in which the checkout of `snapshot` differs from `base`, at most
    /// [`MAX_CHANGED_FILES`], with what was left out as gaps. A base Git names no commit by is
    /// [`DomainError::InvalidArgument`].
    pub fn changes(
        &self,
        cx: &RequestContext,
        snapshot: &dyn Snapshot,
        base: &ChangeBase,
    ) -> Result<ChangeSet, DomainError> {
        let parts = self.parts();
        let mut set = ChangeSet::default();
        let (changed, _) = self.changed_bytes(cx, snapshot, base, &mut set.gaps, &|_| true)?;
        let mut unsupported = Vec::new();
        for change in changed {
            cx.check()?;
            let path = change.path;
            let after = match change.after {
                ChangedSide::Removed => None,
                ChangedSide::Index(bytes) => Some(self.version(cx, &path, bytes, &mut set.gaps)?),
                ChangedSide::Worktree(entry, bytes) => {
                    let facts = match &entry.extraction {
                        Some(_) => parts
                            .symbols
                            .file_facts(cx, snapshot.revision(), &path)?
                            .and_then(|(_, facts)| facts),
                        None => None,
                    };
                    Some(FileVersion {
                        bytes,
                        language: entry.extraction.map(|profile| profile.language),
                        facts,
                    })
                }
            };
            let before = match change.before {
                Some(bytes) => Some(self.version(cx, &path, bytes, &mut set.gaps)?),
                None => None,
            };
            if unowned(&parts.plugins, &path) {
                unsupported.push(path.clone());
            }
            set.files.push(ChangedFile {
                path,
                before,
                after,
            });
        }
        set.unsupported = crate::unsupported::summary(&unsupported);
        Ok(set)
    }

    /// The files in which the checkout of `snapshot` differs from `base` that `keep` takes,
    /// at most [`MAX_CHANGED_FILES`] of them, with their bytes on each side, and whether more
    /// were left out; a file whose two sides hold the same bytes is left out. What could not
    /// be listed or read is added to `gaps`. A base Git names no commit by is
    /// [`DomainError::InvalidArgument`].
    pub(crate) fn changed_bytes(
        &self,
        cx: &RequestContext,
        snapshot: &dyn Snapshot,
        base: &ChangeBase,
        gaps: &mut Vec<CoverageGap>,
        keep: &dyn Fn(&GitChange) -> bool,
    ) -> Result<(Vec<ChangedBytes>, bool), DomainError> {
        let parts = self.parts();
        let mut listed: Vec<GitChange> = Vec::new();
        let mut more = false;
        let outcome = parts
            .reader
            .changes(cx, snapshot.root(), base, &mut |change| {
                if !keep(&change) {
                    return ControlFlow::Continue(());
                }
                if listed.len() == MAX_CHANGED_FILES {
                    more = true;
                    return ControlFlow::Break(());
                }
                listed.push(change);
                ControlFlow::Continue(())
            });
        match outcome {
            Ok(()) => {}
            Err(ChangesError::UnknownBase(why)) => return Err(DomainError::InvalidArgument(why)),
            Err(ChangesError::Probe(error)) => return Err(error.into()),
        }
        if more {
            gaps.push(CoverageGap {
                reason: GapReason::LimitReached,
                path: None,
                detail: format!(
                    "more than {MAX_CHANGED_FILES} files changed; the first {MAX_CHANGED_FILES} \
                     in path order are measured"
                ),
            });
        }
        let mut files = Vec::new();
        for change in listed {
            cx.check()?;
            let path = change.path;
            let after = match change.after {
                GitSide::Removed => ChangedSide::Removed,
                GitSide::Index(bytes) => ChangedSide::Index(bytes),
                GitSide::Worktree => {
                    // A file the view leaves out, such as one beneath an excluded tree, is not
                    // the workspace's.
                    let Some(entry) = snapshot.entry(cx, &path).map_err(snapshot_error)? else {
                        continue;
                    };
                    match snapshot.read(cx, &path) {
                        Ok(bytes) => ChangedSide::Worktree(entry, bytes),
                        Err(SnapshotError::Superseded(_)) => {
                            gaps.push(CoverageGap {
                                reason: GapReason::CheckoutChanged,
                                path: Some(path.clone()),
                                detail: "the file changed on disk after the revision was \
                                         indexed, so its change is not measured"
                                    .into(),
                            });
                            continue;
                        }
                        Err(error) => return Err(snapshot_error(error)),
                    }
                }
            };
            let same = match (&change.before, &after) {
                (Some(before), ChangedSide::Index(bytes)) => before == bytes,
                (Some(before), ChangedSide::Worktree(_, bytes)) => before[..] == bytes[..],
                _ => false,
            };
            if same {
                continue;
            }
            files.push(ChangedBytes {
                path,
                before: change.before,
                after,
            });
        }
        Ok((files, more))
    }

    /// `bytes` of `path` with the facts the walk's rules give them: the first plugin that
    /// recognizes the path, as the walk assigns it, and its rules for the path's name.
    fn version(
        &self,
        cx: &RequestContext,
        path: &WorkspacePath,
        bytes: Vec<u8>,
        gaps: &mut Vec<CoverageGap>,
    ) -> Result<FileVersion, DomainError> {
        let parts = self.parts();
        let bytes: Arc<[u8]> = bytes.into();
        let Some(plugin) = parts.plugins.iter().find(|plugin| plugin.recognizes(path)) else {
            return Ok(FileVersion {
                bytes,
                language: None,
                facts: None,
            });
        };
        let language = plugin.id();
        let profile = match parts.extractor.profile(&language, path) {
            ProfileChoice::Rules(profile) => profile,
            ProfileChoice::NoRules => {
                return Ok(FileVersion {
                    bytes,
                    language: Some(language),
                    facts: None,
                });
            }
            ProfileChoice::Unavailable(why) => {
                gaps.push(CoverageGap {
                    reason: GapReason::Other,
                    path: Some(path.clone()),
                    detail: format!("the file's rules cannot be used: {why}"),
                });
                return Ok(FileVersion {
                    bytes,
                    language: Some(language),
                    facts: None,
                });
            }
        };
        let content = ContentId(*blake3::hash(&bytes).as_bytes());
        let key = FactKey {
            content,
            profile: profile.clone(),
        };
        let stored = parts.facts.get_many(cx, std::slice::from_ref(&key))?;
        let facts = match stored.into_iter().next().flatten() {
            Some(facts) => Some(facts),
            None => {
                let input = ExtractInput {
                    content,
                    bytes: &bytes,
                    previous: None,
                };
                match parts.extractor.extract(cx, &profile, input) {
                    Ok(facts) => Some(Arc::new(facts)),
                    Err(ExtractError::Interrupted(why)) => return Err(why.into()),
                    Err(error) => {
                        gaps.push(CoverageGap {
                            reason: GapReason::Other,
                            path: Some(path.clone()),
                            detail: format!(
                                "the base's version could not be extracted ({error:?}), so its \
                                 definitions are not compared"
                            ),
                        });
                        None
                    }
                }
            }
        };
        Ok(FileVersion {
            bytes,
            language: Some(language),
            facts,
        })
    }
}
