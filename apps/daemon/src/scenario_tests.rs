//! The scenario runner: every `tests/scenarios/<language>/*.json` played through
//! `crosscut_protocol::dispatch` on the daemon's real parts (`shipped_tests::World`) with the
//! real language server, as a client makes its calls. A scenario names its checkouts and its
//! steps; each call's answer is matched against what the scenario expects. The format is in
//! `tests/scenarios/README.md`.
//!
//! One daemon per language plays all of that language's scenarios at once, so a scenario also
//! runs beside the others, as a shared daemon serves several repositories. A scenario that
//! needs a daemon of its own (`"own_daemon": true`) gets one, and one whose plugin starts no
//! server (`"servers": false`) always does. Like `plugins.rs`, this file names the plugins it
//! composes, which is why the language scan exempts it.
//!
//! The test double is `shipped_tests::Recording`, which wraps the real plugin to record every
//! view it placed and the key of every worker it started, for the `placement` step; with
//! `"servers": false` it starts no worker.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crosscut_contracts::plugin::LanguagePlugin;
use crosscut_contracts::semantic::{CheckoutChoice, Placement, ViewSpec};
use crosscut_contracts::settings::SettingValue;
use crosscut_lang_cpp::CppPlugin;
use crosscut_lang_csharp::CSharpPlugin;
use crosscut_lang_go::GoPlugin;
use crosscut_lang_markdown::MarkdownPlugin;
use crosscut_lang_typescript::TypeScriptPlugin;
use crosscut_protocol::{WorkspaceIdStr, dispatch};
use crosscut_service::edit::STAGED_EXTENSION;
use serde_json::{Map, Value};

use crate::indexing_tests::cx;
use crate::indexing_tests::git_scratch::{Scratch, add_worktree, git, on_one_root};
use crate::shipped_tests::{CONNECTION, World, copy_tree, write};

/// A first load on a cold machine; a warm one answers in seconds.
const LOAD: Duration = Duration::from_secs(180);

fn scenarios_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/scenarios")
}

fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures")
}

/// Every key of `value` is one of `keys`, so a misspelt key is not silently ignored.
fn object<'a>(value: &'a Value, keys: &[&str], what: &str) -> &'a Map<String, Value> {
    let map = value
        .as_object()
        .unwrap_or_else(|| panic!("{what} is not an object"));
    if let Some(key) = map.keys().find(|key| !keys.contains(&key.as_str())) {
        panic!("{what}: unknown key {key:?}");
    }
    map
}

fn text(value: &Value, what: &str) -> String {
    match value {
        Value::String(text) => text.clone(),
        // Lines, joined: a file's text written one line per entry.
        Value::Array(lines) => lines
            .iter()
            .map(|line| {
                line.as_str()
                    .unwrap_or_else(|| panic!("{what}: a line is not text"))
            })
            .collect::<Vec<_>>()
            .join(""),
        _ => panic!("{what} is not text"),
    }
}

/// The keys of a call, alone or as one of a `together` step's.
const CALL: &[&str] = &[
    "about",
    "call",
    "params",
    "expect",
    "known_bug",
    "error",
    "capture",
];

/// One scenario being played: its checkouts beneath `root`, the directory its daemon keeps
/// its state in, and the values its steps captured.
struct Play<'a> {
    name: String,
    world: &'a World,
    root: PathBuf,
    state: PathBuf,
    vars: BTreeMap<String, Value>,
}

