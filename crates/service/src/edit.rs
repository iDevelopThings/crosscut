//! The edit service (ADR 0007): edit plans, their verification, staged application, the
//! journal and recovery. Every write of workspace source goes through here.
//!
//! **Prepare.** A rename is routed like every semantic call ([`Semantic::prepare_rename`]).
//! Its operations become an [`EditPlan`] bound to the answer's revision, the view's project
//! and inputs, and the bytes of every file it changes. The plan is held in memory, at most
//! [`PLAN_LIMIT`] across the daemon, and its preview is returned.
//!
//! **Apply.** Nothing is written until every check of ADR 0007 §3 passes: the plan's
//! workspace is the call's, every file still holds its expected bytes (all read before any
//! is written), the revision is the plan's, the view's project and inputs are the plan's,
//! and the plan's answer was not partial for a transient reason. Then the journal record,
//! the staged files beside their targets, and the files put in place one by one, each told
//! apart by its content: not yet applied, applied, or changed by someone else, which is
//! preserved. Last, the indexer reads the written files ([`Indexer::wrote`]).
//!
//! **Recovery** repeats the placing step for a record left applying, and deletes what a
//! record left staging had staged. Records it finishes are kept for `workspace.status` until
//! the workspace's next application.
//!
//! **Locks.** One application per workspace at a time, under that workspace's own mutex;
//! the plan map's mutex guards memory only and is never held across a file, store or
//! indexer call.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crosscut_contracts::capability::Operation;
use crosscut_contracts::edit::{
    EditOutcome, EditPlan, EditPlanId, FileOperation, JournalOperation, JournalRecord,
    JournalState, PreparedEdit, PreviewEdit, PreviewFile, RenameQuery, SourceWriter, TextEdit,
};
use crosscut_contracts::error::DomainError;
use crosscut_contracts::evidence::{Answer, Coverage, GapReason};
use crosscut_contracts::host::ProbeError;
use crosscut_contracts::resource::RequestContext;
use crosscut_contracts::revision::Snapshot;
use crosscut_contracts::scope::{IdSource, WorkspaceId};
use crosscut_contracts::source::{ByteRange, ContentId, LineEnding, LineIndex, WorkspacePath};
use crosscut_contracts::store::{EditJournalStore, PAGE_LIMIT, WorkspaceRecord};
use crosscut_contracts::walk::SourceReader;

use crate::indexer::Indexer;
use crate::semantic::Semantic;

/// Most plans held across the daemon; the least recently prepared goes first.
pub const PLAN_LIMIT: usize = 64;

/// The extension of a staged replacement, which no plugin recognizes.
pub const STAGED_EXTENSION: &str = "crosscut-staged";

/// Most recovered records `workspace.status` reports.
const RECOVERED_LIMIT: u32 = 32;

const BOM: &[u8] = b"\xEF\xBB\xBF";

/// What the edit service is composed of.
pub struct EditParts {
    pub indexer: Arc<Indexer>,
    pub semantic: Arc<Semantic>,
    /// Reads and hashes the files a plan changes, as the indexer reads them.
    pub reader: Arc<dyn SourceReader>,
    pub writer: Arc<dyn SourceWriter>,
    pub journal: Arc<dyn EditJournalStore>,
    pub ids: Arc<dyn IdSource>,
}

/// Prepares and applies edit plans. See the module documentation.
pub struct Edits {
    parts: EditParts,
    plans: Mutex<Plans>,
    applying: Mutex<HashMap<WorkspaceId, Arc<Mutex<()>>>>,
}

#[derive(Default)]
struct Plans {
    held: HashMap<EditPlanId, EditPlan>,
    /// Oldest first.
    order: VecDeque<EditPlanId>,
}

/// A file a plan changes, read and checked at apply.
struct Checked {
    path: WorkspacePath,
    expected: ContentId,
    replacement: Vec<u8>,
}

impl Edits {
    pub fn new(parts: EditParts) -> Arc<Self> {
        Arc::new(Self {
            parts,
            plans: Mutex::default(),
            applying: Mutex::default(),
        })
    }

