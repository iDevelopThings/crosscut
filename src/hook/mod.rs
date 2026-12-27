//! `crosscut hook`: a `PreToolUse` hook for Claude Code and Codex that steers an agent from
//! whole-file reads and text searches to Crosscut (ADR 0008).
//!
//! - **Read gate:** a whole read of a long code file the checkout has not changed, or a
//!   range taking most of it, is denied with the file's outline.
//! - **Symbol gate:** a search of a directory for a name Crosscut has a definition of is
//!   denied with those definitions.
//!
//! It reads one call from stdin and prints a denial or nothing. Every failure, and a daemon
//! that is not running or slow, prints nothing, so the call goes through.

mod command;

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use crosscut_protocol::rpc::JSONRPC;
use crosscut_protocol::{
    FileOutlineResponse, METHOD_FILE_OUTLINE, METHOD_OPEN, METHOD_SEARCH_SYMBOLS, Mode,
    SearchSymbolsResponse, WireSymbol, endpoint,
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

use crate::connect::{self, Connection, Reach};
use command::Shell;

/// How long a call waits for the gates before it goes through ungated.
const DEADLINE: Duration = Duration::from_secs(8);
/// A whole read of a code file from this many lines is gated.
const GATE_LINES: usize = 150;
/// Lines a read with no limit takes.
const READ_LINES: usize = 2000;
/// An outline's definitions shown, at most.
const OUTLINE_SHOWN: usize = 80;
/// Definitions shown for each name searched for.
const DEFINITIONS_SHOWN: usize = 6;
/// Names looked up for one search, longest first.
const NAMES_LOOKED_UP: usize = 3;

/// The agent whose call it is. Both send and read the same JSON.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Host {
    Claude,
    /// Reads files with its shell alone, which it names `Bash` whatever runs the command: on
    /// Windows, PowerShell.
    Codex,
}

/// Reads the call from stdin and answers it. Never fails: the call must not depend on this.
pub async fn run(host: Host) {
    let mut input = String::new();
    if std::io::stdin().read_to_string(&mut input).is_err() {
        return;
    }
    let Ok(call) = serde_json::from_str::<Value>(&input) else {
        return;
    };
    if let Ok(Some(reason)) = tokio::time::timeout(DEADLINE, decide(host, &call)).await {
        println!(
            "{}",
            json!({"hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "permissionDecision": "deny",
                "permissionDecisionReason": reason,
            }})
        );
    }
}

/// Why the call is denied, or `None` to let it through.
async fn decide(host: Host, call: &Value) -> Option<String> {
    let cwd = PathBuf::from(call["cwd"].as_str()?);
    let input = &call["tool_input"];
    match call["tool_name"].as_str()? {
        "Read" => read_gate(&cwd, input).await,
        "Grep" => {
            // `type` is ripgrep's name for a kind of file, not an extension: it is not read.
            let filters = input["glob"]
                .as_str()
                .map(str::to_owned)
                .into_iter()
                .collect();
            let search = command::Search {
                moves: Vec::new(),
                pattern: input["pattern"].as_str()?.to_owned(),
                targets: input["path"]
                    .as_str()
                    .map(str::to_owned)
                    .into_iter()
                    .collect(),
                filters,
            };
            symbol_gate(&cwd, &[search]).await
        }
        tool @ ("Bash" | "PowerShell") => {
            let shell = if tool == "Bash" && host == Host::Claude {
                Shell::Bash
            } else {
                Shell::PowerShell
            };
            let line = command::Line::parse(shell, input["command"].as_str()?)?;
            match print_gate(host, &cwd, &line.printed_files()).await {
                Some(denial) => Some(denial),
                None => symbol_gate(&cwd, &line.searches()).await,
            }
        }
        _ => None,
    }
}

