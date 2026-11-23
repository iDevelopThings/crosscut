//! The recorded corpus (`tests/fixtures/corpus`, described in its README): small hand-written
//! cases in each language, run through the daemon's real parts as `search_tests` composes them,
//! each answer compared with its recording. A case records the correct answer; where the
//! Tree-sitter provider gives another, the case also records that answer as a known miss with
//! its reason. The test fails when an answer matches neither, and when a known miss starts
//! giving the correct answer, so the recording is kept current. Nothing here names a language.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crosscut_contracts::error::DomainError;
use crosscut_contracts::evidence::{Answer, Confidence, Coverage, PageRequest};
use crosscut_contracts::graph::{
    Direction, Edge, EdgeTarget, NeighborQuery, StructuralQueries, Symbol, SymbolQuery, SymbolRef,
    TraceQuery,
};
use crosscut_contracts::scope::WorkspaceId;
use crosscut_contracts::store::NameMatch;

use crate::edge_tests::{only_edges, only_paths};
use crate::indexing_tests::git_scratch::{git, on_one_root};
use crate::indexing_tests::{cx, path};
use crate::search_tests::Harness;
use crate::structural_tests::position;

fn corpus() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/corpus")
}

struct Case {
    steps: Vec<Step>,
    /// By field name (`step <n> <field> <key>`): the answer Tree-sitter gives instead.
    misses: BTreeMap<String, Miss>,
}

struct Miss {
    reason: String,
    tree_sitter: Vec<String>,
}

struct Step {
    /// Replacements made in the checkout, unstaged, before this step's queries.
    edit: Vec<Replace>,
    outline: BTreeMap<String, Vec<String>>,
    search: BTreeMap<String, Vec<String>>,
    /// Keyed `in|out <selector>`.
    neighbors: BTreeMap<String, Vec<String>>,
    /// Keyed `<selector> -> <selector> <max depth> <max paths>`.
    traces: BTreeMap<String, Vec<String>>,
    coverage: Option<Vec<String>>,
}

struct Replace {
    path: String,
    replace: String,
    with: String,
}

/// A `case.json`, every key checked so a misspelt one is not silently ignored.
fn parse(text: &str) -> Result<Case, String> {
    use serde_json::Value;
    fn object<'a>(
        value: &'a Value,
        keys: &[&str],
    ) -> Result<&'a serde_json::Map<String, Value>, String> {
        let map = value.as_object().ok_or("not an object")?;
        match map.keys().find(|key| !keys.contains(&key.as_str())) {
            Some(key) => Err(format!("unknown key {key:?}")),
            None => Ok(map),
        }
    }
    fn string(value: &Value) -> Result<String, String> {
        value
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| format!("{value} is not a string"))
    }
    fn strings(value: &Value) -> Result<Vec<String>, String> {
        value
            .as_array()
            .ok_or("not an array")?
            .iter()
            .map(string)
            .collect()
    }
    fn fields(value: Option<&Value>) -> Result<BTreeMap<String, Vec<String>>, String> {
        let Some(value) = value else {
            return Ok(BTreeMap::new());
        };
        let map = value.as_object().ok_or("not an object")?;
        map.iter()
            .map(|(key, lines)| Ok((key.clone(), strings(lines)?)))
            .collect()
    }
    let value: Value = serde_json::from_str(text).map_err(|error| error.to_string())?;
    let case = object(&value, &["about", "steps", "misses"])?;
    string(case.get("about").ok_or("no about")?)?;
    let mut steps = Vec::new();
    for step in case
        .get("steps")
        .and_then(Value::as_array)
        .ok_or("no steps")?
    {
        let step = object(
            step,
            &[
                "edit",
                "outline",
                "search",
                "neighbors",
                "traces",
                "coverage",
            ],
        )?;
        let mut edit = Vec::new();
        for replace in step
            .get("edit")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let replace = object(replace, &["path", "replace", "with"])?;
            let get = |key: &str| string(replace.get(key).ok_or(format!("no {key}"))?);
            edit.push(Replace {
                path: get("path")?,
                replace: get("replace")?,
                with: get("with")?,
            });
        }
        steps.push(Step {
            edit,
            outline: fields(step.get("outline"))?,
            search: fields(step.get("search"))?,
            neighbors: fields(step.get("neighbors"))?,
            traces: fields(step.get("traces"))?,
            coverage: step.get("coverage").map(strings).transpose()?,
        });
    }
    let mut misses = BTreeMap::new();
    if let Some(found) = case.get("misses") {
        for (key, miss) in found.as_object().ok_or("misses is not an object")? {
            let miss = object(miss, &["reason", "tree_sitter"])?;
            misses.insert(
                key.clone(),
                Miss {
                    reason: string(miss.get("reason").ok_or("no reason")?)?,
                    tree_sitter: strings(miss.get("tree_sitter").ok_or("no tree_sitter")?)?,
                },
            );
        }
    }
    Ok(Case { steps, misses })
}

