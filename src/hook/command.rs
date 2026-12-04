//! The file reads and searches in a Bash or PowerShell command line, from each shell's
//! Tree-sitter grammar: `cat`, `Get-Content`, `rg`, `grep`, `git grep` and `Select-String`.
//! A line the grammar cannot parse is left alone, so the call goes through.

use tree_sitter::{Node, Parser};

#[derive(Clone, Copy, Debug)]
pub enum Shell {
    Bash,
    PowerShell,
}

/// One simple command of a line.
#[derive(Debug)]
struct Command {
    /// Its name and arguments, unquoted.
    words: Vec<String>,
    /// The directories changed to before it, in order.
    moves: Vec<String>,
    /// Whether it reads the output of the command before it.
    piped: bool,
    /// Whether its output goes elsewhere, or it is fed text, so it prints no file.
    redirected: bool,
}

/// A parsed command line.
pub struct Line {
    commands: Vec<Command>,
    /// Whether the line ends in the `# not-symbol` comment.
    not_symbol: bool,
}

/// A file a command prints, beneath the directories it changed to first.
#[derive(Debug, Default, Eq, PartialEq)]
pub struct Printed {
    pub moves: Vec<String>,
    pub file: String,
}

#[derive(Debug, Default, Eq, PartialEq)]
pub struct Search {
    /// The directories the command changed to before it, in order.
    pub moves: Vec<String>,
    pub pattern: String,
    /// The files and directories searched; none means the working directory.
    pub targets: Vec<String>,
    /// The `--glob` and `-Include` values. A `--type` names no extension, so it is not one.
    pub filters: Vec<String>,
}

fn is_one_of(word: &str, names: &[&str]) -> bool {
    names.iter().any(|name| word.eq_ignore_ascii_case(name))
}

fn unquoted(word: &str) -> &str {
    ['"', '\'']
        .iter()
        .find_map(|&quote| word.strip_prefix(quote)?.strip_suffix(quote))
        .unwrap_or(word)
}

fn children(node: Node<'_>) -> Vec<Node<'_>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor).collect()
}

/// The words of a tree, in order.
struct Walk<'a> {
    text: &'a str,
    commands: Vec<Command>,
    moves: Vec<String>,
}

impl Walk<'_> {
    fn text(&self, node: Node<'_>) -> &str {
        &self.text[node.byte_range()]
    }

    fn visit(&mut self, node: Node<'_>, piped: bool) {
        match node.kind() {
            "command" => self.command(node, piped),
            // What follows a pipe reads it.
            "pipeline" | "pipeline_chain" => {
                let mut read = piped;
                for child in children(node) {
                    self.visit(child, read);
                    // A group, loop or subshell feeds a pipe as a command does.
                    read |= !matches!(
                        child.kind(),
                        "pipeline_chain" | "pipeline_chain_tail" | "comment"
                    );
                }
            }
            // A change of directory inside does not outlast it.
            "subshell" | "command_substitution" => {
                let moves = self.moves.clone();
                for child in children(node) {
                    self.visit(child, false);
                }
                self.moves = moves;
            }
            "redirected_statement" => {
                let mut redirected = false;
                let before = self.commands.len();
                for child in children(node) {
                    match child.kind() {
                        "heredoc_redirect" | "herestring_redirect" => redirected = true,
                        // Standard error's redirection leaves the output where it was.
                        "file_redirect" => redirected |= !self.text(child).starts_with('2'),
                        _ => self.visit(child, piped),
                    }
                }
                // A redirection after a list belongs to its last command.
                if redirected
                    && self.commands.len() > before
                    && let Some(last) = self.commands.last_mut()
                {
                    last.redirected = true;
                }
            }
            _ => {
                for child in children(node) {
                    self.visit(child, piped);
                }
            }
        }
    }

    fn command(&mut self, node: Node<'_>, piped: bool) {
        let mut words = Vec::new();
        let mut redirected = false;
        // PowerShell groups the arguments under one node; Bash does not.
        let parts = children(node).into_iter().flat_map(|child| {
            if child.kind() == "command_elements" {
                children(child)
            } else {
                vec![child]
            }
        });
        for part in parts.collect::<Vec<_>>() {
            match part.kind() {
                "command_argument_sep" | "variable_assignment" | "comment" => {}
                "redirection" | "file_redirect" | "herestring_redirect" => {
                    let text = self.text(part);
                    redirected |= !text.starts_with('2');
                }
                _ => {
                    let word = unquoted(self.text(part));
                    // PowerShell reads `2>$null` as a word.
                    if !word.starts_with("2>") {
                        words.push(word.to_owned());
                    }
                }
            }
            // `$(...)` among the arguments runs commands of its own.
            if matches!(part.kind(), "command_substitution" | "string") {
                self.visit(part, false);
            }
        }
        let Some(name) = words.first() else {
            return;
        };
        if is_one_of(
            name,
            &["cd", "pushd", "Push-Location", "Set-Location", "sl"],
        ) {
            if let Some(to) = words[1..]
                .iter()
                .find(|word| !word.starts_with('-') && *word != "/d")
            {
                self.moves.push(to.clone());
            }
        } else if is_one_of(name, &["popd", "Pop-Location"]) {
            self.moves.pop();
        } else {
            self.commands.push(Command {
                words,
                moves: self.moves.clone(),
                piped,
                redirected,
            });
        }
    }
}