async fn read_gate(cwd: &Path, input: &Value) -> Option<String> {
    let path = resolve(cwd, input["file_path"].as_str()?);
    let lines = line_count(&path)?;
    let shown = whole_read(input["offset"].as_u64(), input["limit"].as_u64(), lines)?;
    let outline = gated_outline(&path, lines).await?;
    let range = if shown < lines {
        format!(", and this range reads {shown} of them")
    } else {
        String::new()
    };
    Some(format!(
        "[read gate] {file} has {lines} lines{range}. Read only the parts you need, with \
         offset and limit. Its outline, from crosscut:\n{body}\ncrosscut's \
         graph_symbol_source reads one definition by its qualified name (workspace_id \
         {id}). Need all of it? Read it with offset 1 and limit {lines}.",
        file = outline.file,
        body = outline.body,
        id = outline.workspace_id,
    ))
}

/// The directory a command is in after changing to `moves`.
fn after(cwd: &Path, moves: &[String]) -> PathBuf {
    moves
        .iter()
        .fold(cwd.to_owned(), |directory, to| resolve(&directory, to))
}

async fn print_gate(host: Host, cwd: &Path, files: &[command::Printed]) -> Option<String> {
    let mut outlines = Vec::new();
    for printed in files {
        let path = resolve(&after(cwd, &printed.moves), &printed.file);
        let Some(lines) = line_count(&path) else {
            continue;
        };
        if let Some(outline) = gated_outline(&path, lines).await {
            outlines.push(format!(
                "{} ({lines} lines, workspace_id {}):\n{}",
                outline.file, outline.workspace_id, outline.body
            ));
        }
    }
    let (part, whole) = match host {
        Host::Claude => (
            "the Read tool with offset and limit",
            "Read it with offset 1 and limit its length",
        ),
        Host::Codex => (
            "Get-Content <file> | Select-Object -Skip <lines> -First <lines>",
            "Get-Content <file> -TotalCount <its length>",
        ),
    };
    (!outlines.is_empty()).then(|| {
        format!(
            "[read gate] This prints whole code files into your context. Read only the parts \
             you need: {part}, or crosscut's graph_symbol_source for one definition. Their \
             outlines, from crosscut:\n{}\nNeed a whole file? {whole}. Run the rest of the \
             command without them.",
            outlines.join("\n")
        )
    })
}

/// How many lines a Read takes when it takes the file whole or four fifths of it. Offset 1
/// with the file's length as the limit reads it whole on purpose and is not counted.
fn whole_read(offset: Option<u64>, limit: Option<u64>, lines: usize) -> Option<usize> {
    let count = |n: u64| usize::try_from(n).unwrap_or(usize::MAX);
    if offset.is_none() && limit.is_none() {
        return Some(lines);
    }
    if offset.is_none_or(|from| from <= 1) && limit.map(count) == Some(lines) {
        return None;
    }
    let from = offset.map_or(1, count).max(1);
    let to = from
        .saturating_add(limit.map_or(READ_LINES, count))
        .saturating_sub(1)
        .min(lines);
    let shown = (to + 1).saturating_sub(from);
    (shown.saturating_mul(5) >= lines.saturating_mul(4)).then_some(shown)
}

struct Outline {
    file: String,
    workspace_id: String,
    body: String,
}