    /// Prepares the rename `query` asks for, in a workspace the caller has validated, and
    /// holds its plan (ADR 0007 §2).
    pub fn prepare_rename(
        &self,
        cx: &RequestContext,
        record: WorkspaceRecord,
        query: RenameQuery,
    ) -> Result<Answer<PreparedEdit>, DomainError> {
        if query.new_name.is_empty() {
            return Err(DomainError::InvalidArgument("the new name is empty".into()));
        }
        let renamed = self
            .parts
            .semantic
            .prepare_rename(cx, record.clone(), &query)?;
        let answer = renamed.answer;
        for operation in &answer.value {
            let refused = match operation {
                FileOperation::Modify { .. } => continue,
                FileOperation::Create { path, .. } => format!("create {}", path.as_str()),
                FileOperation::Delete { path, .. } => format!("delete {}", path.as_str()),
                FileOperation::Rename { from, to, .. } => {
                    format!("rename {} to {}", from.as_str(), to.as_str())
                }
            };
            return Err(DomainError::Unavailable {
                operation: Operation::PrepareRename,
                reason: format!(
                    "the rename would {refused}; the edit service applies changes to existing \
                     files only"
                ),
            });
        }
        let snapshot: Arc<dyn Snapshot> = match renamed.snapshot {
            Some(snapshot) => snapshot,
            None => Arc::new(self.parts.indexer.snapshot(
                cx,
                record.clone(),
                Some(answer.revision),
            )?),
        };
        let mut files = Vec::with_capacity(answer.value.len());
        for operation in &answer.value {
            let FileOperation::Modify {
                path,
                expected,
                edits,
            } = operation
            else {
                unreachable!("refused above");
            };
            let bytes = snapshot.read(cx, path).map_err(|error| {
                DomainError::Internal(format!(
                    "the rename edits {}, which cannot be read at its revision: {error:?}",
                    path.as_str()
                ))
            })?;
            if content_of(&bytes) != *expected {
                return Err(DomainError::Internal(format!(
                    "the rename of {} was computed against other bytes than its revision's",
                    path.as_str()
                )));
            }
            files.push(PreviewFile {
                path: path.clone(),
                edits: preview(path, &bytes, edits)?,
            });
        }
        let plan = EditPlan {
            id: EditPlanId(self.parts.ids.next_id()),
            revision: answer.revision,
            project: Some(renamed.binding.project),
            inputs: Some(renamed.binding.inputs),
            provenance: answer.provenance.clone(),
            coverage: answer.coverage.clone(),
            asked: query.path,
            operations: answer.value.clone(),
        };
        let id = plan.id;
        self.hold(plan);
        Ok(Answer {
            revision: answer.revision,
            provenance: answer.provenance,
            coverage: answer.coverage,
            value: PreparedEdit { plan: id, files },
        })
    }

    /// The held plan `id`, if `workspace` owns it. A plan of another workspace is refused
    /// before the workspace is resolved, so its checkout is never touched (ADR 0007 §3.1).
    pub fn plan_of(&self, workspace: WorkspaceId, id: EditPlanId) -> Result<EditPlan, DomainError> {
        let plans = lock(&self.plans);
        let plan = plans.held.get(&id).ok_or(DomainError::UnknownPlan(id))?;
        if plan.revision.workspace_id != workspace {
            return Err(DomainError::WrongScope {
                expected: plan.revision.workspace_id,
                actual: workspace,
            });
        }
        Ok(plan.clone())
    }

