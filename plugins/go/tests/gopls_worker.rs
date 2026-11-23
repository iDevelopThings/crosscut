//! The generic worker driving the installed gopls through the Go plugin's description.
//!
//! Ignored by default: it needs `gopls` and `go` on PATH. Run it with
//! `cargo test -p crosscut-lang-go --test gopls_worker -- --ignored`.
//!
//! The process host here is a test double built on `std::process` (no job object, memory
//! claim or CPU class), so this shows the worker and gopls agree on the protocol, not how the
//! daemon's host accounts for the process.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crosscut_contracts::BoxFuture;
use crosscut_contracts::error::DomainError;
use crosscut_contracts::evidence::{Coverage, PageRequest};
use crosscut_contracts::project::{InputFingerprint, ProjectCandidate};
use crosscut_contracts::resource::{
    CpuClass, ManagedProcess, ProcessHost, ProcessSpec, ProcessStreams, RequestContext,
};
use crosscut_contracts::revision::{FileChange, FileEntry, Snapshot, SnapshotBase, SnapshotError};
use crosscut_contracts::scope::{ProjectContextId, RepositoryId, WorkspaceId, WorkspaceRevision};
use crosscut_contracts::semantic::{
    CheckoutActivity, DiagnosticScope, Readiness, ResolvedFile, SemanticWorker, ViewId, ViewSource,
    ViewSpec,
};
use crosscut_contracts::settings::SettingValue;
use crosscut_contracts::source::{ContentId, SourcePosition, WorkspacePath};
use crosscut_lang_go::server::Gopls;
use crosscut_lsp::{LspWorker, WorkerConfig};

struct StdHost {
    spawned: Mutex<Vec<Arc<StdProcess>>>,
}

struct StdProcess {
    child: Mutex<Child>,
    streams: Mutex<Option<ProcessStreams>>,
}

impl ManagedProcess for StdProcess {
    fn process_id(&self) -> u32 {
        self.child.lock().unwrap().id()
    }
    fn take_streams(&self) -> Option<ProcessStreams> {
        self.streams.lock().unwrap().take()
    }
    fn private_commit_bytes(&self) -> u64 {
        0
    }
    fn try_exit_code(&self) -> Option<i32> {
        let status = self.child.lock().unwrap().try_wait().ok().flatten()?;
        Some(status.code().unwrap_or(-1))
    }
    fn set_cpu_class(&self, _: CpuClass) {}
    fn kill(&self) {
        let mut child = self.child.lock().unwrap();
        let _ = child.kill();
        let _ = child.wait();
    }
}

impl Drop for StdProcess {
    fn drop(&mut self) {
        self.kill();
    }
}

impl ProcessHost for StdHost {
    fn bundled_program(&self, _: &Path) -> Option<PathBuf> {
        None
    }

    fn spawn<'a>(
        &'a self,
        _: &'a RequestContext,
        spec: ProcessSpec,
    ) -> BoxFuture<'a, Result<Arc<dyn ManagedProcess>, DomainError>> {
        Box::pin(async move {
            let mut command = Command::new(&spec.program);
            command
                .args(&spec.args)
                .envs(spec.environment.iter().map(|(k, v)| (k, v)))
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            if let Some(dir) = &spec.working_directory {
                command.current_dir(dir);
            }
            let mut child = command
                .spawn()
                .map_err(|error| DomainError::Io(error.to_string()))?;
            let streams = ProcessStreams {
                stdin: Box::new(child.stdin.take().unwrap()),
                stdout: Box::new(child.stdout.take().unwrap()),
                stderr: Box::new(child.stderr.take().unwrap()),
            };
            let process = Arc::new(StdProcess {
                child: Mutex::new(child),
                streams: Mutex::new(Some(streams)),
            });
            self.spawned.lock().unwrap().push(process.clone());
            Ok(process as Arc<dyn ManagedProcess>)
        })
    }
}

/// A checkout nothing writes to while the test runs.
struct Quiet;

impl CheckoutActivity for Quiet {
    fn changed_after(&self, _: WorkspaceRevision) -> bool {
        false
    }
}

/// A view of a directory as it is on disk.
struct DiskSnapshot {
    workspace: WorkspaceId,
    root: PathBuf,
    files: BTreeMap<WorkspacePath, Vec<u8>>,
}

impl DiskSnapshot {
    fn new(root: &Path, workspace: u128) -> Self {
        let mut files = BTreeMap::new();
        for entry in std::fs::read_dir(root).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name().to_string_lossy().into_owned();
            files.insert(
                WorkspacePath::new(&name).unwrap(),
                std::fs::read(entry.path()).unwrap(),
            );
        }
        Self {
            workspace: WorkspaceId(workspace),
            root: root.to_path_buf(),
            files,
        }
    }

    fn entry_of(&self, path: &WorkspacePath) -> Option<FileEntry> {
        self.files.get(path).map(|bytes| FileEntry {
            path: path.clone(),
            content: ContentId([bytes.len() as u8; 32]),
            size: bytes.len() as u64,
            extraction: None,
        })
    }
}