impl Play<'_> {
    fn path(&self, relative: &str) -> PathBuf {
        self.root.join(relative)
    }

    /// `value` with every string that is exactly `$name` replaced by that captured value.
    fn substitute(&self, value: &Value) -> Value {
        match value {
            Value::String(text)
                if text.starts_with('$') && !text.starts_with("$$") && text != "$any" =>
            {
                self.vars
                    .get(&text[1..])
                    .cloned()
                    .unwrap_or_else(|| panic!("{}: nothing captured as {text}", self.name))
            }
            Value::Array(items) => Value::Array(items.iter().map(|v| self.substitute(v)).collect()),
            Value::Object(map) => Value::Object(
                map.iter()
                    .map(|(key, v)| (key.clone(), self.substitute(v)))
                    .collect(),
            ),
            other => other.clone(),
        }
    }

    fn checkouts(&mut self, checkouts: &Map<String, Value>) {
        for (name, spec) in checkouts {
            let spec = object(
                spec,
                &["repository", "worktree_of", "files", "copy"],
                &format!("checkout {name}"),
            );
            let root = self.path(name);
            // `$<name>_root`: the checkout's absolute root, for a call that opens it itself.
            self.vars.insert(
                format!("{name}_root"),
                Value::String(root.to_string_lossy().into_owned()),
            );
            match (spec.get("repository"), spec.get("worktree_of")) {
                (Some(sources), None) => {
                    std::fs::create_dir_all(&root).unwrap();
                    // A fixture directory, copied to the checkout's root, or `[from, to]` to
                    // a directory beneath it, as one checkout of several projects has.
                    for source in sources.as_array().expect("repository is a list") {
                        let (from, to) = match source {
                            Value::Array(pair) => match pair.as_slice() {
                                [from, to] => {
                                    (from.as_str().unwrap(), root.join(to.as_str().unwrap()))
                                }
                                _ => panic!("checkout {name}: a repository entry is [from, to]"),
                            },
                            from => (from.as_str().unwrap(), root.clone()),
                        };
                        std::fs::create_dir_all(&to).unwrap();
                        copy_tree(&fixtures_dir().join(from), &to);
                    }
                    self.write_files(&root, spec.get("files"));
                    git(&root, &["init", "-q"]);
                    git(&root, &["config", "core.autocrlf", "false"]);
                    git(&root, &["add", "-A"]);
                    git(&root, &["commit", "-q", "--allow-empty", "-m", "baseline"]);
                }
                (None, Some(of)) => {
                    add_worktree(&self.path(of.as_str().unwrap()), &root, name);
                    self.write_files(&root, spec.get("files"));
                }
                _ => panic!("checkout {name} needs one of repository and worktree_of"),
            }
            // Unstaged: what an install or an uncommitted change puts in the checkout.
            for pair in spec
                .get("copy")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let [from, to] = pair.as_array().map(Vec::as_slice).unwrap_or_default() else {
                    panic!("checkout {name}: a copy is [from, to]");
                };
                copy_tree(
                    &fixtures_dir().join(from.as_str().unwrap()),
                    &root.join(to.as_str().unwrap()),
                );
            }
        }
    }

    fn write_files(&self, root: &Path, files: Option<&Value>) {
        for (file, content) in files.and_then(Value::as_object).into_iter().flatten() {
            write(root, file, &text(content, file));
        }
    }

    fn step(&mut self, n: usize, step: &Value) {
        let what = format!("{} step {n}", self.name);
        let map = object(
            step,
            &[
                "about",
                "open",
                "call",
                "params",
                "expect",
                "known_bug",
                "error",
                "capture",
                "write",
                "replace",
                "delete",
                "copy",
                "run",
                "together",
                "placement",
                "files",
                "bases",
                "nothing_staged",
            ],
            &what,
        );
        if let Some(name) = map.get("open") {
            let name = name.as_str().unwrap();
            let workspace = self.world.open(&self.path(name));
            self.vars.insert(
                name.to_owned(),
                serde_json::to_value(WorkspaceIdStr(workspace)).unwrap(),
            );
        }
        for (file, content) in map
            .get("write")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
        {
            write(&self.root, file, &text(content, &what));
        }
        for edit in map
            .get("replace")
            .map(|list| {
                list.as_array()
                    .unwrap_or_else(|| panic!("{what}: replace is a list"))
            })
            .into_iter()
            .flatten()
        {
            let edit = object(edit, &["path", "replace", "with"], &what);
            let file = self.path(edit["path"].as_str().unwrap());
            let before = std::fs::read_to_string(&file).unwrap();
            let (old, new) = (
                edit["replace"].as_str().unwrap(),
                edit["with"].as_str().unwrap(),
            );
            assert!(
                before.contains(old),
                "{what}: {} has no {old:?}",
                file.display()
            );
            std::fs::write(&file, before.replace(old, new)).unwrap();
        }
        for file in map
            .get("delete")
            .map(|list| {
                list.as_array()
                    .unwrap_or_else(|| panic!("{what}: delete is a list"))
            })
            .into_iter()
            .flatten()
        {
            std::fs::remove_file(self.path(file.as_str().unwrap())).unwrap();
        }
        // `[from, to]` copies from `tests/fixtures`, as `copy` in a checkout: what an edit to a
        // manifest and its lockfile, or an install, puts there.
        for pair in map
            .get("copy")
            .map(|list| {
                list.as_array()
                    .unwrap_or_else(|| panic!("{what}: copy is a list"))
            })
            .into_iter()
            .flatten()
        {
            let [from, to] = pair.as_array().map(Vec::as_slice).unwrap_or_default() else {
                panic!("{what}: a copy is [from, to]");
            };
            copy_tree(
                &fixtures_dir().join(from.as_str().unwrap()),
                &self.path(to.as_str().unwrap()),
            );
        }
        if let Some(run) = map.get("run") {
            let run = object(run, &["in", "command"], &what);
            let command: Vec<&str> = run["command"]
                .as_array()
                .unwrap()
                .iter()
                .map(|part| part.as_str().unwrap())
                .collect();
            let status = std::process::Command::new(command[0])
                .args(&command[1..])
                .current_dir(self.path(run["in"].as_str().unwrap()))
                .status()
                .unwrap_or_else(|e| panic!("{what}: {command:?}: {e}"));
            assert!(status.success(), "{what}: {command:?} failed");
        }
        if let Some(method) = map.get("call") {
            let captured = self.call(&what, method.as_str().unwrap(), map);
            self.vars.extend(captured);
        }
        if let Some(calls) = map.get("together") {
            self.together(&what, calls);
        }
        if let Some(placement) = map.get("placement") {
            self.placement(&what, placement);
        }
        for (file, content) in map
            .get("files")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
        {
            let found = std::fs::read(self.path(file)).unwrap();
            let expected = text(content, &what);
            assert!(
                found == expected.as_bytes(),
                "{what}: {file} is {:?}, expected {expected:?}",
                String::from_utf8_lossy(&found)
            );
        }
        if let Some(bases) = map.get("bases") {
            self.bases(&what, bases);
        }
        for checkout in map
            .get("nothing_staged")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let staged = files_beneath(&self.path(checkout.as_str().unwrap()), |name| {
                name.ends_with(STAGED_EXTENSION)
            });
            assert!(staged.is_empty(), "{what}: staged files left: {staged:?}");
        }
    }

    /// Calls issued at once, each on a thread of its own, every one answered and matched.
    fn together(&mut self, what: &str, calls: &Value) {
        let calls = calls.as_array().expect("together is a list of calls");
        let play = &*self;
        let captured: Vec<Vec<(String, Value)>> = std::thread::scope(|scope| {
            let running: Vec<_> = calls
                .iter()
                .enumerate()
                .map(|(n, call)| {
                    let what = format!("{what} call {n}");
                    scope.spawn(move || {
                        let call = object(call, CALL, &what);
                        let method = call["call"].as_str().expect("a call names its method");
                        play.call(&what, method, call)
                    })
                })
                .collect();
            running
                .into_iter()
                .map(|run| run.join().unwrap_or_else(|e| std::panic::resume_unwind(e)))
                .collect()
        });
        self.vars.extend(captured.into_iter().flatten());
    }

    /// Every file named `name` beneath the daemon's base checkouts, at least one, holds each
    /// text of `contains` and none of `lacks`.
    fn bases(&self, what: &str, bases: &Value) {
        let bases = object(bases, &["name", "contains", "lacks"], what);
        let name = bases["name"].as_str().unwrap();
        let found = files_beneath(&self.state.join("_b"), |file| file == name);
        assert!(!found.is_empty(), "{what}: no base checkout holds {name}");
        let texts = |key: &str| -> Vec<String> {
            bases
                .get(key)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .map(|text| text.as_str().unwrap().to_owned())
                .collect()
        };
        for file in found {
            let text = std::fs::read_to_string(&file).unwrap();
            for wanted in texts("contains") {
                assert!(
                    text.contains(&wanted),
                    "{what}: {} lacks {wanted:?}",
                    file.display()
                );
            }
            for unwanted in texts("lacks") {
                assert!(
                    !text.contains(&unwanted),
                    "{what}: {} holds {unwanted:?}",
                    file.display()
                );
            }
        }
    }

    /// One call through the dispatcher, retried while its backend loads. Returns what it
    /// captured.
    fn call(&self, what: &str, method: &str, step: &Map<String, Value>) -> Vec<(String, Value)> {
        let params = self.substitute(step.get("params").unwrap_or(&Value::Null));
        let deadline = Instant::now() + LOAD;
        let outcome = loop {
            let outcome = dispatch(
                &*self.world.registry,
                &cx(),
                CONNECTION,
                method,
                params.clone(),
            );
            let loading = outcome.as_ref().is_ok_and(|answer| {
                answer["coverage"]["gaps"]
                    .as_array()
                    .is_some_and(|gaps| gaps.iter().any(|gap| gap["reason"] == "backend_loading"))
            });
            if !loading || Instant::now() > deadline {
                break outcome;
            }
            std::thread::sleep(Duration::from_millis(500));
        };
        let answer = match (outcome, step.get("error")) {
            (Ok(answer), None) => answer,
            (Err(error), Some(expected)) => {
                let data = serde_json::to_value(&error.data).unwrap();
                let expected = self.substitute(expected);
                if let Err(why) = matches(&expected, &data, "error") {
                    panic!("{what}: {method} {params}: {why}\nerror: {data}");
                }
                return Vec::new();
            }
            (Ok(answer), Some(_)) => panic!("{what}: {method} {params}: answered {answer}"),
            (Err(error), None) => panic!("{what}: {method} {params}: {error:?}"),
        };
        if let Some(expected) = step.get("expect") {
            let expected = self.substitute(expected);
            // A known bug: the step expects the correct answer, which the daemon does not
            // give yet. It passes while the answer is wrong and fails once it is right, so
            // the marker is removed with the fix.
            match (matches(&expected, &answer, ""), step.get("known_bug")) {
                (Ok(()), None) => {}
                (Err(why), None) => panic!("{what}: {method} {params}: {why}\nanswer: {answer}"),
                (Err(why), Some(bug)) => eprintln!("{what}: known bug {bug}: {why}"),
                (Ok(()), Some(bug)) => {
                    panic!("{what}: answered correctly, so remove its known_bug {bug}")
                }
            }
        }
        step.get("capture")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .map(|(name, pointer)| {
                let value = answer
                    .pointer(pointer.as_str().unwrap())
                    .unwrap_or_else(|| panic!("{what}: nothing at {pointer} in {answer}"));
                (name.clone(), value.clone())
            })
            .collect()
    }

    /// Where the view of a checkout's workspace was placed and what it was: on a shared base
    /// or its own checkout, under the same sharing key and input fingerprint as other
    /// checkouts' or not, its project's anchor, whether its inputs differ from its base, its
    /// settings table, and how many workers were started under its sharing key.
    fn placement(&self, what: &str, placement: &Value) {
        let placement = object(
            placement,
            &[
                "of",
                "shared",
                "key_as",
                "key_not_as",
                "inputs_as",
                "inputs_not_as",
                "anchor",
                "inputs_changed",
                "settings",
                "started",
            ],
            what,
        );
        let placed = |name: &str| -> (ViewSpec, Placement) {
            let workspace = self
                .vars
                .get(name)
                .unwrap_or_else(|| panic!("{what}: {name} is not open"))
                .clone();
            let workspace: WorkspaceIdStr = serde_json::from_value(workspace).unwrap();
            self.world.placed(workspace.0)
        };
        // A checkout's name, or a list of them.
        let names = |value: &Value| -> Vec<String> {
            match value {
                Value::Array(names) => names
                    .iter()
                    .map(|name| name.as_str().unwrap().to_owned())
                    .collect(),
                name => vec![name.as_str().unwrap().to_owned()],
            }
        };
        let (spec, of) = placed(placement["of"].as_str().unwrap());
        if let Some(shared) = placement.get("shared") {
            assert_eq!(
                matches!(of.checkout, CheckoutChoice::SharedBase(_)),
                shared.as_bool().unwrap(),
                "{what}: placed {of:?}"
            );
        }
        for other in placement.get("key_as").map(names).into_iter().flatten() {
            assert_eq!(
                of.sharing_key,
                placed(&other).1.sharing_key,
                "{what}: {other}"
            );
        }
        for other in placement.get("key_not_as").map(names).into_iter().flatten() {
            assert_ne!(
                of.sharing_key,
                placed(&other).1.sharing_key,
                "{what}: {other}"
            );
        }
        for other in placement.get("inputs_as").map(names).into_iter().flatten() {
            assert_eq!(spec.inputs, placed(&other).0.inputs, "{what}: {other}");
        }
        for other in placement
            .get("inputs_not_as")
            .map(names)
            .into_iter()
            .flatten()
        {
            assert_ne!(spec.inputs, placed(&other).0.inputs, "{what}: {other}");
        }
        if let Some(anchor) = placement.get("anchor") {
            let found = spec.project.anchor.as_ref().map(|path| path.as_str());
            assert_eq!(found, anchor.as_str(), "{what}: anchor");
        }
        if let Some(changed) = placement.get("inputs_changed") {
            assert_eq!(
                spec.base.as_ref().map(|base| base.inputs_changed),
                Some(changed.as_bool().unwrap()),
                "{what}: inputs_changed"
            );
        }
        if let Some(expected) = placement.get("settings") {
            let found = setting_json(&spec.settings);
            if let Err(why) = matches(expected, &found, "settings") {
                panic!("{what}: {why}");
            }
        }
        if let Some(started) = placement.get("started") {
            let count = self
                .world
                .plugin
                .started
                .lock()
                .unwrap()
                .iter()
                .filter(|key| **key == of.sharing_key)
                .count();
            assert_eq!(
                count as u64,
                started.as_u64().unwrap(),
                "{what}: workers started under {:?}",
                of.sharing_key
            );
        }
    }
}