/// The outline a gated read is answered with: of a long file in a Git checkout, unchanged
/// there, whose complete outline has at least three types or callables.
async fn gated_outline(path: &Path, lines: usize) -> Option<Outline> {
    if lines < GATE_LINES || !in_git_checkout(path) || changed(path) {
        return None;
    }
    let mut crosscut = Crosscut::open(path.parent()?).await?;
    let file = crosscut.relative(path)?;
    let outline: FileOutlineResponse = crosscut
        .ask(METHOD_FILE_OUTLINE, json!({"path": file, "limit": 1024}))
        .await?;
    if !outline.coverage.complete {
        return None;
    }
    let (shown, fields): (Vec<&WireSymbol>, Vec<&WireSymbol>) = outline
        .symbols
        .iter()
        // A namespace spans the file, so it says nothing about where to read.
        .filter(|symbol| !matches!(symbol.kind.0.as_str(), "namespace" | "module"))
        .partition(|symbol| {
            !matches!(
                symbol.kind.0.as_str(),
                "field" | "property" | "variable" | "constant"
            )
        });
    // Headings and other prose outlines are not code.
    let code = shown.iter().filter(|symbol| {
        matches!(
            symbol.kind.0.as_str(),
            "type" | "interface" | "function" | "method"
        )
    });
    if code.count() < 3 {
        return None;
    }
    let mut body: Vec<String> = shown
        .iter()
        .take(OUTLINE_SHOWN)
        .map(|s| format!("  {} {} {}", span(s), s.kind.0, s.qualified_name))
        .collect();
    // The agent must not take a cut list for the whole file.
    let left = shown.len().saturating_sub(OUTLINE_SHOWN);
    if left > 0 || outline.next_cursor.is_some() {
        let more = outline.next_cursor.as_ref().map_or("", |_| " or more");
        body.push(format!(
            "  ({left}{more} further definitions not listed; graph_file_outline has them all)"
        ));
    }
    if !fields.is_empty() {
        body.push(format!(
            "  ({} fields and properties not listed)",
            fields.len()
        ));
    }
    Some(Outline {
        file,
        workspace_id: crosscut.workspace_id,
        body: body.join("\n"),
    })
}

fn span(symbol: &WireSymbol) -> String {
    if symbol.body_lines.last > symbol.line {
        format!("{}-{}", symbol.line, symbol.body_lines.last)
    } else {
        symbol.line.to_string()
    }
}

async fn symbol_gate(cwd: &Path, searches: &[command::Search]) -> Option<String> {
    let mut found = Vec::new();
    let mut names = Vec::new();
    for search in searches {
        let mut wanted = names_in(&search.pattern);
        wanted.truncate(NAMES_LOOKED_UP);
        if wanted.is_empty() {
            continue;
        }
        let cwd = after(cwd, &search.moves);
        // A search of named files is a read of them; only a directory's is gated.
        let directories: Vec<PathBuf> = if search.targets.is_empty() {
            vec![cwd.clone()]
        } else {
            search
                .targets
                .iter()
                .map(|target| resolve(&cwd, target))
                .filter(|path| path.is_dir())
                .collect()
        };
        for directory in directories {
            if !in_git_checkout(&directory) {
                continue;
            }
            let Some(mut crosscut) = Crosscut::open(&directory).await else {
                continue;
            };
            let under = crosscut.relative(&directory).filter(|dir| !dir.is_empty());
            for name in &wanted {
                if names.contains(name) {
                    continue;
                }
                let Some(page) = crosscut
                    .ask::<SearchSymbolsResponse>(
                        METHOD_SEARCH_SYMBOLS,
                        // Filtered by the daemon, so headings cannot fill the page.
                        json!({"name": name, "under": under, "kinds": CODE_KINDS,
                               "limit": DEFINITIONS_SHOWN}),
                    )
                    .await
                else {
                    continue;
                };
                // A filter for kinds of file that define none of these searches other text.
                if page.symbols.is_empty()
                    || !filtered_to(&search.filters, page.symbols.iter().map(|s| &*s.path))
                {
                    continue;
                }
                names.push(name.clone());
                found.push(format!(
                    "{name}, beneath {} (workspace_id {}):",
                    crosscut
                        .root
                        .display()
                        .to_string()
                        .trim_start_matches(r"\\?\"),
                    crosscut.workspace_id
                ));
                found.extend(page.symbols.iter().map(|s| {
                    format!("  {}:{} {} {}", s.path, span(s), s.kind.0, s.qualified_name)
                }));
            }
        }
    }
    (!found.is_empty()).then(|| {
        format!(
            "[symbol gate] A text search for {} misses callers, overrides and dispatch, and \
             its hits stay in your context. What crosscut has for it instead:\n{}\nIts users: \
             crosscut's semantic_references at a definition's file and line, or \
             graph_neighbors (incoming); its code: graph_symbol_source. Run the rest of a command without the search. Searching text \
             that isn't a symbol (a string, a log line)? Run it in the shell and end the \
             command with # not-symbol.",
            names.join(", "),
            found.join("\n")
        )
    })
}

/// The kinds that are definitions of code: not headings, namespaces or a language's others.
const CODE_KINDS: &[&str] = &[
    "type",
    "interface",
    "function",
    "method",
    "field",
    "property",
    "variable",
    "constant",
];

/// Whether the search's file filters leave in some file of `defined`. No filter, or one that names no
/// extension, leaves in all.
fn filtered_to<'a>(filters: &[String], defined: impl Iterator<Item = &'a str> + Clone) -> bool {
    let wanted: Vec<&str> = filters
        .iter()
        .filter(|filter| !filter.starts_with('!'))
        .flat_map(|filter| {
            // `*.x`, `*.{x,y}`, or a bare extension.
            let ends = filter.rsplit_once('.').map_or(&**filter, |(_, ends)| ends);
            ends.trim_matches(['{', '}']).split(',')
        })
        .filter(|end| !end.is_empty() && end.chars().all(char::is_alphanumeric))
        .collect();
    wanted.is_empty()
        || defined.clone().any(|path| {
            path.rsplit_once('.')
                .is_some_and(|(_, end)| wanted.iter().any(|w| w.eq_ignore_ascii_case(end)))
        })
}

