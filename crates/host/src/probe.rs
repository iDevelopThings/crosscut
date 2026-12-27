//! Checkout discovery through the `git` executable.

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::time::{Duration, Instant};

use crosscut_contracts::host::{CheckoutProbe, ProbeError, ProbedCheckout};
use crosscut_contracts::resource::RequestContext;
use crosscut_contracts::scope::{
    CheckoutKind, NestedCheckout, NestedKind, RepositoryKind, RootIdentity,
};
use crosscut_contracts::source::WorkspacePath;

use crate::identity::{IdentityRead, read_identity};
use crate::process::{self, RunError};

/// Inherited variables that would redirect discovery away from the probed directory.
const REDIRECTING_GIT_VARIABLES: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
    "GIT_PREFIX",
    "GIT_CEILING_DIRECTORIES",
    "GIT_DISCOVERY_ACROSS_FILESYSTEM",
];

/// Resolves paths to checkouts with `git rev-parse` and reads root identities from the
/// filesystem.
///
/// Every returned path is canonical: real casing, aliases such as junctions and `subst`
/// drives resolved, and no `\\?\` prefix where a plain path can express it.
///
/// Each Git process runs in its own job object and is stopped, with any process it started,
/// as soon as the request is cancelled or its deadline passes. A request without a deadline
/// still gets one per Git process, [`GitCheckoutProbe::with_git_timeout`], so a Git hung on an
/// unreachable share cannot block its caller indefinitely.
#[derive(Clone, Debug)]
pub struct GitCheckoutProbe {
    git: PathBuf,
    ceilings: Vec<PathBuf>,
    git_timeout: Duration,
}

/// Far longer than discovery takes on a healthy local or network checkout, short enough that
/// a caller without a deadline learns of a hang within one tool call.
const DEFAULT_GIT_TIMEOUT: Duration = Duration::from_secs(30);

impl Default for GitCheckoutProbe {
    fn default() -> Self {
        Self::new()
    }
}

impl GitCheckoutProbe {
    /// Uses `git` from `PATH`.
    pub fn new() -> Self {
        Self {
            git: PathBuf::from("git"),
            ceilings: Vec::new(),
            git_timeout: DEFAULT_GIT_TIMEOUT,
        }
    }

    /// The longest one Git process may run, 30 seconds by default. It applies when the request
    /// has no earlier deadline; a Git stopped by it reports
    /// `Interrupted(DeadlineExceeded)`.
    pub fn with_git_timeout(mut self, timeout: Duration) -> Self {
        self.git_timeout = timeout;
        self
    }

    /// `cx` with its deadline brought forward to this process's time limit, if that is earlier.
    fn bounded(&self, cx: &RequestContext) -> RequestContext {
        let limit = Instant::now().checked_add(self.git_timeout);
        let deadline = match (cx.deadline, limit) {
            (Some(own), Some(limit)) => Some(own.min(limit)),
            (own, limit) => own.or(limit),
        };
        RequestContext {
            deadline,
            ..cx.clone()
        }
    }

    /// Uses a specific `git` executable.
    pub fn with_git_executable(mut self, git: impl Into<PathBuf>) -> Self {
        self.git = git.into();
        self
    }

    /// Discovery never moves up into these directories (`GIT_CEILING_DIRECTORIES`). Inherited
    /// ceilings are ignored, so a shared daemon resolves independently of its launch environment.
    pub fn with_ceiling_directories(mut self, ceilings: Vec<PathBuf>) -> Self {
        self.ceilings = ceilings;
        self
    }

