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
use crosscut_contracts::revision::{Snapshot, SnapshotError};
use crosscut_contracts::source::{ContentId, WorkspacePath};
use crosscut_contracts::walk::{ChangesError, GitChange, GitSide};

use crate::indexer::Indexer;
use crate::semantic::snapshot_error;

/// Most changed files one answer reads.
pub const MAX_CHANGED_FILES: usize = 256;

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
        let mut listed: Vec<GitChange> = Vec::new();
        let mut more = false;
        let outcome = parts
            .reader
            .changes(cx, snapshot.root(), base, &mut |change| {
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
        let mut set = ChangeSet::default();
        if more {
            set.gaps.push(CoverageGap {
                reason: GapReason::LimitReached,
                path: None,
                detail: format!(
                    "more than {MAX_CHANGED_FILES} files changed; the first {MAX_CHANGED_FILES} \
                     in path order are measured"
                ),
            });
        }
        for change in listed {
            cx.check()?;
            let path = change.path;
            let after = match change.after {
                GitSide::Removed => None,
                GitSide::Index(bytes) => Some(self.version(cx, &path, bytes, &mut set.gaps)?),
                GitSide::Worktree => {
                    // A file the view leaves out, such as one beneath an excluded tree, is not
                    // the workspace's.
                    let Some(entry) = snapshot.entry(cx, &path).map_err(snapshot_error)? else {
                        continue;
                    };
                    let bytes = match snapshot.read(cx, &path) {
                        Ok(bytes) => bytes,
                        Err(SnapshotError::Superseded(_)) => {
                            set.gaps.push(CoverageGap {
                                reason: GapReason::CheckoutChanged,
                                path: Some(path.clone()),
                                detail: "the file changed on disk after the revision was \
                                         indexed, so its change is not measured"
                                    .into(),
                            });
                            continue;
                        }
                        Err(error) => return Err(snapshot_error(error)),
                    };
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
            if let (Some(before), Some(after)) = (&before, &after)
                && before.bytes == after.bytes
            {
                continue;
            }
            set.files.push(ChangedFile {
                path,
                before,
                after,
            });
        }
        Ok(set)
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