/// A settings table as JSON, for matching.
fn setting_json(value: &SettingValue) -> Value {
    match value {
        SettingValue::String(text) | SettingValue::Datetime(text) => Value::String(text.clone()),
        SettingValue::Integer(n) => Value::from(*n),
        SettingValue::Float(n) => Value::from(*n),
        SettingValue::Boolean(b) => Value::Bool(*b),
        SettingValue::Array(items) => Value::Array(items.iter().map(setting_json).collect()),
        SettingValue::Table(table) => Value::Object(
            table
                .iter()
                .map(|(key, value)| (key.clone(), setting_json(value)))
                .collect(),
        ),
    }
}

/// Every file beneath `root` whose name `wanted` accepts; none when `root` does not exist.
fn files_beneath(root: &Path, wanted: impl Fn(&str) -> bool) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                pending.push(entry.path());
            } else if wanted(&entry.file_name().to_string_lossy()) {
                found.push(entry.path());
            }
        }
    }
    found
}

/// Whether `actual` is what `expected` describes, or where it is not:
///
/// - an object matches when each of its keys matches the actual's, which may have more;
/// - an array matches an array of the same length, item by item;
/// - `{"$unordered": [...]}` matches an array holding a match for each item, in any order;
/// - `{"$select": pattern, "$are": [...]}` matches an array whose items matching `pattern`
///   are, in any order, those of `$are`;
/// - `{"$in": [...]}` matches any one of its values;
/// - `{"$contains": text}` matches a string holding `text`, or each of a list of texts;
/// - `{"$starts": text}` matches a string beginning with `text`;
/// - `{"$above": n}` matches a whole number greater than `n`, either written as a number or
///   as a decimal string, as a revision's sequence is;
/// - `"$any"` matches anything, and `"$$text"` the string `$text`;
/// - anything else matches only itself.
fn matches(expected: &Value, actual: &Value, at: &str) -> Result<(), String> {
    match expected {
        Value::String(text) if text == "$any" => Ok(()),
        Value::String(text) if text.starts_with("$$") => {
            same(&Value::String(text[1..].to_owned()), actual, at)
        }
        Value::Object(map) if map.contains_key("$unordered") => {
            unordered(map["$unordered"].as_array().unwrap(), actual, at)
        }
        Value::Object(map) if map.contains_key("$select") => {
            let items = actual
                .as_array()
                .ok_or_else(|| format!("{at}: {actual} is not a list"))?;
            let selected: Vec<Value> = items
                .iter()
                .filter(|item| matches(&map["$select"], item, at).is_ok())
                .cloned()
                .collect();
            unordered(map["$are"].as_array().unwrap(), &Value::Array(selected), at)
        }
        Value::Object(map) if map.contains_key("$contains") => {
            let found = actual
                .as_str()
                .ok_or_else(|| format!("{at}: {actual} is not text"))?;
            let texts = match &map["$contains"] {
                Value::Array(texts) => texts.iter().collect(),
                text => vec![text],
            };
            match texts
                .iter()
                .find(|text| !found.contains(text.as_str().unwrap()))
            {
                None => Ok(()),
                Some(text) => Err(format!("{at}: {actual} does not hold {text}")),
            }
        }
        Value::Object(map) if map.contains_key("$starts") => {
            let found = actual
                .as_str()
                .ok_or_else(|| format!("{at}: {actual} is not text"))?;
            if found.starts_with(map["$starts"].as_str().unwrap()) {
                Ok(())
            } else {
                Err(format!("{at}: {actual} does not start {}", map["$starts"]))
            }
        }
        Value::Object(map) if map.contains_key("$above") => {
            let number = |value: &Value| match value {
                Value::String(text) => text.parse::<u64>().ok(),
                other => other.as_u64(),
            };
            let bound = number(&map["$above"]).expect("$above takes a whole number");
            match number(actual) {
                Some(n) if n > bound => Ok(()),
                _ => Err(format!("{at}: {actual} is not above {bound}")),
            }
        }
        Value::Object(map) if map.contains_key("$in") => {
            if map["$in"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| matches(v, actual, at).is_ok())
            {
                Ok(())
            } else {
                Err(format!("{at}: {actual} is none of {}", map["$in"]))
            }
        }
        Value::Object(map) => {
            let found = actual
                .as_object()
                .ok_or_else(|| format!("{at}: {actual} is not an object"))?;
            for (key, value) in map {
                let inner = format!("{at}/{key}");
                matches(value, found.get(key).unwrap_or(&Value::Null), &inner)?;
            }
            Ok(())
        }
        Value::Array(items) => {
            let found = actual
                .as_array()
                .ok_or_else(|| format!("{at}: {actual} is not a list"))?;
            if found.len() != items.len() {
                return Err(format!(
                    "{at}: {} items, expected {}: {actual}",
                    found.len(),
                    items.len()
                ));
            }
            for (n, (item, found)) in items.iter().zip(found).enumerate() {
                matches(item, found, &format!("{at}/{n}"))?;
            }
            Ok(())
        }
        other => same(other, actual, at),
    }
}