/// What one field's comparison came to.
enum Outcome {
    Pass,
    KnownMiss,
    Failed(String),
}

/// One case's checkout and the symbols its steps have named so far, so a handle taken before
/// an edit can be asked about after it.
struct Run<'a> {
    harness: &'a Harness,
    workspace: WorkspaceId,
    root: PathBuf,
    seen: BTreeMap<String, Symbol>,
}

impl Run<'_> {
    fn bytes(&self, relative: &str) -> Vec<u8> {
        std::fs::read(self.root.join(relative)).unwrap()
    }

    /// `path#qualified.name`, or `path#qualified.name@line` where several share the name: the
    /// definition in the file's current outline, else the one an earlier step found, else the
    /// field's one line `error NoDefinition`.
    fn select(&mut self, selector: &str) -> Result<Symbol, Vec<String>> {
        let (file, rest) = selector
            .split_once('#')
            .unwrap_or_else(|| panic!("selector {selector} has no #"));
        let (qualified, line) = match rest.rsplit_once('@') {
            Some((qualified, line)) => (qualified, Some(line.parse::<u32>().unwrap())),
            None => (rest, None),
        };
        let page = self
            .harness
            .registry
            .file_outline(&cx(), self.workspace, path(file), page())
            .map(|answer| answer.value.items)
            .unwrap_or_default();
        let found: Vec<Symbol> = page
            .into_iter()
            .filter(|symbol| {
                symbol.handle.qualified_name == qualified
                    && line.is_none_or(|line| symbol.name_line + 1 == line)
            })
            .collect();
        match found.len() {
            1 => {
                self.seen.insert(selector.into(), found[0].clone());
                Ok(found[0].clone())
            }
            0 => self
                .seen
                .get(selector)
                .cloned()
                .ok_or_else(|| vec!["error NoDefinition".to_owned()]),
            _ => panic!("{selector} names several definitions; add @line"),
        }
    }

    /// A symbol as `qualified@path:line`.
    fn symbol(symbol: &Symbol) -> String {
        format!(
            "{}@{}:{}",
            symbol.handle.qualified_name,
            symbol.handle.path.as_str(),
            symbol.name_line + 1
        )
    }

    /// `from -Kind-> to (candidates[, resolved]) at start-end`.
    fn edge(&self, edge: &Edge) -> String {
        let to = match &edge.to {
            EdgeTarget::Symbol(symbol) => Self::symbol(symbol),
            EdgeTarget::Unresolved(name) => format!("?{name}"),
        };
        let bytes = self.bytes(edge.site.path.as_str());
        format!(
            "{} -{:?}-> {} ({}{}) at {}-{}",
            edge.from.as_ref().map_or("-".into(), Self::symbol),
            edge.kind,
            to,
            edge.candidates,
            match edge.confidence {
                Confidence::Inferred => "",
                Confidence::Resolved => ", resolved",
            },
            position(&bytes, edge.site.range.start),
            position(&bytes, edge.site.range.end),
        )
    }

    fn outline(&mut self, file: &str) -> Vec<String> {
        let answer = self
            .harness
            .registry
            .file_outline(&cx(), self.workspace, path(file), page());
        lines(answer, |items| {
            let bytes = self.bytes(file);
            items
                .items
                .iter()
                .map(|symbol| {
                    format!(
                        "def {:?} {} at {} lines {}-{} in {}",
                        symbol.kind,
                        symbol.handle.qualified_name,
                        position(&bytes, symbol.handle.name_range.start),
                        symbol.body_lines.first + 1,
                        symbol.body_lines.last + 1,
                        symbol.containers.last().map_or("-", String::as_str)
                    )
                })
                .collect()
        })
    }

    fn search(&mut self, name: &str) -> Vec<String> {
        let answer = self.harness.search(
            self.workspace,
            SymbolQuery {
                name: NameMatch::Exact(name.into()),
                kinds: Vec::new(),
                under: None,
                page: page(),
            },
        );
        sorted(lines(answer, |items| {
            items
                .items
                .iter()
                .map(|symbol| format!("{:?} {}", symbol.kind, Self::symbol(symbol)))
                .collect()
        }))
    }

    fn neighbors(&mut self, key: &str) -> Vec<String> {
        let (direction, selector) = key.split_once(' ').unwrap();
        let direction = match direction {
            "in" => Direction::Incoming,
            "out" => Direction::Outgoing,
            other => panic!("direction {other}"),
        };
        let symbol = match self.select(selector) {
            Ok(symbol) => symbol,
            Err(lines) => return lines,
        };
        let answer = self
            .harness
            .registry
            .neighbors(
                &cx(),
                self.workspace,
                NeighborQuery {
                    symbol: SymbolRef::Handle(symbol.handle),
                    direction,
                    kinds: Vec::new(),
                    page: page(),
                },
            )
            .map(only_edges);
        sorted(lines(answer, |items| {
            assert!(items.next.is_none(), "{key} needs a second page");
            items.items.iter().map(|edge| self.edge(edge)).collect()
        }))
    }

    fn trace(&mut self, key: &str) -> Vec<String> {
        let words: Vec<&str> = key.split(' ').collect();
        let [from, "->", to, depth, paths] = words[..] else {
            panic!("trace key {key}");
        };
        let (from, to) = match (self.select(from), self.select(to)) {
            (Ok(from), Ok(to)) => (from, to),
            (Err(lines), _) | (_, Err(lines)) => return lines,
        };
        let answer = self
            .harness
            .registry
            .trace_paths(
                &cx(),
                self.workspace,
                TraceQuery {
                    from: SymbolRef::Handle(from.handle),
                    to: SymbolRef::Handle(to.handle),
                    max_depth: depth.parse().unwrap(),
                    max_paths: paths.parse().unwrap(),
                },
            )
            .map(only_paths);
        lines(answer, |found| {
            found
                .iter()
                .map(|steps| {
                    let mut names = vec![steps[0].from.as_ref().map_or("-".into(), Self::symbol)];
                    names.extend(steps.iter().map(|edge| match &edge.to {
                        EdgeTarget::Symbol(symbol) => Self::symbol(symbol),
                        EdgeTarget::Unresolved(name) => format!("?{name}"),
                    }));
                    names.join(" > ")
                })
                .collect()
        })
    }

    fn coverage(&mut self) -> Vec<String> {
        let answer = self
            .harness
            .registry
            .coverage(&cx(), self.workspace, None, page());
        lines(answer, |report| {
            let mut lines = vec![format!(
                "files {} indexed {} parse_errors {}",
                report.files, report.files_indexed, report.files_with_parse_errors
            )];
            lines.extend(report.gaps.items.iter().map(|gap| {
                format!(
                    "gap {:?} {}",
                    gap.reason,
                    gap.path.as_ref().map_or("-", |path| path.as_str())
                )
            }));
            lines
        })
    }
}