impl Snapshot for DiskSnapshot {
    fn revision(&self) -> WorkspaceRevision {
        WorkspaceRevision {
            workspace_id: self.workspace,
            sequence: 1,
        }
    }
    fn root(&self) -> &Path {
        &self.root
    }
    fn entry(
        &self,
        _: &RequestContext,
        path: &WorkspacePath,
    ) -> Result<Option<FileEntry>, SnapshotError> {
        Ok(self.entry_of(path))
    }
    fn entries(
        &self,
        _: &RequestContext,
        _: Option<&WorkspacePath>,
        after: Option<&WorkspacePath>,
        limit: u32,
    ) -> Result<Vec<FileEntry>, SnapshotError> {
        Ok(self
            .files
            .keys()
            .filter(|p| after.is_none_or(|a| p.as_str() > a.as_str()))
            .take(limit as usize)
            .filter_map(|p| self.entry_of(p))
            .collect())
    }
    fn base(&self) -> Option<SnapshotBase> {
        None
    }
    fn differences(
        &self,
        cx: &RequestContext,
        after: Option<&WorkspacePath>,
        limit: u32,
    ) -> Result<Vec<FileChange>, SnapshotError> {
        Ok(self
            .entries(cx, None, after, limit)?
            .into_iter()
            .map(FileChange::Upsert)
            .collect())
    }
    fn read(&self, _: &RequestContext, path: &WorkspacePath) -> Result<Arc<[u8]>, SnapshotError> {
        self.files
            .get(path)
            .map(|bytes| Arc::from(bytes.as_slice()))
            .ok_or_else(|| SnapshotError::NotInRevision(path.clone()))
    }
}

fn module(name: &str, files: &[(&str, &str)]) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("crosscut-gopls-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    for (path, text) in files {
        std::fs::write(dir.join(path), text).unwrap();
    }
    dir
}

fn spec(root: &Path, workspace: u128) -> ViewSpec {
    ViewSpec {
        repository: RepositoryId(1),
        workspace: WorkspaceId(workspace),
        root: root.to_path_buf(),
        project_id: ProjectContextId(workspace),
        project: ProjectCandidate {
            source_files: None,
            key: "toy".into(),
            kind_label: "module".into(),
            display_name: "toy".into(),
            anchor: Some(WorkspacePath::new("go.mod").unwrap()),
        },
        inputs: InputFingerprint([0; 32]),
        settings: SettingValue::empty_table(),
        base: None,
    }
}

async fn ready(worker: &LspWorker, view: ViewId) -> Readiness {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let state = worker.readiness(view);
        if state == Readiness::Ready || Instant::now() > deadline {
            return state;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

const MAIN: &str = "package main\n\nfunc main() { _ = helper() }\n";

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs gopls and go on PATH"]
async fn one_gopls_daemon_resolves_the_same_call_differently_in_two_checkouts() {
    let go_mod = "module toy\n\ngo 1.22\n";
    // The call in main.go is byte-identical in both; only B defines helper in another file.
    let a = module(
        "a",
        &[
            ("go.mod", go_mod),
            ("main.go", MAIN),
            (
                "helper.go",
                "package main\n\nfunc helper() int { return 1 }\n",
            ),
        ],
    );
    let b = module(
        "b",
        &[
            ("go.mod", go_mod),
            ("main.go", MAIN),
            (
                "other.go",
                "package main\n\n// moved\nfunc helper() int { return 2 }\n",
            ),
        ],
    );
    let logs = std::env::temp_dir().join(format!("crosscut-gopls-logs-{}", std::process::id()));
    let host = Arc::new(StdHost {
        spawned: Mutex::default(),
    });
    let worker = LspWorker::new(Arc::new(Gopls), host.clone(), WorkerConfig::new(logs));
    let cx = RequestContext::interactive();
    let va = worker
        .open_view(
            &cx,
            spec(&a, 1),
            Arc::new(DiskSnapshot::new(&a, 1)),
            ViewSource::Own(Arc::new(Quiet)),
        )
        .await
        .expect("view A opens");
    let vb = worker
        .open_view(
            &cx,
            spec(&b, 2),
            Arc::new(DiskSnapshot::new(&b, 2)),
            ViewSource::Own(Arc::new(Quiet)),
        )
        .await
        .expect("view B opens");
    assert_eq!(
        host.spawned.lock().unwrap().len(),
        1,
        "one daemon serves both views"
    );
    assert_eq!(ready(&worker, va).await, Readiness::Ready);
    assert_eq!(ready(&worker, vb).await, Readiness::Ready);

    let call = SourcePosition {
        path: WorkspacePath::new("main.go").unwrap(),
        offset: MAIN.find("helper").unwrap() as u32,
    };
    let in_a = worker.definition(&cx, va, call.clone()).await.unwrap();
    let in_b = worker.definition(&cx, vb, call).await.unwrap();
    assert_eq!(in_a.coverage, Coverage::Complete, "{:?}", in_a.coverage);
    assert_eq!(in_b.coverage, Coverage::Complete, "{:?}", in_b.coverage);
    assert_eq!(
        in_a.value[0].file,
        ResolvedFile::Workspace(WorkspacePath::new("helper.go").unwrap())
    );
    assert_eq!(
        in_b.value[0].file,
        ResolvedFile::Workspace(WorkspacePath::new("other.go").unwrap())
    );
    let helper_b = "package main\n\n// moved\nfunc ".len() as u32;
    assert_eq!(in_b.value[0].range.start, helper_b);

    let report = worker
        .diagnostics(
            &cx,
            va,
            DiagnosticScope::File(WorkspacePath::new("main.go").unwrap()),
            PageRequest {
                limit: 50,
                after: None,
            },
        )
        .await
        .unwrap();
    eprintln!(
        "diagnostics: {:?} {:?}",
        report.value.diagnostics.items, report.coverage
    );

    worker.shutdown().await;
    let _ = std::fs::remove_dir_all(&a);
    let _ = std::fs::remove_dir_all(&b);
}