fn same(expected: &Value, actual: &Value, at: &str) -> Result<(), String> {
    if expected == actual {
        Ok(())
    } else {
        Err(format!("{at}: {actual}, expected {expected}"))
    }
}

fn unordered(items: &[Value], actual: &Value, at: &str) -> Result<(), String> {
    let found = actual
        .as_array()
        .ok_or_else(|| format!("{at}: {actual} is not a list"))?;
    if found.len() != items.len() {
        return Err(format!(
            "{at}: {} items, expected {}: {actual}",
            found.len(),
            items.len()
        ));
    }
    let mut left: Vec<&Value> = found.iter().collect();
    for item in items {
        let Some(n) = left.iter().position(|f| matches(item, f, at).is_ok()) else {
            return Err(format!("{at}: nothing matches {item} in {actual}"));
        };
        left.remove(n);
    }
    Ok(())
}

/// Plays every scenario of `language` on `world`, at once, each in its own directory.
fn play_all(language: &str, scratch: &Scratch, compose: impl Fn(&Path, bool) -> World + Sync) {
    let dir = scenarios_dir().join(language);
    let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect();
    files.sort();
    assert!(!files.is_empty(), "no scenarios in {}", dir.display());
    let shared = compose(&scratch.join("daemon"), true);
    std::thread::scope(|scope| {
        let mut running = Vec::new();
        for file in &files {
            let name = file.file_stem().unwrap().to_string_lossy().into_owned();
            let compose = &compose;
            let shared = &shared;
            running.push((
                name.clone(),
                scope.spawn(move || {
                    let scenario: Value =
                        serde_json::from_str(&std::fs::read_to_string(file).unwrap())
                            .unwrap_or_else(|e| panic!("{name}: {e}"));
                    let map = object(
                        &scenario,
                        &["about", "own_daemon", "servers", "checkouts", "steps"],
                        &name,
                    );
                    let root = scratch.join(&name);
                    let flag = |key: &str| map.get(key).map(|on| on.as_bool().unwrap());
                    // A daemon that starts no server is always one of its own.
                    let servers = flag("servers").unwrap_or(true);
                    let own = (flag("own_daemon").unwrap_or(false) || !servers)
                        .then(|| compose(&root.join("daemon"), servers));
                    let state = if own.is_some() {
                        root.join("daemon")
                    } else {
                        scratch.join("daemon")
                    };
                    let mut play = Play {
                        name: name.clone(),
                        world: own.as_ref().unwrap_or(shared),
                        root,
                        state,
                        vars: BTreeMap::new(),
                    };
                    play.checkouts(map["checkouts"].as_object().expect("checkouts"));
                    for (n, step) in map["steps"].as_array().expect("steps").iter().enumerate() {
                        play.step(n, step);
                    }
                    eprintln!("scenario {language}/{name} ... ok");
                }),
            ));
        }
        let failed: Vec<String> = running
            .into_iter()
            .filter_map(|(name, run)| run.join().is_err().then_some(name))
            .collect();
        assert!(failed.is_empty(), "scenarios failed: {failed:?}");
    });
}