/// The words of a search pattern that look like a type or member: five characters or more,
/// with a lowercase letter and a capital after the first one. Longest first.
fn names_in(pattern: &str) -> Vec<String> {
    // An escape is a break: `\bFooBar` is `FooBar`.
    let mut text = String::new();
    let mut characters = pattern.chars();
    while let Some(c) = characters.next() {
        if c == '\\' {
            characters.next();
            text.push(' ');
        } else {
            text.push(c);
        }
    }
    let mut names: Vec<String> = text
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|word| {
            let mut rest = word.chars();
            let first = rest.next();
            let capital = rest.clone().any(|c| c.is_ascii_uppercase());
            word.len() >= 5
                && first.is_some_and(|c| !c.is_ascii_digit())
                && capital
                && word.chars().any(|c| c.is_ascii_lowercase())
        })
        .map(str::to_owned)
        .collect();
    names.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    names.dedup();
    names
}

/// `path` as the command's directory means it, Git Bash's `/c/...` included.
fn resolve(cwd: &Path, path: &str) -> PathBuf {
    let mut parts = path.splitn(3, '/');
    if let (Some(""), Some(drive), rest) = (parts.next(), parts.next(), parts.next())
        && drive.len() == 1
        && drive.chars().all(|c| c.is_ascii_alphabetic())
    {
        return PathBuf::from(format!("{drive}:/{}", rest.unwrap_or_default()));
    }
    cwd.join(path)
}

fn line_count(path: &Path) -> Option<usize> {
    let bytes = std::fs::read(path).ok()?;
    let newlines = bytes.iter().filter(|&&b| b == b'\n').count();
    Some(newlines + usize::from(bytes.last().is_some_and(|&b| b != b'\n')))
}

/// Only a Git checkout is opened: opening any other directory would register and index it.
fn in_git_checkout(path: &Path) -> bool {
    path.ancestors().any(|dir| dir.join(".git").exists())
}

/// Whether Git reports the file modified or untracked, or cannot say. An agent reads what it
/// changed as it needs to.
fn changed(path: &Path) -> bool {
    let (Some(directory), Some(name)) = (path.parent(), path.file_name()) else {
        return true;
    };
    std::process::Command::new("git")
        .args(["--no-optional-locks", "status", "--porcelain", "--"])
        .arg(name)
        .current_dir(directory)
        .stdin(Stdio::null())
        .output()
        .map_or(true, |out| !out.status.success() || !out.stdout.is_empty())
}