    fn resolve(&self, cx: &RequestContext, dir: &Path) -> Result<ProbedCheckout, ProbeError> {
        let full = self.git(
            cx,
            dir,
            [
                "rev-parse",
                "--path-format=absolute",
                "--git-common-dir",
                "--git-dir",
                "--show-toplevel",
                "--show-superproject-working-tree",
            ],
        );
        let full = match full {
            Ok(output) => output,
            Err(GitFailure::Missing(reason)) => {
                return self.plain_unless_marked(dir, |marker| {
                    format!(
                        "{} appears to be inside a Git repository at {}, but `git` could not run: {reason}",
                        dir.display(),
                        marker.display()
                    )
                });
            }
            Err(GitFailure::Other(error)) => return Err(error),
        };
        if full.status.success() {
            let lines: Vec<&str> = full.stdout.lines().collect();
            let [common, git_dir, top_level, rest @ ..] = lines.as_slice() else {
                return Err(ProbeError::Git(format!(
                    "unexpected `git rev-parse` output in {}: {:?}",
                    dir.display(),
                    full.stdout
                )));
            };
            let superproject = rest.first().filter(|line| !line.is_empty());
            return self.checkout(cx, common, git_dir, top_level, superproject.copied());
        }
        // Git's wording never decides. Without a repository marker there is no repository to
        // report on, whatever Git said; this also spares a plain directory a second process.
        if self.marker(dir)?.is_none() {
            return plain(dir);
        }

        // Marked, but not a working tree: a bare repository, a Git administrative directory, or
        // a repository Git refuses to inspect, such as one with dubious ownership or a linked
        // worktree whose administrative directory is gone.
        let classify = self
            .git(
                cx,
                dir,
                [
                    "rev-parse",
                    "--path-format=absolute",
                    "--is-bare-repository",
                    "--is-inside-git-dir",
                    "--git-common-dir",
                ],
            )
            .map_err(GitFailure::into_error)?;
        let git_refused = || {
            format!(
                "`git rev-parse` failed in {}: {}",
                dir.display(),
                full.stderr.trim()
            )
        };
        if !classify.status.success() {
            return Err(ProbeError::Git(git_refused()));
        }
        let lines: Vec<&str> = classify.stdout.lines().collect();
        match lines.as_slice() {
            ["true", _, common] => Err(ProbeError::NoCheckout {
                worktrees: self.linked_worktrees(cx, Path::new(common))?,
            }),
            [_, "true", _] => match administrative_owner(dir) {
                Some(owner) => self.resolve(cx, &owner),
                None => Err(ProbeError::Git(format!(
                    "{} is inside a Git directory with no enclosing checkout",
                    dir.display()
                ))),
            },
            _ => Err(ProbeError::Git(git_refused())),
        }
    }

    fn checkout(
        &self,
        cx: &RequestContext,
        common: &str,
        git_dir: &str,
        top_level: &str,
        superproject: Option<&str>,
    ) -> Result<ProbedCheckout, ProbeError> {
        let root = canonical(Path::new(top_level))?;
        let anchor = canonical(Path::new(common))?;
        let git_dir = canonical(Path::new(git_dir))?;
        let superproject_root = superproject
            .map(|path| canonical(Path::new(path)))
            .transpose()?;
        let checkout_kind = if superproject_root.is_some() {
            CheckoutKind::Submodule
        } else if git_dir == anchor {
            CheckoutKind::Primary
        } else {
            CheckoutKind::LinkedWorktree
        };
        Ok(ProbedCheckout {
            repository_kind: RepositoryKind::Git,
            checkout_kind,
            root_identity: existing_identity(&root)?,
            repository_anchor_identity: existing_identity(&anchor)?,
            nested: self.submodules(cx, &root)?,
            root,
            repository_anchor: anchor,
            superproject_root,
        })
    }

    /// Submodule paths registered in the root's `.gitmodules`. Entries that would leave the
    /// root are skipped.
    fn submodules(
        &self,
        cx: &RequestContext,
        root: &Path,
    ) -> Result<Vec<NestedCheckout>, ProbeError> {
        if !root.join(".gitmodules").is_file() {
            return Ok(Vec::new());
        }
        let output = self
            .git(
                cx,
                root,
                [
                    "config",
                    "--file",
                    ".gitmodules",
                    "-z",
                    "--get-regexp",
                    r"^submodule\..*\.path$",
                ],
            )
            .map_err(GitFailure::into_error)?;
        if !output.status.success() {
            // Exit status 1 means no key matched, but Git also exits 1 after only warning that
            // it could not read the file. Any diagnostic at all, whatever its wording, makes
            // this a failure rather than an empty list.
            if output.status.code() == Some(1) && output.stderr.trim().is_empty() {
                return Ok(Vec::new());
            }
            return Err(ProbeError::Git(format!(
                "reading {}\\.gitmodules failed: {}",
                root.display(),
                output.stderr.trim()
            )));
        }
        let mut nested: Vec<NestedCheckout> = output
            .stdout
            .split('\0')
            .filter_map(|record| record.split_once('\n'))
            .filter_map(|(_, path)| WorkspacePath::new(path).ok())
            .map(|relative_root| NestedCheckout {
                relative_root,
                kind: NestedKind::Submodule,
            })
            .collect();
        nested.sort_by(|a, b| a.relative_root.as_str().cmp(b.relative_root.as_str()));
        nested.dedup();
        Ok(nested)
    }