    /// Verifies and applies `plan` in the workspace the caller validated (ADR 0007 §3, §4).
    pub fn apply(
        &self,
        cx: &RequestContext,
        record: WorkspaceRecord,
        plan: EditPlan,
    ) -> Result<EditOutcome, DomainError> {
        if plan.revision.workspace_id != record.id {
            return Err(DomainError::WrongScope {
                expected: plan.revision.workspace_id,
                actual: record.id,
            });
        }
        let cx = &cx.for_repository(record.repository);
        let gate = self.gate(record.id);
        let _applying = lock(&gate);
        let checked = self.verify(cx, &record, &plan)?;

        // What recovery left to report is superseded by this application.
        for finished in self.parts.journal.finished(cx, record.id, PAGE_LIMIT)? {
            self.parts.journal.remove(cx, finished.plan)?;
        }
        let journal = JournalRecord {
            plan: plan.id,
            workspace: record.id,
            state: JournalState::Staged,
            operations: checked
                .iter()
                .map(|file| JournalOperation {
                    path: file.path.clone(),
                    expected: Some(file.expected),
                    replacement: Some(content_of(&file.replacement)),
                })
                .collect(),
        };
        self.parts.journal.begin(cx, journal.clone())?;
        for file in &checked {
            let staged = staged_path(&record.root, &file.path, plan.id);
            if let Err(error) = self.parts.writer.stage(&staged, &file.replacement) {
                self.unstage(&record.root, &journal);
                self.parts.journal.remove(cx, plan.id)?;
                return Err(error);
            }
        }
        self.parts
            .journal
            .advance(cx, plan.id, JournalState::Applying)?;
        // A failure from here on leaves the record applying: the next start finishes it.
        let (applied, conflicts) = self.place(cx, &record.root, &journal)?;
        self.parts.journal.remove(cx, plan.id)?;
        self.forget(plan.id);
        // The files are written: a pass that fails or is cancelled leaves the answer without
        // a revision, and the next read catches up as after any edit.
        let revision = self
            .parts
            .indexer
            .wrote(cx, &record, applied.clone())
            .ok()
            .flatten();
        Ok(EditOutcome {
            applied,
            conflicts,
            revision,
        })
    }