/// A daemon of `plugin` keeping its state in `state`; with `servers` false its plugin starts
/// no server, so where it places each view is observed without running one.
fn with_primary(plugin: Arc<dyn LanguagePlugin>, state: &Path, servers: bool) -> World {
    with_plugins(plugin, Vec::new(), state, servers)
}

/// As [`with_primary`], with `others` composed beside the recorded plugin.
fn with_plugins(
    plugin: Arc<dyn LanguagePlugin>,
    others: Vec<Arc<dyn LanguagePlugin>>,
    state: &Path,
    servers: bool,
) -> World {
    std::fs::create_dir_all(state).unwrap();
    World::with_primary(state, servers, plugin, others)
}

#[test]
fn go_scenarios() {
    on_one_root("scenarios-go", |scratch| {
        play_all("go", scratch, |state, servers| {
            with_primary(Arc::new(GoPlugin::new(state.join("logs"))), state, servers)
        });
    });
}

#[test]
fn typescript_scenarios() {
    on_one_root("scenarios-typescript", |scratch| {
        play_all("typescript", scratch, |state, servers| {
            with_primary(
                Arc::new(TypeScriptPlugin::new(state.join("logs"))),
                state,
                servers,
            )
        });
    });
}

#[test]
fn csharp_scenarios() {
    on_one_root("scenarios-csharp", |scratch| {
        play_all("csharp", scratch, |state, servers| {
            with_primary(
                Arc::new(CSharpPlugin::new(state.join("logs"))),
                state,
                servers,
            )
        });
    });
}