/// A direct-mode connection with one checkout open.
struct Crosscut {
    connection: Connection,
    root: PathBuf,
    workspace_id: String,
    asked: u64,
}

impl Crosscut {
    /// Opens the checkout `directory` is in on the running daemon. A hook starts none: the
    /// session's MCP server does, and its tools are what a denial points to.
    async fn open(directory: &Path) -> Option<Self> {
        let state = endpoint::state_dir().ok()?;
        let reach = Reach {
            start: false,
            replace_other_build: false,
        };
        let connection = connect::open(&state, Mode::Direct, reach).await.ok()?;
        let mut crosscut = Self {
            connection,
            root: PathBuf::new(),
            workspace_id: String::new(),
            asked: 0,
        };
        let root = std::path::absolute(directory).ok()?;
        let opened = crosscut
            .call(METHOD_OPEN, json!({ "root": root.to_str()? }))
            .await?;
        crosscut.workspace_id = opened["workspace_id"].as_str()?.to_owned();
        crosscut.root = std::fs::canonicalize(opened["root"].as_str()?).ok()?;
        Some(crosscut)
    }

    /// `path` beneath the checkout, with forward slashes.
    fn relative(&self, path: &Path) -> Option<String> {
        let path = std::fs::canonicalize(path).ok()?;
        let inside = path.strip_prefix(&self.root).ok()?;
        Some(inside.to_str()?.replace('\\', "/"))
    }

    /// An operation on the open workspace.
    async fn ask<T: DeserializeOwned>(&mut self, method: &str, mut params: Value) -> Option<T> {
        params["workspace_id"] = json!(self.workspace_id);
        // Optional parameters are left out, not null.
        params.as_object_mut()?.retain(|_, value| !value.is_null());
        serde_json::from_value(self.call(method, params).await?).ok()
    }

    async fn call(&mut self, method: &str, params: Value) -> Option<Value> {
        self.asked += 1;
        let (read, write) = &mut self.connection;
        let request =
            json!({"jsonrpc": JSONRPC, "id": self.asked, "method": method, "params": params});
        write
            .write_all(format!("{request}\n").as_bytes())
            .await
            .ok()?;
        let mut line = String::new();
        read.read_line(&mut line).await.ok()?;
        let mut answer: Value = serde_json::from_str(&line).ok()?;
        answer.get_mut("result").map(Value::take)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_read_of_most_of_a_file_is_whole_unless_asked_by_its_length() {
        assert_eq!(whole_read(None, None, 500), Some(500));
        assert_eq!(whole_read(None, Some(400), 500), Some(400));
        assert_eq!(whole_read(Some(20), None, 500), Some(481));
        assert_eq!(whole_read(Some(1), Some(500), 500), None);
        assert_eq!(whole_read(None, Some(399), 500), None);
        assert_eq!(whole_read(Some(400), None, 500), None);
        assert_eq!(whole_read(None, None, 5000), Some(5000));
        assert_eq!(whole_read(Some(1), None, 5000), None);
    }

    #[test]
    fn only_words_that_look_like_names_are_looked_up() {
        assert_eq!(
            names_in(r"\bstartPlanning|IShotRequests|Error|todo|snake_case|HTTP2"),
            ["IShotRequests", "startPlanning"]
        );
    }

    #[test]
    fn a_filter_for_other_files_leaves_the_search_alone() {
        let defined = ["src/a.xx", "b.x"];
        let kept = |filter: &str| filtered_to(&[filter.to_owned()], defined.into_iter());
        assert!(kept("*.xx") && kept("*.{yy,xx}") && kept("x") && kept("src/**"));
        assert!(!kept("*.yy") && !kept("zz"));
    }
}