    /// Working trees of a bare repository, excluding the bare entry itself.
    fn linked_worktrees(
        &self,
        cx: &RequestContext,
        common: &Path,
    ) -> Result<Vec<PathBuf>, ProbeError> {
        let output = self
            .git(cx, common, ["worktree", "list", "--porcelain", "-z"])
            .map_err(GitFailure::into_error)?;
        if !output.status.success() {
            return Err(ProbeError::Git(format!(
                "`git worktree list` failed in {}: {}",
                common.display(),
                output.stderr.trim()
            )));
        }
        let mut worktrees = Vec::new();
        for record in output.stdout.split("\0\0") {
            let mut fields = record.split('\0').filter(|field| !field.is_empty());
            let Some(path) = fields.next().and_then(|f| f.strip_prefix("worktree ")) else {
                continue;
            };
            if fields.any(|field| field == "bare") {
                continue;
            }
            let path = PathBuf::from(path.replace('/', "\\"));
            // A pruned worktree's directory may be gone; report the recorded path.
            worktrees.push(canonical(&path).unwrap_or(path));
        }
        Ok(worktrees)
    }

    /// Decides without Git's help, for when Git is missing. A repository marker is refused with
    /// `explain(marker)`, never misreported as plain.
    fn plain_unless_marked(
        &self,
        dir: &Path,
        explain: impl FnOnce(&Path) -> String,
    ) -> Result<ProbedCheckout, ProbeError> {
        match self.marker(dir)? {
            Some(marker) => Err(ProbeError::Git(explain(&marker))),
            None => plain(dir),
        }
    }

    /// The nearest of `dir` and its ancestors, stopping below the ceilings as Git's discovery
    /// does, that holds a `.git` entry of any kind (directory, file, or link, even a dangling
    /// one) or has a bare-repository layout (`HEAD` and `objects`).
    ///
    /// Costs one canonicalization per ceiling, then per directory examined one metadata call,
    /// a second when `.git` is absent, and a third only when `HEAD` exists: two per ancestor in
    /// practice, so about twice the path depth for a plain directory. An entry that cannot be
    /// examined is an error, not an absence.
    fn marker(&self, dir: &Path) -> Result<Option<PathBuf>, ProbeError> {
        let ceilings: Vec<PathBuf> = self
            .ceilings
            .iter()
            .filter_map(|c| canonical(c).ok())
            .collect();
        for ancestor in dir.ancestors() {
            if ancestor != dir && ceilings.iter().any(|c| same_path(c, ancestor)) {
                break;
            }
            let marked = entry_exists(&ancestor.join(".git"))?
                || (entry_exists(&ancestor.join("HEAD"))?
                    && entry_exists(&ancestor.join("objects"))?);
            if marked {
                return Ok(Some(ancestor.to_path_buf()));
            }
        }
        Ok(None)
    }