/// Whether the tree's last comment, at the end of the line, is `# not-symbol`.
fn marked(root: Node<'_>, text: &str) -> bool {
    let end = text.trim_end().len();
    let mut nodes = vec![root];
    while let Some(node) = nodes.pop() {
        if node.kind() == "comment"
            && node.end_byte() >= end
            && text[node.byte_range()].trim_start_matches('#').trim() == "not-symbol"
        {
            return true;
        }
        nodes.extend(children(node));
    }
    false
}

impl Line {
    /// `None` when the grammar cannot read the line.
    pub fn parse(shell: Shell, text: &str) -> Option<Self> {
        let language = match shell {
            Shell::Bash => tree_sitter_bash::LANGUAGE,
            Shell::PowerShell => tree_sitter_powershell::LANGUAGE,
        };
        let mut parser = Parser::new();
        parser.set_language(&language.into()).ok()?;
        let tree = parser.parse(text, None)?;
        let root = tree.root_node();
        if root.has_error() {
            return None;
        }
        let mut walk = Walk {
            text,
            commands: Vec::new(),
            moves: Vec::new(),
        };
        walk.visit(root, false);
        Some(Self {
            commands: walk.commands,
            not_symbol: marked(root, text),
        })
    }

    /// The files the line prints whole: `cat`, `type` or `Get-Content`, not into a filter
    /// and not cut to a part.
    pub fn printed_files(&self) -> Vec<Printed> {
        let mut files: Vec<Printed> = Vec::new();
        for (at, command) in self.commands.iter().enumerate() {
            let words = &command.words;
            let filtered = self.commands.get(at + 1).is_some_and(|next| next.piped);
            let partial = words
                .iter()
                .any(|word| is_one_of(word, &["-TotalCount", "-Head", "-Tail", "-First", "-Last"]));
            if !is_one_of(&words[0], &["cat", "type", "Get-Content", "gc"])
                || command.redirected
                || filtered
                || partial
            {
                continue;
            }
            for file in words[1..]
                .iter()
                .filter(|word| !word.starts_with('-'))
                .flat_map(|word| word.split(','))
            {
                let printed = Printed {
                    moves: command.moves.clone(),
                    file: file.to_owned(),
                };
                if !file.is_empty() && !files.contains(&printed) {
                    files.push(printed);
                }
            }
        }
        files
    }

    /// The searches in the line. A search filtering another command's output is not one of
    /// the checkout, except `Select-String` reading the files a listing names.
    pub fn searches(&self) -> Vec<Search> {
        let mut searches = Vec::new();
        if self.not_symbol {
            return searches;
        }
        for (at, command) in self.commands.iter().enumerate() {
            let mut words = command.words.as_slice();
            if words.len() > 1 && words[0] == "git" && words[1] == "grep" {
                words = &words[1..];
            }
            let strings = is_one_of(&words[0], &["Select-String", "sls"]);
            let listing = (command.piped && at > 0)
                .then(|| &self.commands[at - 1].words)
                .filter(|before| {
                    strings && is_one_of(&before[0], &["Get-ChildItem", "gci", "ls", "dir"])
                });
            if !(strings || is_one_of(&words[0], &["rg", "grep"]))
                || words.iter().any(|word| word == "--files")
                || (command.piped && listing.is_none())
            {
                continue;
            }
            let mut search = search_of(&words[1..]);
            if let Some(listing) = listing {
                (search.targets, search.filters) = listed(&listing[1..]);
            }
            search.moves.clone_from(&command.moves);
            searches.push(search);
        }
        searches
    }
}

/// The directories and filters of a listing's words.
fn listed(words: &[String]) -> (Vec<String>, Vec<String>) {
    let (mut targets, mut filters) = (Vec::new(), Vec::new());
    let mut words = words.iter().map(String::as_str);
    while let Some(word) = words.next() {
        if is_one_of(word, &["-Filter", "-Include"]) {
            filters.extend(words.next().map(str::to_owned));
        } else if is_one_of(word, &["-Path", "-LiteralPath"]) {
            targets.extend(words.next().map(str::to_owned));
        } else if is_one_of(word, &["-Exclude", "-Depth"]) {
            words.next();
        } else if !word.starts_with('-') {
            targets.push(word.to_owned());
        }
    }
    (targets, filters)
}

/// Flags of `rg`, `grep` and `Select-String` whose value is neither pattern nor target.
const VALUE_FLAGS: &[&str] = &[
    "-t",
    "--type",
    "-T",
    "--type-not",
    "-m",
    "--max-count",
    "-A",
    "-B",
    "-C",
    "--context",
    "-f",
    "--exclude",
    "--exclude-dir",
    "-M",
    "--max-columns",
    "-j",
    "--threads",
    "-Encoding",
    "-Context",
    "-Exclude",
];