    /// The checks of ADR 0007 §3, steps 3–7, and each file's new bytes.
    fn verify(
        &self,
        cx: &RequestContext,
        record: &WorkspaceRecord,
        plan: &EditPlan,
    ) -> Result<Vec<Checked>, DomainError> {
        let current = self.parts.indexer.current(cx, record.clone())?;
        let mut checked = Vec::with_capacity(plan.operations.len());
        let mut changed = Vec::new();
        for operation in &plan.operations {
            let FileOperation::Modify {
                path,
                expected,
                edits,
            } = operation
            else {
                return Err(DomainError::Internal(
                    "a held plan creates, deletes or renames a file".into(),
                ));
            };
            let now = self.read(cx, &absolute(&record.root, path))?;
            match now {
                Some((content, bytes)) if content == *expected => checked.push(Checked {
                    path: path.clone(),
                    expected: *expected,
                    replacement: splice(path, &bytes, edits)?,
                }),
                _ => changed.push(path.clone()),
            }
        }
        if !changed.is_empty() {
            return Err(DomainError::PlanStale {
                detail: format!(
                    "{} changed since the plan was prepared",
                    changed
                        .iter()
                        .map(WorkspacePath::as_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                paths: changed,
            });
        }
        if let Some(gap) = current
            .gaps
            .iter()
            .find(|gap| gap.reason == GapReason::CheckoutChanged)
        {
            return Err(stale(format!(
                "the workspace's changes could not be caught up with: {}",
                gap.detail
            )));
        }
        let latest = current.snapshot.revision();
        if latest != plan.revision {
            return Err(stale(format!(
                "the workspace moved from revision {} to {} since the plan was prepared",
                plan.revision.sequence, latest.sequence
            )));
        }
        let snapshot: Arc<dyn Snapshot> = Arc::new(current.snapshot);
        if let (Some(project), Some(inputs)) = (plan.project, plan.inputs) {
            let now = self
                .parts
                .semantic
                .binding(cx, record.clone(), &snapshot, &plan.asked)?;
            if now.project != project || now.inputs != inputs {
                return Err(stale(
                    "the project the plan was prepared in, or its configuration, changed".into(),
                ));
            }
        }
        if let Coverage::Partial(gaps) = &plan.coverage
            && let Some(gap) = gaps.iter().find(|gap| {
                matches!(
                    gap.reason,
                    GapReason::BackendLoading | GapReason::CheckoutChanged
                )
            })
        {
            return Err(stale(format!(
                "the plan was prepared from an incomplete answer ({}); prepare it again",
                gap.detail
            )));
        }
        Ok(checked)
    }

    /// Puts each staged replacement in place, telling each target apart by its content: not
    /// yet applied (replaced), applied (left), or changed by someone else (preserved, and its
    /// staged file deleted). A staged file that does not hold its replacement is never put
    /// in place. Safe to repeat.
    fn place(
        &self,
        cx: &RequestContext,
        root: &Path,
        journal: &JournalRecord,
    ) -> Result<(Vec<WorkspacePath>, Vec<WorkspacePath>), DomainError> {
        let (mut applied, mut conflicts) = (Vec::new(), Vec::new());
        for operation in &journal.operations {
            let target = absolute(root, &operation.path);
            let staged = staged_path(root, &operation.path, journal.plan);
            let now = self.read(cx, &target)?.map(|(content, _)| content);
            if now == operation.replacement {
                self.parts.writer.discard(&staged)?;
                applied.push(operation.path.clone());
            } else if now == operation.expected
                && self.read(cx, &staged)?.map(|(content, _)| content) == operation.replacement
            {
                self.parts.writer.replace(&staged, &target)?;
                applied.push(operation.path.clone());
            } else {
                self.parts.writer.discard(&staged)?;
                conflicts.push(operation.path.clone());
            }
        }
        Ok((applied, conflicts))
    }

    /// Records still staging or applying, a page at a time from `after`, for recovery.
    pub fn unfinished(
        &self,
        cx: &RequestContext,
        after: Option<EditPlanId>,
    ) -> Result<Vec<JournalRecord>, DomainError> {
        Ok(self.parts.journal.unfinished(cx, after, PAGE_LIMIT)?)
    }

    /// Finishes one record the daemon found unfinished at startup, in its workspace the
    /// caller validated (ADR 0007 §4). Returns the state it was left in.
    pub fn recover(
        &self,
        cx: &RequestContext,
        record: &WorkspaceRecord,
        journal: JournalRecord,
    ) -> Result<JournalState, DomainError> {
        let state = match journal.state {
            JournalState::Staged => {
                self.unstage(&record.root, &journal);
                JournalState::RolledBack
            }
            JournalState::Applying => {
                let (_, conflicts) = self.place(cx, &record.root, &journal)?;
                if conflicts.is_empty() {
                    JournalState::Committed
                } else {
                    JournalState::Conflicted { paths: conflicts }
                }
            }
            finished => return Ok(finished),
        };
        self.parts
            .journal
            .advance(cx, journal.plan, state.clone())?;
        Ok(state)
    }

    /// Marks a record whose checkout is gone or replaced conflicted in every file, touching
    /// nothing.
    pub fn abandon(&self, cx: &RequestContext, journal: JournalRecord) -> Result<(), DomainError> {
        let paths = journal
            .operations
            .into_iter()
            .map(|operation| operation.path)
            .collect();
        Ok(self
            .parts
            .journal
            .advance(cx, journal.plan, JournalState::Conflicted { paths })?)
    }

    /// What recovery finished in the workspace, for `workspace.status`.
    pub fn recovered(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
    ) -> Result<Vec<JournalRecord>, DomainError> {
        Ok(self
            .parts
            .journal
            .finished(cx, workspace, RECOVERED_LIMIT)?)
    }

    /// Deletes every staged file of `journal`, best effort: a staged file left behind is
    /// never put in place, since its record is gone or finished.
    fn unstage(&self, root: &Path, journal: &JournalRecord) {
        for operation in &journal.operations {
            let _ = self
                .parts
                .writer
                .discard(&staged_path(root, &operation.path, journal.plan));
        }
    }

    fn read(
        &self,
        cx: &RequestContext,
        path: &Path,
    ) -> Result<Option<(ContentId, Vec<u8>)>, DomainError> {
        match self.parts.reader.read(cx, path) {
            Ok(read) => Ok(read.map(|read| (read.content, read.bytes))),
            Err(ProbeError::Interrupted(why)) => Err(why.into()),
            Err(error) => Err(DomainError::Io(format!(
                "cannot read {}: {error:?}",
                path.display()
            ))),
        }
    }

    fn hold(&self, plan: EditPlan) {
        let mut plans = lock(&self.plans);
        while plans.held.len() >= PLAN_LIMIT {
            let Some(oldest) = plans.order.pop_front() else {
                break;
            };
            plans.held.remove(&oldest);
        }
        plans.order.push_back(plan.id);
        plans.held.insert(plan.id, plan);
    }

    fn forget(&self, id: EditPlanId) {
        let mut plans = lock(&self.plans);
        plans.held.remove(&id);
        plans.order.retain(|held| *held != id);
    }

    fn gate(&self, workspace: WorkspaceId) -> Arc<Mutex<()>> {
        lock(&self.applying).entry(workspace).or_default().clone()
    }
}

fn stale(detail: String) -> DomainError {
    DomainError::PlanStale {
        paths: Vec::new(),
        detail,
    }
}

pub fn content_of(bytes: &[u8]) -> ContentId {
    ContentId(*blake3::hash(bytes).as_bytes())
}

fn absolute(root: &Path, path: &WorkspacePath) -> PathBuf {
    let mut out = root.to_path_buf();
    out.extend(path.as_str().split('/'));
    out
}

/// Where `path`'s replacement is staged for `plan`: beside it, as
/// `.<name>.<plan>.crosscut-staged`, so recovery finds it from the journal alone.
pub fn staged_path(root: &Path, path: &WorkspacePath, plan: EditPlanId) -> PathBuf {
    let target = absolute(root, path);
    let name = target
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    target.with_file_name(format!(".{name}.{:032x}.{STAGED_EXTENSION}", plan.0))
}

/// The line ending a file uses throughout, if it uses one.
fn line_ending(bytes: &[u8]) -> LineEnding {
    let (mut crlf, mut lf) = (0usize, 0usize);
    for (i, byte) in bytes.iter().enumerate() {
        if *byte == b'\n' {
            if i > 0 && bytes[i - 1] == b'\r' {
                crlf += 1;
            } else {
                lf += 1;
            }
        }
    }
    match (crlf, lf) {
        (0, 0) => LineEnding::None,
        (_, 0) => LineEnding::CrLf,
        (0, _) => LineEnding::Lf,
        _ => LineEnding::Mixed,
    }
}

/// `text` with its line breaks written as `ending`, when the file has one ending.
fn with_line_ending(text: &str, ending: LineEnding) -> String {
    let normalized = text.replace("\r\n", "\n");
    match ending {
        LineEnding::CrLf => normalized.replace('\n', "\r\n"),
        LineEnding::Lf => normalized,
        LineEnding::Mixed | LineEnding::None => text.to_owned(),
    }
}

/// Checks a file's edits against its bytes: in order, within the file, outside a byte-order
/// mark, on UTF-8 character boundaries. Only a backend defect breaks one.
fn check<'b>(
    path: &WorkspacePath,
    bytes: &'b [u8],
    edits: &[TextEdit],
) -> Result<&'b str, DomainError> {
    let text = std::str::from_utf8(bytes).map_err(|_| {
        DomainError::Internal(format!(
            "the rename edits {}, which is not UTF-8",
            path.as_str()
        ))
    })?;
    let floor = if bytes.starts_with(BOM) { BOM.len() } else { 0 };
    let mut end = floor;
    for edit in edits {
        let ByteRange { start, end: stop } = edit.range;
        let (start, stop) = (start as usize, stop as usize);
        if start < end || stop < start || stop > bytes.len() {
            return Err(DomainError::Internal(format!(
                "the rename's edits of {} overlap, are out of order, leave the file or touch \
                 its byte-order mark",
                path.as_str()
            )));
        }
        if !text.is_char_boundary(start) || !text.is_char_boundary(stop) {
            return Err(DomainError::Internal(format!(
                "an edit of {} splits a character",
                path.as_str()
            )));
        }
        end = stop;
    }
    Ok(text)
}