/// One daemon holding every plugin, as the real one does, for checkouts of several
/// languages. The C# plugin is the recorded one, so `placement` observes its views; the others
/// are observed through `semantic.workers`.
#[test]
fn mixed_scenarios() {
    on_one_root("scenarios-mixed", |scratch| {
        play_all("mixed", scratch, |state, servers| {
            with_plugins(
                Arc::new(CSharpPlugin::new(state.join("logs"))),
                vec![
                    Arc::new(GoPlugin::new(state.join("logs"))),
                    Arc::new(TypeScriptPlugin::new(state.join("logs"))),
                    Arc::new(MarkdownPlugin),
                ],
                state,
                servers,
            )
        });
    });
}

/// Markdown beside the code it names: the Markdown plugin, recorded, and the Go plugin.
#[test]
fn markdown_scenarios() {
    on_one_root("scenarios-markdown", |scratch| {
        play_all("markdown", scratch, |state, servers| {
            with_plugins(
                Arc::new(MarkdownPlugin),
                vec![Arc::new(GoPlugin::new(state.join("logs")))],
                state,
                servers,
            )
        });
    });
}

/// C++ has no language server, so its daemon holds the plugin alone.
#[test]
fn cpp_scenarios() {
    on_one_root("scenarios-cpp", |scratch| {
        play_all("cpp", scratch, |state, servers| {
            with_primary(Arc::new(CppPlugin), state, servers)
        });
    });
}

