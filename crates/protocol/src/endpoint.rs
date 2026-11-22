//! Where a daemon keeps its state and which pipe it listens on.
//!
//! One daemon serves one state directory. The default is `%LOCALAPPDATA%\crosscut`, which is
//! per user. `CROSSCUT_HOME` selects another, which is how tests run a disposable daemon
//! (ADR 0002, section 2). The pipe name is derived from the state directory alone, so every
//! client and the daemon that agree on the directory agree on the pipe.

use std::env;
use std::path::{Path, PathBuf};

/// Selects a state directory other than the default, and with it a different pipe.
pub const HOME_ENV: &str = "CROSSCUT_HOME";

/// The state directory for this process's environment.
pub fn state_dir() -> Result<PathBuf, String> {
    state_dir_from(env::var_os(HOME_ENV), env::var_os("LOCALAPPDATA"))
}

/// The state directory for the given `CROSSCUT_HOME` and `LOCALAPPDATA` values. Other clients
/// must resolve the same directory (`contract/state_dirs.json`), or they would start a second
/// daemon on the same database.
pub fn state_dir_from(
    home: Option<std::ffi::OsString>,
    local: Option<std::ffi::OsString>,
) -> Result<PathBuf, String> {
    if let Some(home) = home.filter(|value| !value.is_empty()) {
        let home = PathBuf::from(home);
        if !home.is_absolute() {
            return Err(format!(
                "{HOME_ENV} must be an absolute path, not {}",
                home.display()
            ));
        }
        return Ok(home);
    }
    let local = local
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("LOCALAPPDATA is not set; set {HOME_ENV} instead"))?;
    Ok(PathBuf::from(local).join("crosscut"))
}

/// The daemon's log in `state_dir`: `crosscut daemon start` sends the daemon's output there,
/// and `daemon.log` reads it back.
pub fn log_path(state_dir: &Path) -> PathBuf {
    state_dir.join("daemon.log")
}

/// The pipe of the daemon whose state lives in `state_dir`.
///
/// Windows compares paths without regard to case or separator style, so neither changes the
/// name. The name is a hash because the pipe namespace is machine-wide and a path is not a
/// valid pipe name; the per-user default directory keeps two users' daemons apart.
pub fn pipe_name(state_dir: &Path) -> String {
    let text = state_dir
        .to_string_lossy()
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_lowercase();
    // FNV-1a: stable across builds and platforms, unlike the standard library's hasher.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!(r"\\.\pipe\crosscut-{hash:016x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pipe_name_ignores_case_separators_and_a_trailing_separator_only() {
        let base = pipe_name(Path::new(r"C:\Users\Toy\AppData\Local\crosscut"));
        assert_eq!(
            base,
            pipe_name(Path::new("c:/users/toy/appdata/local/CROSSCUT/"))
        );
        assert_ne!(
            base,
            pipe_name(Path::new(r"C:\Users\Other\AppData\Local\crosscut"))
        );
        assert!(base.starts_with(r"\\.\pipe\crosscut-"), "{base}");
        assert_eq!(base.len(), r"\\.\pipe\crosscut-".len() + 16);
    }
}
