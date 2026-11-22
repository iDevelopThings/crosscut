//! `daemon.log`: the last lines of the daemon's log, read backwards from its end so a long
//! log costs only what is returned.

use std::fs::File;
use std::io;
use std::path::Path;

use crosscut_contracts::error::DomainError;
use crosscut_protocol::{DaemonLog, LOG_LINES_LIMIT};
use rev_lines::RevLines;

/// Lines returned when the request names none.
pub const DEFAULT_LINES: u32 = 100;

/// The last `lines` lines of `path`, at most [`LOG_LINES_LIMIT`], oldest first. A missing
/// file is an empty log that does not exist; the daemon's output goes there only when
/// `crosscut daemon start` started it.
pub fn tail(path: &Path, lines: u32) -> Result<DaemonLog, DomainError> {
    let wanted = lines.min(LOG_LINES_LIMIT) as usize;
    let shown = path.display().to_string();
    let file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(DaemonLog {
                path: shown,
                exists: false,
                size_bytes: 0,
                lines: Vec::new(),
                truncated: false,
            });
        }
        Err(e) => return Err(DomainError::Io(format!("cannot open {shown}: {e}"))),
    };
    let size_bytes = file
        .metadata()
        .map_err(|e| DomainError::Io(format!("cannot read {shown}: {e}")))?
        .len();
    let mut found = Vec::with_capacity(wanted);
    let mut reversed = RevLines::new(file);
    let mut truncated = false;
    for line in reversed.by_ref() {
        // A line that is not UTF-8 ends the read, as the crate does; what came after it
        // is still returned.
        let Ok(line) = line else {
            truncated = true;
            break;
        };
        if found.len() == wanted {
            truncated = true;
            break;
        }
        found.push(line.trim_end_matches('\r').to_owned());
    }
    found.reverse();
    Ok(DaemonLog {
        path: shown,
        exists: true,
        size_bytes,
        lines: found,
        truncated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tail_is_the_last_lines_oldest_first_and_says_when_more_came_before() {
        let dir = std::env::temp_dir().join(format!("crosscut-log-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("daemon.log");
        std::fs::write(&path, "one\r\ntwo\nthree\n").unwrap();
        let log = tail(&path, 2).unwrap();
        assert_eq!(log.lines, ["two", "three"]);
        assert!(log.truncated && log.exists);
        assert_eq!(log.size_bytes, 15);
        let all = tail(&path, 10).unwrap();
        assert_eq!(all.lines, ["one", "two", "three"]);
        assert!(!all.truncated);
        let missing = tail(&dir.join("none.log"), 10).unwrap();
        assert!(!missing.exists && missing.lines.is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