#[test]
fn a_pattern_matches_what_it_describes_and_names_where_it_does_not() {
    use serde_json::json;
    let answer = json!({"a": 1, "b": [{"k": "x", "n": 1}, {"k": "y", "n": 2}], "c": "$d"});
    assert!(matches(&json!({"a": 1}), &answer, "").is_ok());
    assert!(
        matches(&json!({"a": 2}), &answer, "")
            .unwrap_err()
            .contains("/a")
    );
    assert!(
        matches(&json!({"b": [{"k": "x"}]}), &answer, "").is_err(),
        "a list is all of it"
    );
    assert!(
        matches(
            &json!({"b": {"$unordered": [{"k": "y"}, {"k": "x"}]}}),
            &answer,
            ""
        )
        .is_ok()
    );
    assert!(
        matches(
            &json!({"b": {"$unordered": [{"k": "y"}, {"k": "y"}]}}),
            &answer,
            ""
        )
        .is_err()
    );
    let selected = json!({"b": {"$select": {"k": "y"}, "$are": [{"n": 2}]}});
    assert!(matches(&selected, &answer, "").is_ok());
    let none = json!({"b": {"$select": {"k": {"$in": ["z"]}}, "$are": []}});
    assert!(matches(&none, &answer, "").is_ok());
    assert!(
        matches(
            &json!({"b": {"$select": {"k": "x"}, "$are": []}}),
            &answer,
            ""
        )
        .is_err()
    );
    assert!(matches(&json!({"c": "$$d", "z": "$any"}), &answer, "").is_ok());
    assert!(
        matches(&json!({"z": 1}), &answer, "").is_err(),
        "a missing key is null"
    );
    let text = json!("not enough arguments in call");
    assert!(matches(&json!({"$contains": "arguments"}), &text, "").is_ok());
    assert!(matches(&json!({"$contains": ["not", "call"]}), &text, "").is_ok());
    assert!(
        matches(&json!({"$contains": ["not", "many"]}), &text, "").is_err(),
        "each text is held"
    );
    assert!(matches(&json!({"$contains": "1"}), &json!(1), "").is_err());
    assert!(matches(&json!({"$starts": "not enough"}), &text, "").is_ok());
    assert!(matches(&json!({"$starts": "enough"}), &text, "").is_err());
    assert!(matches(&json!({"$above": "41"}), &json!("42"), "").is_ok());
    assert!(matches(&json!({"$above": 41}), &json!(42), "").is_ok());
    assert!(matches(&json!({"$above": "42"}), &json!("42"), "").is_err());
    assert!(matches(&json!({"$above": "100"}), &json!("99"), "").is_err());
}
