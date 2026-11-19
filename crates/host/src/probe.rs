//! Checkout discovery through the `git` executable.

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crosscut_contracts::host::{CheckoutProbe, ProbeError, ProbedCheckout};
use crosscut_contracts::scope::{
    CheckoutKind, NestedCheckout, NestedKind, RepositoryKind, RootIdentity,
};
use crosscut_contracts::source::WorkspacePath;

use crate::identity::{IdentityRead, read_identity};

/// Keeps a console window from flashing when the daemon runs without one.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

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
#[derive(Clone, Debug)]
pub struct GitCheckoutProbe {
    git: PathBuf,
    ceilings: Vec<PathBuf>,
}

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

    fn resolve(&self, dir: &Path) -> Result<ProbedCheckout, ProbeError> {
        let full = self.git(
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
            Err(GitFailure::Missing(reason)) => return self.resolve_without_git(dir, &reason),
            Err(GitFailure::Other(error)) => return Err(error),
        };
        if full.success {
            let lines: Vec<&str> = full.stdout.lines().collect();
            let [common, git_dir, top_level, rest @ ..] = lines.as_slice() else {
                return Err(ProbeError::Git(format!(
                    "unexpected `git rev-parse` output in {}: {:?}",
                    dir.display(),
                    full.stdout
                )));
            };
            let superproject = rest.first().filter(|line| !line.is_empty());
            return self.checkout(common, git_dir, top_level, superproject.copied());
        }
        if full.stderr.contains("not a git repository") {
            return plain(dir);
        }

        // Not a working tree: a bare repository or a Git administrative directory.
        let classify = self
            .git(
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
        let lines: Vec<&str> = classify.stdout.lines().collect();
        match (classify.success, lines.as_slice()) {
            (true, ["true", _, common]) => Err(ProbeError::NoCheckout {
                worktrees: self.linked_worktrees(Path::new(common))?,
            }),
            (true, [_, "true", _]) => match administrative_owner(dir) {
                Some(owner) => self.resolve(&owner),
                None => Err(ProbeError::Git(format!(
                    "{} is inside a Git directory with no enclosing checkout",
                    dir.display()
                ))),
            },
            _ => Err(ProbeError::Git(format!(
                "`git rev-parse` failed in {}: {}",
                dir.display(),
                full.stderr.trim()
            ))),
        }
    }

    fn checkout(
        &self,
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
            nested: self.submodules(&root)?,
            root,
            repository_anchor: anchor,
            superproject_root,
        })
    }

    /// Submodule paths registered in the root's `.gitmodules`. Entries that would leave the
    /// root are skipped.
    fn submodules(&self, root: &Path) -> Result<Vec<NestedCheckout>, ProbeError> {
        if !root.join(".gitmodules").is_file() {
            return Ok(Vec::new());
        }
        let output = self
            .git(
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
        if !output.success {
            // Exit status 1 with no output means no submodule declares a path.
            if output.stderr.trim().is_empty() {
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
    fn linked_worktrees(&self, common: &Path) -> Result<Vec<PathBuf>, ProbeError> {
        let output = self
            .git(common, ["worktree", "list", "--porcelain", "-z"])
            .map_err(GitFailure::into_error)?;
        if !output.success {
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

    /// Without `git`, a plain tree can still be recognised. Anything that looks like Git is
    /// refused rather than misreported as plain.
    fn resolve_without_git(&self, dir: &Path, reason: &str) -> Result<ProbedCheckout, ProbeError> {
        let ceilings: Vec<PathBuf> = self
            .ceilings
            .iter()
            .filter_map(|c| canonical(c).ok())
            .collect();
        for ancestor in dir.ancestors() {
            if ancestor != dir && ceilings.iter().any(|c| same_path(c, ancestor)) {
                break;
            }
            let looks_bare = ancestor.join("HEAD").is_file() && ancestor.join("objects").is_dir();
            if ancestor.join(".git").exists() || looks_bare {
                return Err(ProbeError::Git(format!(
                    "{} appears to be inside a Git repository at {}, but `git` could not run: {reason}",
                    dir.display(),
                    ancestor.display()
                )));
            }
        }
        plain(dir)
    }

    fn git<const N: usize>(&self, dir: &Path, args: [&str; N]) -> Result<GitOutput, GitFailure> {
        let mut command = Command::new(&self.git);
        command
            .arg("-C")
            .arg(dir)
            .args(args)
            .stdin(Stdio::null())
            .env("LC_ALL", "C")
            .env("LANGUAGE", "C")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .creation_flags(CREATE_NO_WINDOW);
        for name in REDIRECTING_GIT_VARIABLES {
            command.env_remove(name);
        }
        if !self.ceilings.is_empty() {
            let joined = std::env::join_paths(&self.ceilings)
                .map_err(|e| GitFailure::Other(ProbeError::Io(e.to_string())))?;
            command.env("GIT_CEILING_DIRECTORIES", joined);
        }
        let output = command.output().map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                GitFailure::Missing(format!("{}: {error}", self.git.display()))
            } else {
                GitFailure::Other(ProbeError::Git(format!(
                    "starting {} failed: {error}",
                    self.git.display()
                )))
            }
        })?;
        Ok(GitOutput {
            success: output.status.success(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}

impl CheckoutProbe for GitCheckoutProbe {
    fn probe(&self, path: &Path) -> Result<ProbedCheckout, ProbeError> {
        if !path.is_absolute() {
            return Err(ProbeError::NotAbsolute);
        }
        let metadata = fs::metadata(path).map_err(|error| io_error(path, &error))?;
        if !metadata.is_dir() {
            return Err(ProbeError::NotADirectory);
        }
        let dir = canonical(path)?;
        self.resolve(&dir)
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
    success: bool,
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
