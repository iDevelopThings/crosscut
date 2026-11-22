//! Disposable directories and real Git repositories for the real-Git fixtures.
//!
//! Shared by `crates/host/tests/checkout_probe.rs` and `apps/daemon/tests/workspace_registry.rs`
//! through `#[path = "<relative path to this file>"] mod git_scratch;`. Every item is used by
//! each includer, so none carries dead code. Includer-specific helpers go in an `impl Scratch`
//! block in the includer.
//!
//! A scenario whose outcome can depend on the filesystem runs once per scratch root
//! (`for_each_root`); one that cannot runs under the first (`on_one_root`).
//! `CROSSCUT_TEST_ROOTS` lists the roots as semicolon-separated absolute directories; the
//! default is the system temp directory.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

fn scratch_roots() -> Vec<PathBuf> {
    let roots: Vec<PathBuf> = match env::var("CROSSCUT_TEST_ROOTS") {
        Ok(value) if !value.trim().is_empty() => value
            .split(';')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .map(PathBuf::from)
            .collect(),
        _ => vec![env::temp_dir()],
    };
    for root in &roots {
        assert!(
            root.is_absolute(),
            "scratch root {} is not absolute",
            root.display()
        );
        fs::create_dir_all(root).expect("create scratch root");
    }
    roots
}

/// A uniquely named, canonical directory removed on drop, including after a failed assertion.
pub struct Scratch {
    pub path: PathBuf,
}

impl Scratch {
    pub fn new(root: &Path, scenario: &str) -> Self {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        let name = format!(
            "cc-{scenario}-{}-{}-{nanos:x}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        let path = root.join(name);
        fs::create_dir_all(&path).expect("create scratch directory");
        let path = dunce::canonicalize(&path).expect("canonical scratch directory");
        Self { path }
    }

    pub fn join(&self, relative: &str) -> PathBuf {
        self.path.join(relative)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        // The standard library removes Git's read-only object files too; observed on NTFS and
        // on a ReFS Dev Drive.
        if let Err(error) = fs::remove_dir_all(&self.path) {
            eprintln!("could not remove {}: {error}", self.path.display());
        }
    }
}

/// Runs `run` once in a fresh scratch directory under each scratch root.
pub fn for_each_root(scenario: &str, run: impl Fn(&Scratch)) {
    for root in scratch_roots() {
        eprintln!("{scenario}: scratch root {}", root.display());
        let scratch = Scratch::new(&root, scenario);
        run(&scratch);
    }
}

/// Runs `run` once, under the first scratch root, for a scenario whose outcome does not depend
/// on the filesystem: what a graph or language server answers, not how a checkout is walked,
/// watched or identified.
#[allow(dead_code)] // Only the daemon's graph and language-server tests run on one root.
pub fn on_one_root(scenario: &str, run: impl FnOnce(&Scratch)) {
    let root = scratch_roots().swap_remove(0);
    eprintln!("{scenario}: scratch root {}", root.display());
    run(&Scratch::new(&root, scenario));
}

/// Runs the real `git` with a fixed identity and configuration, independent of the caller's
/// environment. Panics with Git's message if it fails.
pub fn git(dir: &Path, args: &[&str]) -> String {
    let mut command = Command::new("git");
    command.arg("-C").arg(dir);
    for setting in [
        "user.name=Crosscut test",
        "user.email=test@localhost",
        "commit.gpgSign=false",
        "init.defaultBranch=main",
        "protocol.file.allow=always",
        "core.autocrlf=false",
    ] {
        command.args(["-c", setting]);
    }
    for name in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_CEILING_DIRECTORIES",
    ] {
        command.env_remove(name);
    }
    let output = command.args(args).output().expect("run git");
    assert!(
        output.status.success(),
        "git {args:?} in {} failed: {}",
        dir.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// The forward-slash spelling Git accepts in arguments.
pub fn git_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// A primary checkout with one commit of `README.txt` and `src/lib.txt`.
pub fn init_repository(path: &Path) -> PathBuf {
    fs::create_dir_all(path.join("src")).expect("create repository directory");
    git(path, &["init", "-q"]);
    fs::write(path.join("README.txt"), "fixture\n").expect("write file");
    fs::write(path.join("src").join("lib.txt"), "lib\n").expect("write file");
    git(path, &["add", "README.txt", "src/lib.txt"]);
    git(path, &["commit", "-q", "-m", "initial"]);
    path.to_path_buf()
}

/// A linked worktree of `repository` on a new branch.
pub fn add_worktree(repository: &Path, path: &Path, branch: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create worktree parent");
    }
    git(
        repository,
        &["worktree", "add", "-q", "-b", branch, &git_path(path)],
    );
}

/// `super/libs/lib` is a submodule cloned from `library`. Returns the superproject and the
/// submodule checkout.
pub fn superproject_with_submodule(scratch: &Scratch) -> (PathBuf, PathBuf) {
    let library = init_repository(&scratch.join("library"));
    let superproject = init_repository(&scratch.join("super"));
    git(
        &superproject,
        &["submodule", "add", "-q", &git_path(&library), "libs/lib"],
    );
    git(&superproject, &["commit", "-q", "-m", "add submodule"]);
    let submodule = superproject.join("libs").join("lib");
    (superproject, submodule)
}