fn page() -> PageRequest {
    PageRequest {
        limit: 200,
        after: None,
    }
}

fn sorted(mut lines: Vec<String>) -> Vec<String> {
    let tail = lines
        .iter()
        .position(|line| line.starts_with("gap ") || line.starts_with("error "))
        .unwrap_or(lines.len());
    lines[..tail].sort();
    lines
}

/// An answer's items as lines, then a `gap <reason> <path>` line per gap of its coverage; an
/// error as its one `error <kind>` line.
fn lines<T>(
    answer: Result<Answer<T>, DomainError>,
    items: impl FnOnce(&T) -> Vec<String>,
) -> Vec<String> {
    match answer {
        Ok(answer) => {
            let mut lines = items(&answer.value);
            if let Coverage::Partial(gaps) = &answer.coverage {
                lines.extend(gaps.iter().map(|gap| {
                    format!(
                        "gap {:?} {}",
                        gap.reason,
                        gap.path.as_ref().map_or("-", |path| path.as_str())
                    )
                }));
            }
            lines
        }
        Err(error) => {
            let debug = format!("{error:?}");
            vec![format!(
                "error {}",
                debug.split(['(', ' ', '{']).next().unwrap()
            )]
        }
    }
}

/// The case's sources, every file of its directory but `case.json`, committed at `to`.
fn checkout(case: &Path, to: &Path) -> PathBuf {
    fn copy(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for entry in std::fs::read_dir(from).unwrap() {
            let entry = entry.unwrap().path();
            let name = entry.file_name().unwrap();
            if entry.is_dir() {
                copy(&entry, &to.join(name));
            } else if name != "case.json" {
                std::fs::copy(&entry, to.join(name)).unwrap();
            }
        }
    }
    copy(case, to);
    git(to, &["init", "-q"]);
    git(to, &["config", "core.autocrlf", "false"]);
    git(to, &["add", "-A"]);
    git(to, &["commit", "-q", "-m", "fixture"]);
    to.to_path_buf()
}

/// Every case of every language directory, as `<language>/<case>`.
fn cases() -> Vec<(String, PathBuf)> {
    let mut found = Vec::new();
    for language in std::fs::read_dir(corpus()).unwrap() {
        let language = language.unwrap().path();
        if !language.is_dir() {
            continue;
        }
        for case in std::fs::read_dir(&language).unwrap() {
            let case = case.unwrap().path();
            let name = format!(
                "{}/{}",
                language.file_name().unwrap().to_str().unwrap(),
                case.file_name().unwrap().to_str().unwrap()
            );
            found.push((name, case));
        }
    }
    found.sort();
    found
}