/// The preview of one file's edits.
fn preview(
    path: &WorkspacePath,
    bytes: &[u8],
    edits: &[TextEdit],
) -> Result<Vec<PreviewEdit>, DomainError> {
    let text = check(path, bytes, edits)?;
    let index = LineIndex::of_bytes(bytes)
        .ok_or_else(|| DomainError::InvalidArgument(format!("{} is too large", path.as_str())))?;
    Ok(edits
        .iter()
        .map(|edit| PreviewEdit {
            range: edit.range,
            lines: index.span(edit.range),
            // `check` found both ends on character boundaries.
            span: index
                .char_span(bytes, edit.range)
                .expect("a checked range ends on characters"),
            old_text: text[edit.range.start as usize..edit.range.end as usize].to_owned(),
            new_text: edit.new_text.clone(),
        })
        .collect())
}

/// `bytes` with `edits` spliced in, each edit's line breaks in the file's own ending
/// (ADR 0007 §3, Bytes).
fn splice(path: &WorkspacePath, bytes: &[u8], edits: &[TextEdit]) -> Result<Vec<u8>, DomainError> {
    check(path, bytes, edits)?;
    let ending = line_ending(bytes);
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0usize;
    for edit in edits {
        out.extend_from_slice(&bytes[at..edit.range.start as usize]);
        out.extend_from_slice(with_line_ending(&edit.new_text, ending).as_bytes());
        at = edit.range.end as usize;
    }
    out.extend_from_slice(&bytes[at..]);
    Ok(out)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(text: &str) -> WorkspacePath {
        WorkspacePath::new(text).unwrap()
    }

    fn edit(start: u32, end: u32, text: &str) -> TextEdit {
        TextEdit {
            range: ByteRange { start, end },
            new_text: text.into(),
        }
    }

    /// Every byte outside the edits is kept, a byte-order mark and non-ASCII text before an
    /// edit included, and a new line break takes the file's ending.
    #[test]
    fn a_splice_keeps_every_other_byte_and_the_files_line_ending() {
        let file = "\u{feff}// Grüße 🎉\r\nclass Hello {}\r\n";
        let at = file.find("Hello").unwrap() as u32;
        let out = splice(
            &path("a.toy"),
            file.as_bytes(),
            &[edit(at, at + 5, "Bye\n// two")],
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "\u{feff}// Grüße 🎉\r\nclass Bye\r\n// two {}\r\n"
        );
        let lf = splice(&path("b.toy"), b"a\nb\n", &[edit(0, 1, "x\r\ny")]).unwrap();
        assert_eq!(lf, b"x\ny\nb\n");
        let mixed = splice(&path("c.toy"), b"a\r\nb\n", &[edit(0, 1, "x\ny")]).unwrap();
        assert_eq!(mixed, b"x\ny\r\nb\n");
    }

    /// An edit into the byte-order mark, across a character, out of order or past the end is
    /// refused.
    #[test]
    fn an_edit_a_backend_could_only_get_wrong_is_refused() {
        let file = "\u{feff}é x".as_bytes();
        for edits in [
            vec![edit(0, 3, "")],
            vec![edit(4, 5, "")],
            vec![edit(6, 7, ""), edit(3, 5, "")],
            vec![edit(6, 9, "")],
        ] {
            assert!(
                matches!(
                    splice(&path("a.toy"), file, &edits),
                    Err(DomainError::Internal(_))
                ),
                "{edits:?}"
            );
        }
        assert!(splice(&path("a.toy"), file, &[edit(3, 5, "e")]).is_ok());
    }

    #[test]
    fn a_staged_file_is_named_beside_its_target_by_its_plan() {
        let staged = staged_path(Path::new(r"C:\w"), &path("src/A.toy"), EditPlanId(0xab));
        assert_eq!(
            staged,
            Path::new(r"C:\w\src\.A.toy.000000000000000000000000000000ab.crosscut-staged")
        );
    }
}