    /// Runs one Git command. It is stopped early if the request is cancelled, or when the
    /// request's deadline or this probe's per-process time limit passes.
    fn git<const N: usize>(
        &self,
        cx: &RequestContext,
        dir: &Path,
        args: [&str; N],
    ) -> Result<GitOutput, GitFailure> {
        let mut command = Command::new(&self.git);
        command
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("LC_ALL", "C")
            .env("LANGUAGE", "C")
            .env("GIT_OPTIONAL_LOCKS", "0");
        for name in REDIRECTING_GIT_VARIABLES {
            command.env_remove(name);
        }
        if !self.ceilings.is_empty() {
            let joined = std::env::join_paths(&self.ceilings)
                .map_err(|e| GitFailure::Other(ProbeError::Io(e.to_string())))?;
            command.env("GIT_CEILING_DIRECTORIES", joined);
        }
        let output =
            process::run(&self.bounded(cx), &mut command).map_err(|error| match error {
                RunError::Spawn(error) if error.kind() == io::ErrorKind::NotFound => {
                    GitFailure::Missing(format!("{}: {error}", self.git.display()))
                }
                RunError::Spawn(error) => GitFailure::Other(ProbeError::Git(format!(
                    "starting {} failed: {error}",
                    self.git.display()
                ))),
                RunError::Io(error) => GitFailure::Other(ProbeError::Io(format!(
                    "running {}: {error}",
                    self.git.display()
                ))),
                RunError::Interrupted(why) => GitFailure::Other(ProbeError::Interrupted(why)),
            })?;
        // Paths are parsed from stdout, where a replacement character would name another
        // directory. Stderr is only shown to people.
        let stdout = String::from_utf8(output.stdout).map_err(|_| {
            GitFailure::Other(ProbeError::Git(format!(
                "`git {}` in {} printed output that is not UTF-8",
                args.join(" "),
                dir.display()
            )))
        })?;
        Ok(GitOutput {
            status: output.status,
            stdout,
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}

impl CheckoutProbe for GitCheckoutProbe {
    fn probe(&self, cx: &RequestContext, path: &Path) -> Result<ProbedCheckout, ProbeError> {
        if !path.is_absolute() {
            return Err(ProbeError::NotAbsolute);
        }
        let metadata = fs::metadata(path).map_err(|error| io_error(path, &error))?;
        if !metadata.is_dir() {
            return Err(ProbeError::NotADirectory);
        }
        let dir = canonical(path)?;
        self.resolve(cx, &dir)
    }

    fn probe_alone(&self, path: &Path) -> Result<ProbedCheckout, ProbeError> {
        if !path.is_absolute() {
            return Err(ProbeError::NotAbsolute);
        }
        plain(&canonical(path)?)
    }

    /// The nearest marker [`GitCheckoutProbe::probe`] would find, then the Git directory it
    /// names: `.git` itself, the directory a `.git` file points to (a linked worktree's or a
    /// submodule's), or a bare layout's own directory; then that directory's `commondir`, if
    /// it has one. Costs the marker search, at most two small reads and one identity query.
    fn anchor(&self, path: &Path) -> Result<Option<RootIdentity>, ProbeError> {
        if !path.is_absolute() {
            return Err(ProbeError::NotAbsolute);
        }
        let dir = canonical(path)?;
        let Some(marked) = self.marker(&dir)? else {
            return self.identity(&dir);
        };
        let dot_git = marked.join(".git");
        let git_dir = match fs::metadata(&dot_git) {
            Ok(metadata) if metadata.is_file() => {
                let Some(named) = fs::read_to_string(&dot_git)
                    .ok()
                    .and_then(|text| Some(text.strip_prefix("gitdir:")?.trim().to_owned()))
                else {
                    return Ok(None);
                };
                marked.join(named)
            }
            Ok(_) => dot_git,
            Err(_) => marked,
        };
        let common = match fs::read_to_string(git_dir.join("commondir")) {
            Ok(relative) => git_dir.join(relative.trim()),
            Err(_) => git_dir,
        };
        match self.identity(&common) {
            Ok(identity) => Ok(identity),
            Err(ProbeError::NotADirectory) => Ok(None),
            Err(other) => Err(other),
        }
    }

    fn identity(&self, directory: &Path) -> Result<Option<RootIdentity>, ProbeError> {
        if !directory.is_absolute() {
            return Err(ProbeError::NotAbsolute);
        }
        match read_identity(directory).map_err(|error| io_error(directory, &error))? {
            IdentityRead::Directory(identity) => Ok(Some(identity)),
            IdentityRead::Missing => Ok(None),
            IdentityRead::NotADirectory => Err(ProbeError::NotADirectory),
        }
    }
}

struct GitOutput {
    status: ExitStatus,
    stdout: String,
    stderr: String,
}

enum GitFailure {
    /// The executable could not be found.
    Missing(String),
    Other(ProbeError),
}

impl GitFailure {
    fn into_error(self) -> ProbeError {
        match self {
            Self::Missing(reason) => ProbeError::Git(format!("git executable not found: {reason}")),
            Self::Other(error) => error,
        }
    }
}

fn plain(dir: &Path) -> Result<ProbedCheckout, ProbeError> {
    let identity = existing_identity(dir)?;
    Ok(ProbedCheckout {
        repository_kind: RepositoryKind::Plain,
        checkout_kind: CheckoutKind::Plain,
        root: dir.to_path_buf(),
        root_identity: identity,
        repository_anchor: dir.to_path_buf(),
        repository_anchor_identity: identity,
        superproject_root: None,
        nested: Vec::new(),
    })
}

/// Whether anything, even a dangling link, exists at `path`, without following links.
fn entry_exists(path: &Path) -> Result<bool, ProbeError> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(io_error(path, &error)),
    }
}

/// The working tree that physically contains a path inside its `.git` directory.
fn administrative_owner(dir: &Path) -> Option<PathBuf> {
    dir.ancestors()
        .find(|a| {
            a.file_name()
                .is_some_and(|n| n.eq_ignore_ascii_case(OsStr::new(".git")))
        })
        .and_then(Path::parent)
        .map(Path::to_path_buf)
}

fn existing_identity(dir: &Path) -> Result<RootIdentity, ProbeError> {
    match read_identity(dir).map_err(|error| io_error(dir, &error))? {
        IdentityRead::Directory(identity) => Ok(identity),
        IdentityRead::Missing => Err(ProbeError::NotFound),
        IdentityRead::NotADirectory => Err(ProbeError::NotADirectory),
    }
}

/// Real casing, aliases resolved, and no verbatim prefix where a plain path suffices.
fn canonical(path: &Path) -> Result<PathBuf, ProbeError> {
    dunce::canonicalize(path).map_err(|error| io_error(path, &error))
}

fn same_path(a: &Path, b: &Path) -> bool {
    a.as_os_str().eq_ignore_ascii_case(b.as_os_str())
}

fn io_error(path: &Path, error: &io::Error) -> ProbeError {
    if error.kind() == io::ErrorKind::NotFound {
        ProbeError::NotFound
    } else {
        ProbeError::Io(format!("{}: {error}", path.display()))
    }
}