fn search_of(words: &[String]) -> Search {
    let mut search = Search::default();
    let mut pattern: Option<String> = None;
    let mut targets = Vec::new();
    let mut words = words.iter().map(String::as_str);
    while let Some(word) = words.next() {
        if matches!(word, "-e" | "--regexp") || word.eq_ignore_ascii_case("-Pattern") {
            pattern = words.next().map(str::to_owned);
        } else if is_one_of(word, &["-Path", "-LiteralPath"]) {
            targets.extend(
                words
                    .next()
                    .unwrap_or_default()
                    .split(',')
                    .map(str::to_owned),
            );
        } else if matches!(word, "-g" | "--glob" | "--iglob" | "--include")
            || word.eq_ignore_ascii_case("-Include")
        {
            search.filters.extend(words.next().map(str::to_owned));
        } else if let Some((_, value)) = word
            .split_once('=')
            .filter(|(flag, _)| matches!(*flag, "--glob" | "--iglob" | "--include"))
        {
            search.filters.push(unquoted(value).to_owned());
        } else if VALUE_FLAGS.contains(&word) {
            words.next();
        } else if word.starts_with('-') {
        } else if pattern.is_none() {
            pattern = Some(word.to_owned());
        } else {
            targets.push(word.to_owned());
        }
    }
    search.pattern = pattern.unwrap_or_default();
    search.targets = targets;
    search
}

#[cfg(test)]
mod tests {
    use super::*;

    fn search(pattern: &str, targets: &[&str], filters: &[&str]) -> Search {
        let owned = |words: &[&str]| words.iter().map(|&w| w.to_owned()).collect();
        Search {
            moves: Vec::new(),
            pattern: pattern.into(),
            targets: owned(targets),
            filters: owned(filters),
        }
    }

    fn printed(shell: Shell, line: &str) -> Vec<String> {
        Line::parse(shell, line)
            .expect(line)
            .printed_files()
            .into_iter()
            .map(|found| [found.moves, vec![found.file]].concat().join(" > "))
            .collect()
    }

    fn searched(shell: Shell, line: &str) -> Vec<Search> {
        Line::parse(shell, line).expect(line).searches()
    }

    #[test]
    fn only_whole_prints_of_files_are_found() {
        assert_eq!(
            printed(
                Shell::Bash,
                r#"cat a.x "b c.x" 2>/dev/null; (cd v && cat v.x); cd w && cat d.x 2>&1; popd; cat e.x"#
            ),
            ["a.x", "b c.x", "v > v.x", "w > d.x", "e.x"]
        );
        assert_eq!(
            printed(
                Shell::PowerShell,
                r"cd ..\w; Get-Content -Raw src\a.x,b.x 2>$null"
            ),
            [r"..\w > src\a.x", r"..\w > b.x"]
        );
        for partial in [
            "cat a.x | head -5",
            "cat a.x > b.x",
            "cat <<EOF > a.x\ncat b.x\nEOF",
            "echo cat a.x",
        ] {
            assert_eq!(
                printed(Shell::Bash, partial),
                Vec::<String>::new(),
                "{partial}"
            );
        }
        for partial in [
            "Get-Content a.x -TotalCount 5",
            "gc a.x > b.x",
            "gc a.x | select -First 5",
        ] {
            assert_eq!(
                printed(Shell::PowerShell, partial),
                Vec::<String>::new(),
                "{partial}"
            );
        }
    }

    #[test]
    fn searches_give_their_pattern_targets_and_filters() {
        assert_eq!(
            searched(
                Shell::Bash,
                r#"rg -n -A 3 -t zz -g '*.x' "fn FooBar|x" src tests 2>/dev/null"#
            ),
            [search("fn FooBar|x", &["src", "tests"], &["*.x"])]
        );
        assert_eq!(
            searched(Shell::Bash, "git grep -e FooBar --include=*.y 2> /dev/null"),
            [search("FooBar", &[], &["*.y"])]
        );
        assert_eq!(
            searched(
                Shell::PowerShell,
                "Get-ChildItem docs -Filter *.x -Recurse | Select-String -Pattern FooBar"
            ),
            [search("FooBar", &["docs"], &["*.x"])]
        );
        assert_eq!(searched(Shell::Bash, "(cd w && rg FooBar)")[0].moves, ["w"]);
        for none in [
            "cargo test | grep FooBar",
            "(echo x; echo y) | grep FooBar",
            "{ echo x; } | grep FooBar",
            "ls src | grep FooBar",
            "rg --files",
            "rg FooBar # not-symbol",
            "cat <<EOF\nrg FooBar\nEOF",
        ] {
            assert_eq!(searched(Shell::Bash, none), [], "{none}");
        }
        assert_eq!(searched(Shell::PowerShell, "rg FooBar # not-symbol"), []);
    }
}
