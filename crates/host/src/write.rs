//! Writes for the edit service (ADR 0007 §1, §4): a staged file flushed to disk, then moved
//! over its target in one rename.

use std::io::Write;
use std::path::Path;

use crosscut_contracts::edit::SourceWriter;
use crosscut_contracts::error::DomainError;

/// [`SourceWriter`] over `std::fs`. `std::fs::rename` replaces an existing target in one
/// step on Windows (`MoveFileExW` with `MOVEFILE_REPLACE_EXISTING`, or a POSIX-semantics
/// rename where the volume offers one), so a reader sees the old bytes or the new.
#[derive(Clone, Copy, Debug, Default)]
pub struct FileWriter;

fn refused(what: &str, path: &Path, error: std::io::Error) -> DomainError {
    DomainError::Io(format!("cannot {what} {}: {error}", path.display()))
}

impl SourceWriter for FileWriter {
    fn stage(&self, path: &Path, bytes: &[u8]) -> Result<(), DomainError> {
        let mut file = std::fs::File::create(path).map_err(|e| refused("create", path, e))?;
        file.write_all(bytes)
            .map_err(|e| refused("write", path, e))?;
        file.sync_all().map_err(|e| refused("flush", path, e))
    }

    fn replace(&self, staged: &Path, target: &Path) -> Result<(), DomainError> {
        std::fs::rename(staged, target).map_err(|e| refused("replace", target, e))
    }

    fn discard(&self, path: &Path) -> Result<(), DomainError> {
        match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(refused("delete", path, error)),
        }
    }
}