fn compare(field: &str, actual: &[String], expected: &[String], miss: Option<&Miss>) -> Outcome {
    let shown = |lines: &[String]| serde_json::to_string_pretty(lines).unwrap();
    match miss {
        None if actual == expected => Outcome::Pass,
        None => Outcome::Failed(format!(
            "{field}: expected {}\n  got {}",
            shown(expected),
            shown(actual)
        )),
        Some(_) if actual == expected => Outcome::Failed(format!(
            "{field}: a known miss now gives the correct answer; remove the miss"
        )),
        Some(miss) if actual == miss.tree_sitter => Outcome::KnownMiss,
        Some(miss) => Outcome::Failed(format!(
            "{field}: neither the correct answer nor the recorded miss ({})\n  expected {}\n  recorded miss {}\n  got {}",
            miss.reason,
            shown(expected),
            shown(&miss.tree_sitter),
            shown(actual)
        )),
    }
}

/// Every corpus case, through outline, search, neighbors, traces and coverage, gives its
/// recorded answer or its recorded known miss, and no known miss gives the correct one.
#[test]
fn every_corpus_case_gives_its_recorded_answer_or_its_recorded_miss() {
    let cases = cases();
    assert!(cases.len() >= 20, "{} cases", cases.len());
    on_one_root("corpus", |scratch| {
        let harness = Harness::new(scratch);
        let mut failures = Vec::new();
        // Per language: cases, fields passed, fields missed.
        let mut tally: BTreeMap<String, (u32, u32, u32)> = BTreeMap::new();
        let mut table = Vec::new();
        for (index, (name, dir)) in cases.iter().enumerate() {
            let text = std::fs::read_to_string(dir.join("case.json")).unwrap();
            let case = parse(&text).unwrap_or_else(|error| panic!("{name}/case.json: {error}"));
            let root = checkout(dir, &scratch.join(&format!("c{index}")));
            let workspace = harness.open(&root);
            let mut run = Run {
                harness: &harness,
                workspace,
                root,
                seen: BTreeMap::new(),
            };
            let mut used = Vec::new();
            let language = name.split('/').next().unwrap().to_owned();
            let counts = tally.entry(language).or_default();
            counts.0 += 1;
            let mut missed = Vec::new();
            for (number, step) in case.steps.iter().enumerate() {
                for replace in &step.edit {
                    let file = run.root.join(&replace.path);
                    let text = std::fs::read_to_string(&file).unwrap();
                    assert!(
                        text.contains(&replace.replace),
                        "{name}: {} lacks {:?}",
                        replace.path,
                        replace.replace
                    );
                    std::fs::write(&file, text.replacen(&replace.replace, &replace.with, 1))
                        .unwrap();
                }
                let mut fields: Vec<(String, Vec<String>, &Vec<String>)> = Vec::new();
                let step_name = |field: &str, key: &str| {
                    format!("step {} {field} {key}", number + 1)
                        .trim_end()
                        .to_owned()
                };
                for (key, expected) in &step.outline {
                    fields.push((step_name("outline", key), run.outline(key), expected));
                }
                for (key, expected) in &step.search {
                    fields.push((step_name("search", key), run.search(key), expected));
                }
                for (key, expected) in &step.neighbors {
                    fields.push((step_name("neighbors", key), run.neighbors(key), expected));
                }
                for (key, expected) in &step.traces {
                    fields.push((step_name("traces", key), run.trace(key), expected));
                }
                if let Some(expected) = &step.coverage {
                    fields.push((step_name("coverage", ""), run.coverage(), expected));
                }
                for (field, actual, expected) in fields {
                    let miss = case.misses.get(&field);
                    if miss.is_some() {
                        used.push(field.clone());
                    }
                    match compare(&field, &actual, expected, miss) {
                        Outcome::Pass => counts.1 += 1,
                        Outcome::KnownMiss => {
                            counts.2 += 1;
                            missed.push(format!("{field}: {}", miss.unwrap().reason));
                        }
                        Outcome::Failed(why) => failures.push(format!("{name} {why}")),
                    }
                }
            }
            for key in case.misses.keys() {
                if !used.contains(key) {
                    failures.push(format!("{name}: the miss {key:?} names no field"));
                }
            }
            table.push(if missed.is_empty() {
                format!("{name}: pass")
            } else {
                format!("{name}: known miss\n    {}", missed.join("\n    "))
            });
        }
        eprintln!(
            "corpus at {}:\n  {}",
            scratch.join("").display(),
            table.join("\n  ")
        );
        for (language, (cases, passed, missed)) in &tally {
            eprintln!("  {language}: {cases} cases, {passed} fields pass, {missed} known misses");
        }
        assert!(failures.is_empty(), "\n{}", failures.join("\n"));
    });
}
