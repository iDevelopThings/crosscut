//! The compact rendering of every MCP tool's response, held to the rule in `compact`'s
//! module doc: it drops only what another shown field says.
//!
//! A reader here parses the compact text back into values, and each response fixture, less
//! exactly the drops the module doc lists, each applied by a named rule below, must equal
//! what it reads, leaf by leaf.

use std::collections::BTreeSet;
use std::path::Path;

use crosscut_mcp::compact;
use crosscut_protocol::{OperationVisitor, visit_operations};
use serde_json::{Map, Value, json};

fn fixture(name: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../protocol/fixtures")
        .join(format!("{name}.json"));
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("no wire fixture {}: {e}", path.display()));
    serde_json::from_str(&text).unwrap()
}

struct Methods(Vec<&'static str>);

impl OperationVisitor for Methods {
    fn operation<Request, Response>(&mut self, method: &'static str, _: &'static str)
    where
        Request: schemars::JsonSchema + 'static,
        Response: schemars::JsonSchema + 'static,
    {
        self.0.push(method);
    }
}

fn methods() -> Vec<&'static str> {
    let mut methods = Methods(Vec::new());
    visit_operations(&mut methods);
    methods.0
}

#[test]
fn every_tool_has_exactly_one_compact_shape() {
    let tools: BTreeSet<&str> = methods().into_iter().collect();
    let shapes: Vec<&str> = compact::SHAPES.iter().map(|s| s.method).collect();
    let unique: BTreeSet<&str> = shapes.iter().copied().collect();
    assert_eq!(unique.len(), shapes.len(), "a shape is listed twice");
    assert_eq!(
        unique, tools,
        "each MCP tool needs a shape in compact::SHAPES, and only they"
    );
}

// The reader.

struct Line<'a> {
    indent: usize,
    text: &'a str,
}

fn lines(text: &str) -> Vec<Line<'_>> {
    text.lines()
        .map(|line| {
            let text = line.trim_start_matches(' ');
            Line {
                indent: line.len() - text.len(),
                text,
            }
        })
        .collect()
}

/// Splits a row or a `k=v` line on the spaces outside JSON strings.
fn tokens(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let (mut start, mut quoted, mut escaped) = (None, false, false);
    for (i, c) in text.char_indices() {
        if quoted {
            match (escaped, c) {
                (true, _) => escaped = false,
                (false, '\\') => escaped = true,
                (false, '"') => quoted = false,
                _ => {}
            }
            continue;
        }
        match c {
            ' ' => {
                if let Some(s) = start.take() {
                    out.push(&text[s..i]);
                }
            }
            '"' => {
                quoted = true;
                start.get_or_insert(i);
            }
            _ => {
                start.get_or_insert(i);
            }
        }
    }
    if let Some(s) = start {
        out.push(&text[s..]);
    }
    out
}

/// A cell, or `None` for `-`, a field the element does not have.
fn cell(token: &str) -> Option<Value> {
    Some(match token {
        "-" => return None,
        "[]" => json!([]),
        "{}" => json!({}),
        quoted if quoted.starts_with('"') => serde_json::from_str(quoted).unwrap(),
        reference
            if reference.starts_with('#')
                && reference.len() > 1
                && reference[1..].bytes().all(|b| b.is_ascii_digit()) =>
        {
            json!({"$ref": reference[1..].parse::<u64>().unwrap()})
        }
        bare => Value::String(bare.to_owned()),
    })
}

/// The value of a `key: value` line.
fn value(rest: &str) -> Value {
    if rest.starts_with('"') {
        return serde_json::from_str(rest).unwrap();
    }
    if rest.starts_with(['{', '[']) {
        return serde_json::from_str(rest).unwrap();
    }
    let pairs: Option<Vec<(&str, &str)>> = tokens(rest)
        .into_iter()
        .map(|token| {
            token
                .split_once('=')
                .filter(|(k, _)| !k.is_empty() && !k.contains('"'))
        })
        .collect();
    match pairs {
        Some(pairs) if !pairs.is_empty() => {
            let mut object = Map::new();
            for (key, text) in pairs {
                if let Some(v) = cell(text) {
                    object.insert(key.to_owned(), v);
                }
            }
            Value::Object(object)
        }
        _ => cell(rest).unwrap_or_else(|| Value::String(rest.to_owned())),
    }
}

/// Sets `value` at a dotted column in a row: the field itself, beside its own fields, is
/// their `at`.
fn put(row: &mut Map<String, Value>, column: &str, value: Value) {
    match column.split_once('.') {
        None => match row.get_mut(column) {
            Some(Value::Object(fields)) => {
                fields.insert("at".to_owned(), value);
            }
            _ => {
                row.insert(column.to_owned(), value);
            }
        },
        Some((head, rest)) => {
            let entry = row.entry(head).or_insert_with(|| json!({}));
            if !entry.is_object() {
                *entry = json!({"at": entry.clone()});
            }
            put(entry.as_object_mut().unwrap(), rest, value);
        }
    }
}

/// The header of a table: its row count, its columns, whether its rows are grouped by file
/// and by symbol (with the symbol line's columns) and its names nested, and the cells said
/// once for every row.
struct Header<'a> {
    count: usize,
    columns: Vec<&'a str>,
    by_file: bool,
    by_symbol: Option<Vec<&'a str>>,
    nested: bool,
    all: Vec<(&'a str, &'a str)>,
}

fn header(rest: &str) -> Option<Header<'_>> {
    let (count, columns) = rest.split_once("  (cols: ")?;
    let (columns, rest) = columns.split_once(')')?;
    // Rule: `all: k=v …` is a cell every row has.
    let (how, all) = match rest.split_once("  all: ") {
        Some((how, all)) => (how, all),
        None => (rest, ""),
    };
    let how: Vec<&str> = match how.strip_prefix("  ") {
        Some(how) => how.split(", ").collect(),
        None if how.is_empty() => Vec::new(),
        None => return None,
    };
    let mut by_symbol = None;
    for h in &how {
        if let Some(own) = h
            .strip_prefix("by symbol (")
            .and_then(|o| o.strip_suffix(')'))
        {
            by_symbol = Some(own.split(' ').collect());
        } else {
            assert!(["by file", "names nested"].contains(h), "{how:?}");
        }
    }
    let all = tokens(all)
        .into_iter()
        .map(|pair| pair.split_once('=').expect("all: k=v"))
        .collect();
    Some(Header {
        count: count.parse().ok()?,
        columns: columns.split(' ').collect(),
        by_file: how.contains(&"by file"),
        by_symbol,
        nested: how.contains(&"names nested"),
        all,
    })
    .inspect(|h| {
        assert!(!h.nested || h.by_file, "names nest only by file");
        assert!(
            h.by_symbol.is_none() || h.by_file,
            "rows go by symbol only by file"
        );
    })
}

/// Puts each of `columns`' cells of a line in `row`: a place in the file `:place`.
fn put_cells(
    row: &mut Map<String, Value>,
    columns: &[&str],
    cells: &[&str],
    file: Option<&str>,
    mut name: impl FnMut(&str, Value) -> Value,
) {
    for (column, token) in columns.iter().zip(cells) {
        let token = match (file, token.strip_prefix(':')) {
            (Some(path), Some(place)) => format!("{path}:{place}"),
            _ => (*token).to_owned(),
        };
        if let Some(v) = cell(&token) {
            put(row, column, name(column, v));
        }
    }
}

fn table(lines: &[Line], at: &mut usize, indent: usize, header: &Header) -> Vec<Value> {
    let columns = &header.columns;
    let base = indent
        + if header.by_file { 4 } else { 2 }
        + if header.by_symbol.is_some() { 2 } else { 0 };
    let mut rows = Vec::new();
    let mut file: Option<String> = None;
    let mut symbol = Map::new();
    let mut open: Vec<String> = Vec::new();
    while *at < lines.len() && lines[*at].indent >= indent + 2 && !lines[*at].text.is_empty() {
        let Line {
            indent: here,
            text: line,
        } = lines[*at];
        *at += 1;
        // Rule: a table `by file` has a path line, then the rows of that file, whose places
        // in it are `:place`.
        if header.by_file && here == indent + 2 {
            file = match cell(line) {
                Some(Value::String(path)) => Some(path),
                other => panic!("a path line: {other:?}"),
            };
            open.clear();
            continue;
        }
        // Rule: a table `by symbol` has a line of the symbol's cells, then its rows.
        if let Some(own) = &header.by_symbol
            && here == indent + 4
        {
            let cells = tokens(line);
            assert_eq!(cells.len(), own.len(), "a symbol line of {own:?}: {line}");
            symbol = Map::new();
            put_cells(&mut symbol, own, &cells, file.as_deref(), |_, v| v);
            continue;
        }
        assert!(
            here >= base && (here - base).is_multiple_of(2),
            "a row at {here}: {line}"
        );
        let depth = (here - base) / 2;
        assert!(
            header.nested || depth == 0,
            "an indented row in {columns:?}: {line}"
        );
        let mut row = symbol.clone();
        for (column, text) in &header.all {
            if let Some(v) = cell(text) {
                put(&mut row, column, v);
            }
        }
        let mut count = 1;
        if line != "-" {
            let mut cells = tokens(line);
            // Rule: `×n` after a row's cells is n identical rows.
            if cells.len() == columns.len() + 1
                && let Some(n) = cells.last().and_then(|c| c.strip_prefix('×'))
            {
                count = n.parse().expect("a count");
                cells.pop();
            }
            assert_eq!(cells.len(), columns.len(), "a row of {columns:?}: {line}");
            put_cells(&mut row, columns, &cells, file.as_deref(), |column, v| {
                // Rule: with names nested, a row's name below another continues it after a `.`.
                if header.nested
                    && column == "qualified_name"
                    && let Value::String(name) = &v
                {
                    open.truncate(depth);
                    let full = match open.last() {
                        Some(parent) => format!("{parent}.{name}"),
                        None => name.clone(),
                    };
                    open.push(full.clone());
                    return Value::String(full);
                }
                v
            });
        }
        if *at < lines.len() && lines[*at].indent == here + 2 && !header.nested {
            row.extend(block(lines, at, here + 2));
        }
        for _ in 0..count {
            rows.push(Value::Object(row.clone()));
        }
    }
    rows
}

fn block(lines: &[Line], at: &mut usize, indent: usize) -> Map<String, Value> {
    let mut map = Map::new();
    while *at < lines.len() && lines[*at].indent == indent && !lines[*at].text.is_empty() {
        let line = lines[*at].text;
        *at += 1;
        let (key, rest) = line.split_once(':').unwrap_or((line, ""));
        let rest = rest.strip_prefix(' ').unwrap_or(rest);
        let deeper = *at < lines.len() && lines[*at].indent > indent && !lines[*at].text.is_empty();
        let read = if key == "coverage" {
            let gaps = if deeper {
                block(lines, at, indent + 2).remove("gaps").unwrap()
            } else {
                json!([])
            };
            json!({"complete": (rest == "complete").to_string(), "gaps": gaps})
        } else if let Some(chomp) = rest.strip_prefix('|') {
            let mut text = Vec::new();
            while *at < lines.len()
                && (lines[*at].indent >= indent + 2 || lines[*at].text.is_empty())
            {
                let line = &lines[*at];
                text.push(if line.text.is_empty() {
                    String::new()
                } else {
                    format!("{}{}", " ".repeat(line.indent - indent - 2), line.text)
                });
                *at += 1;
            }
            let trailing = text.iter().rev().take_while(|l| l.is_empty()).count();
            text.truncate(text.len() - trailing);
            let mut joined = text.join("\n");
            match chomp {
                "-" => {}
                "" => joined.push('\n'),
                _ => joined.push_str(&"\n".repeat(trailing + 1)),
            }
            Value::String(joined)
        } else if let Some(header) = header(rest) {
            let rows = table(lines, at, indent, &header);
            assert_eq!(rows.len(), header.count, "{key}: {} rows", header.count);
            Value::Array(rows)
        } else if deeper && rest.bytes().all(|b| b.is_ascii_digit()) && !rest.is_empty() {
            // One element a line: a string, an array, or an element of tables alone.
            let mut items = Vec::new();
            while *at < lines.len() && lines[*at].indent == indent + 2 {
                let line = lines[*at].text;
                *at += 1;
                if line == "-" {
                    items.push(Value::Object(block(lines, at, indent + 4)));
                    continue;
                }
                let cells: Vec<Value> = tokens(line).into_iter().filter_map(cell).collect();
                items.push(match (cells.len(), cells.first()) {
                    (1, Some(Value::Array(_))) | (2.., _) => match cells.as_slice() {
                        [Value::Array(inner)] => Value::Array(inner.clone()),
                        _ => Value::Array(cells),
                    },
                    _ => cells.into_iter().next().unwrap(),
                });
            }
            assert_eq!(items.len().to_string(), rest, "{key}: {rest} items");
            Value::Array(items)
        } else if rest.is_empty() && deeper {
            Value::Object(block(lines, at, indent + 2))
        } else {
            value(rest)
        };
        map.insert(key.to_owned(), read);
    }
    map
}

/// Puts each `#n` back as the row of `refs` it names.
fn resolve(value: &mut Value, refs: &[Value]) {
    match value {
        Value::Object(map) => {
            if let Some(n) = map.get("$ref").and_then(Value::as_u64) {
                let mut row = refs[n as usize - 1].clone();
                row.as_object_mut().unwrap().remove("ref");
                *value = row;
                return;
            }
            map.values_mut().for_each(|v| resolve(v, refs));
        }
        Value::Array(items) => items.iter_mut().for_each(|v| resolve(v, refs)),
        _ => {}
    }
}

/// The compact text read back.
fn read(text: &str) -> Value {
    let lines = lines(text);
    let mut at = 0;
    let mut map = block(&lines, &mut at, 0);
    assert_eq!(at, lines.len(), "unread from line {}:\n{text}", at + 1);
    let refs = match map.remove("refs") {
        Some(Value::Array(refs)) => refs,
        _ => Vec::new(),
    };
    for (n, row) in refs.iter().enumerate() {
        assert_eq!(
            row["ref"],
            json!({"$ref": n + 1}),
            "refs are numbered in order"
        );
    }
    // Rule: `resolve_with` is the `hint:` line naming each operation's tool.
    if let Some(Value::String(hint)) = map.remove("hint") {
        let tools: Vec<Value> = hint
            .split(|c: char| !(c.is_alphanumeric() || c == '_'))
            .filter_map(|word| word.strip_prefix("semantic_"))
            .map(|operation| Value::String(format!("semantic.{operation}")))
            .collect();
        map.insert("resolve_with".into(), Value::Array(tools));
    }
    let mut value = Value::Object(map);
    resolve(&mut value, &refs);
    value
}

// The fixture, less the drops the module doc lists, each by its own rule.

fn is_symbol(value: &Value) -> bool {
    value.get("handle").is_some_and(Value::is_string) && value.get("qualified_name").is_some()
}

fn is_bytes(value: Option<&Value>) -> bool {
    value
        .and_then(Value::as_object)
        .is_some_and(|o| o.len() == 2 && o.contains_key("start") && o.contains_key("end"))
}

/// Rule: a place in lines is one `at` field, `path:place`, and the byte ranges beside it,
/// its `lines` under a span over the same lines and a `line` it starts on go. Returns the
/// `at` and the fields it replaces.
fn rule_at(map: &Map<String, Value>) -> (Option<String>, Vec<&'static str>) {
    let mut used = Vec::new();
    let lines = |key: &str| {
        let v = map.get(key)?;
        Some((v["first"].as_u64()?, v["last"].as_u64()?))
    };
    let range = |(first, last): (u64, u64)| {
        if first == last {
            first.to_string()
        } else {
            format!("{first}-{last}")
        }
    };
    let line = map.get("line").and_then(Value::as_u64);
    let span = map.get("span").and_then(|s| {
        let p = |p: &Value| Some((p["line"].as_u64()?, p["column"].as_u64()?));
        Some((p(&s["start"])?, p(&s["end"])?))
    });
    let (place, first) = if let Some(((sl, sc), (el, ec))) = span {
        used.push("span");
        if lines("lines") == Some((sl, el)) {
            used.push("lines");
        }
        (Some(format!("{sl}:{sc}-{el}:{ec}")), Some(sl))
    } else if let Some(l) = lines("lines") {
        used.push("lines");
        (Some(range(l)), Some(l.0))
    } else if let Some(l) = lines("body_lines") {
        used.push("body_lines");
        (Some(range(l)), Some(l.0))
    } else if let Some(l) = line {
        used.push("line");
        (Some(l.to_string()), Some(l))
    } else {
        (None, None)
    };
    if place.is_some() {
        used.extend(
            ["range", "body", "name_range"]
                .into_iter()
                .filter(|k| is_bytes(map.get(*k))),
        );
        if line.is_some() && line == first {
            used.push("line");
        }
    }
    let path = map.get("path").and_then(Value::as_str);
    if path.is_some() {
        used.push("path");
    }
    let at = match (path, place) {
        (Some(path), Some(place)) => Some(format!("{path}:{place}")),
        (Some(path), None) => Some(path.to_owned()),
        (None, place) => place,
    };
    (at, used)
}

/// Rule: `name` goes when the `qualified_name` beside it is it or ends with it as a whole name.
fn rule_name(map: &Map<String, Value>) -> bool {
    let (Some(qualified), Some(name)) = (
        map.get("qualified_name").and_then(Value::as_str),
        map.get("name").and_then(Value::as_str),
    ) else {
        return false;
    };
    qualified == name
        || qualified.strip_suffix(name).is_some_and(|rest| {
            rest.ends_with(|c: char| !c.is_alphanumeric() && c != '_' && c != '$')
        })
}

/// Rule: `language` goes from a symbol or a place in a file.
fn rule_language(map: &Map<String, Value>) -> bool {
    map.contains_key("path")
        && ["handle", "line", "lines", "body_lines", "span"]
            .iter()
            .any(|k| map.contains_key(*k))
}

/// A leaf as the text writes it; `None` for a null, which the text leaves out.
fn expected(value: &Value, field: bool) -> Option<Value> {
    Some(match value {
        Value::Null => return None,
        Value::String(_) => value.clone(),
        Value::Number(_) | Value::Bool(_) => Value::String(value.to_string()),
        Value::Array(items) => {
            Value::Array(items.iter().filter_map(|i| expected(i, false)).collect())
        }
        Value::Object(map) => {
            let object = expected_object(map, true);
            // Rule: a field that is only a place is the place.
            match object.get("at") {
                Some(at) if field && object.len() == 1 => at.clone(),
                _ => Value::Object(object),
            }
        }
    })
}

/// The workspace the calls of the fixtures name.
const ASKED: &str = "ws_00000000000000000000000000002222";

fn expected_object(map: &Map<String, Value>, merge_own: bool) -> Map<String, Value> {
    if let (Some(Value::Bool(complete)), Some(Value::Array(gaps))) =
        (map.get("complete"), map.get("gaps"))
        && map.len() == 2
    {
        // Rule: coverage is complete or partial, and its gaps in full.
        return json!({"complete": complete.to_string(),
            "gaps": gaps.iter().filter_map(|g| expected(g, false)).collect::<Vec<_>>()})
        .as_object()
        .unwrap()
        .clone();
    }
    let (at, mut dropped) = rule_at(map);
    // Rule: a symbol's handle goes; its `at` or qualified name names it to a later call.
    if is_symbol(&Value::Object(map.clone())) {
        dropped.push("handle");
    }
    if rule_name(map) {
        dropped.push("name");
    }
    if rule_language(map) && map.get("language").is_some_and(Value::is_string) {
        dropped.push("language");
    }
    let mut out = Map::new();
    if let Some(at) = at {
        out.insert("at".to_owned(), Value::String(at));
    }
    for (key, value) in map {
        if dropped.contains(&key.as_str()) {
            continue;
        }
        // Rule: provenance is the json form's.
        if key == "provenance" && value.get("provider").is_some() {
            continue;
        }
        // Rule: a revision of the workspace the call named is its sequence.
        if let Some(revision) = value.as_object()
            && revision.len() == 2
            && revision.get("workspace_id") == Some(&json!(ASKED))
            && let Some(sequence) = revision.get("sequence")
        {
            out.insert(key.clone(), expected(sequence, true).unwrap());
            continue;
        }
        // Rule: a byte range with nothing in lines beside it is `start..end`.
        let leaf = if is_bytes(Some(value)) {
            Some(Value::String(format!(
                "{}..{}",
                value["start"], value["end"]
            )))
        } else {
            expected(value, true)
        };
        if let Some(leaf) = leaf {
            out.insert(key.clone(), leaf);
        }
    }
    // Rule: an element's own symbol joins it, less what it repeats; a field it holds with
    // another value stays under `symbol`.
    if merge_own
        && map.get("symbol").is_some_and(is_symbol)
        && let Some(Value::Object(own)) = out.remove("symbol")
    {
        let mut kept = Map::new();
        for (key, value) in own {
            match out.get(&key) {
                Some(same) if *same == value => {}
                Some(_) => {
                    kept.insert(key, value);
                }
                None => {
                    out.insert(key, value);
                }
            }
        }
        if !kept.is_empty() {
            out.insert("symbol".to_owned(), Value::Object(kept));
        }
    }
    out
}

/// The answer as the compact text must say it.
fn expected_answer(shape: &compact::Shape, value: &Value) -> Value {
    let map = value.as_object().unwrap();
    let mut out = expected_object(map, false);
    // Rule: what a client passes back whole stays exact JSON.
    for key in shape.verbatim {
        if let Some(raw) = map.get(*key) {
            out.insert((*key).to_owned(), raw.clone());
        }
    }
    Value::Object(out)
}

/// Splits a comma list cell into its items.
fn items(text: &str) -> Vec<Value> {
    if text == "[]" {
        return Vec::new();
    }
    let mut out = Vec::new();
    let (mut start, mut quoted, mut escaped) = (0, false, false);
    for (i, c) in text.char_indices() {
        match (quoted, escaped, c) {
            (true, true, _) => escaped = false,
            (true, false, '\\') => escaped = true,
            (_, false, '"') => quoted = !quoted,
            (false, _, ',') => {
                out.push(cell(&text[start..i]).unwrap());
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(cell(&text[start..]).unwrap());
    out
}

fn compare(path: &str, expected: &Value, actual: &Value, diffs: &mut Vec<String>) {
    match (expected, actual) {
        (Value::Object(e), Value::Object(a)) => {
            for key in e.keys().chain(a.keys()).collect::<BTreeSet<_>>() {
                let at = format!("{path}.{key}");
                match (e.get(key), a.get(key)) {
                    (Some(e), Some(a)) => compare(&at, e, a, diffs),
                    (Some(e), None) => diffs.push(format!("{at}: missing, expected {e}")),
                    (None, Some(a)) => diffs.push(format!("{at}: not in the answer, read {a}")),
                    (None, None) => {}
                }
            }
        }
        (Value::Array(e), Value::Array(a)) => {
            if e.len() != a.len() {
                diffs.push(format!("{path}: {} elements, read {}", e.len(), a.len()));
            }
            for (n, (e, a)) in e.iter().zip(a).enumerate() {
                compare(&format!("{path}[{n}]"), e, a, diffs);
            }
        }
        (Value::Array(_), Value::String(text)) => {
            compare(path, expected, &Value::Array(items(text)), diffs)
        }
        (e, a) if e == a => {}
        (e, a) => diffs.push(format!("{path}: expected {e}, read {a}")),
    }
}

/// Answers whose tables take every grouped form, which the small fixtures do not all reach:
/// columns said once, identical rows counted, matches by symbol, names nested.
#[test]
fn the_grouped_forms_read_back_as_the_answer() {
    let symbol = |name: &str, first: u64, last: u64| {
        json!({"qualified_name": name, "kind": "method", "handle": format!("h{name}"),
            "path": "src/widget.x", "lines": {"first": first, "last": last}})
    };
    let found = |line: u64, preview: &str, own: Option<Value>| {
        let mut m = json!({"path": "src/widget.x", "line": line, "preview": preview});
        if let Some(own) = own {
            m["symbol"] = own;
        }
        m
    };
    let edge = |site: u64, path: &str| {
        json!({"name": "TryParse", "kind": "calls", "confidence": "candidate", "path": path,
            "line": site})
    };
    let answers = [
        json!({"matches": [
            found(1, "// conflicts", None),
            found(3, "a.conflicts()", Some(symbol("Widget.render", 2, 9))),
            found(5, "b.conflicts()", Some(symbol("Widget.render", 2, 9))),
            found(7, "c.conflicts()", Some(symbol("Widget.render", 2, 9))),
            found(12, "d.conflicts()", Some(symbol("Widget.size", 11, 14))),
            found(13, "e.conflicts()", Some(symbol("Widget.size", 11, 14))),
        ]}),
        json!({"edges": [
            edge(13, "src/a.x"), edge(170, "src/b.x"), edge(170, "src/b.x"),
            edge(171, "src/b.x"), edge(9, "src/c.x"),
        ]}),
        json!({"symbols": [
            symbol("Widget", 1, 20), symbol("Widget.render", 2, 9),
            symbol("Widget.render.inner", 3, 4), symbol("Widget.size", 11, 14),
            symbol("Gadget", 21, 30),
        ]}),
    ];
    let shape = compact::shape("graph.search_text").unwrap();
    let mut forms = BTreeSet::new();
    for value in answers {
        let text = compact::render(shape, &value, Some(ASKED));
        for form in ["all: ", "×", "by symbol", "names nested", "by file"] {
            if text.contains(form) {
                forms.insert(form);
            }
        }
        let mut diffs = Vec::new();
        compare(
            "",
            &expected_answer(shape, &value),
            &read(&text),
            &mut diffs,
        );
        assert!(diffs.is_empty(), "{}\n{text}", diffs.join("\n"));
    }
    assert_eq!(forms.len(), 5, "every form is reached: {forms:?}");
}

fn compact_of(method: &str) -> (Value, String) {
    let shape = compact::shape(method).unwrap();
    let value = fixture(&format!("{}.response", method.replace('.', "_")));
    let text = compact::render(shape, &value, Some(ASKED));
    (value, text)
}

#[test]
fn compact_reads_back_as_each_response_fixture_less_only_the_listed_drops() {
    let mut failures = Vec::new();
    for method in methods() {
        let (value, text) = compact_of(method);
        let shape = compact::shape(method).unwrap();
        let mut diffs = Vec::new();
        compare(
            "",
            &expected_answer(shape, &value),
            &read(&text),
            &mut diffs,
        );
        if !diffs.is_empty() {
            failures.push(format!("{method}:\n  {}\n{text}", diffs.join("\n  ")));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Compact is smaller than the JSON a client showed before (`Value::to_string`). Run with
/// `CROSSCUT_SIZES=1` and `--nocapture` for the table of sizes.
#[test]
fn compact_is_smaller_than_the_json() {
    let mut table = String::from(
        "| Tool | pretty JSON | JSON | compact | of JSON |\n|---|---:|---:|---:|---:|\n",
    );
    for method in methods() {
        let (value, text) = compact_of(method);
        let json = value.to_string().len();
        let pretty = serde_json::to_string_pretty(&value).unwrap().len();
        table.push_str(&format!(
            "| {} | {pretty} | {json} | {} | {}% |\n",
            method.replace('.', "_"),
            text.len(),
            text.len() * 100 / json
        ));
        assert!(
            text.len() < json,
            "{method}: compact {} ≥ JSON {json}\n{text}",
            text.len()
        );
    }
    if std::env::var_os("CROSSCUT_SIZES").is_some() {
        println!("{table}");
    }
}

#[test]
fn a_compact_error_leads_with_its_code_and_fields_then_the_message() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../protocol/fixtures");
    let mut seen = 0;
    for entry in std::fs::read_dir(dir).unwrap() {
        let name = entry.unwrap().file_name().into_string().unwrap();
        let Some(stem) = name
            .strip_prefix("error_")
            .and_then(|n| n.strip_suffix(".json"))
        else {
            continue;
        };
        seen += 1;
        let error = fixture(&format!("error_{stem}"));
        let data = error["data"].as_object().unwrap();
        let message = error["message"].as_str().unwrap();
        let text = compact::render_error(&error["data"], message);
        let (first, rest) = text.split_once('\n').unwrap();
        let (second, rest) = rest.split_once('\n').unwrap();
        assert_eq!(second, message, "{stem}: {text}");
        // The first line is the code, then its fields as `k=v`; the rest is a block.
        let head = first.strip_prefix("error: ").unwrap();
        let (code, pairs) = head.split_once(' ').unwrap_or((head, ""));
        let mut actual = match value(pairs) {
            Value::Object(map) => map,
            _ if pairs.is_empty() => Map::new(),
            other => panic!("{stem}: {other}"),
        };
        actual.insert("code".to_owned(), Value::String(code.to_owned()));
        actual.extend(read(rest).as_object().unwrap().clone());
        // Each field under its own name: no location rule on an error.
        let mut wanted = Map::new();
        for (key, v) in data {
            if let Some(v) = expected(v, true) {
                wanted.insert(key.clone(), v);
            }
        }
        let mut diffs = Vec::new();
        compare(
            "",
            &Value::Object(wanted),
            &Value::Object(actual),
            &mut diffs,
        );
        assert!(diffs.is_empty(), "{stem}: {diffs:?}\n{text}");
    }
    assert!(seen > 10, "the error fixtures are where they were");
}

/// The hint is the answer's, said once at the end: an answer of several definitions, each with
/// several candidate edges, has one `hint:` line, and an answer naming nothing to resolve has
/// none.
#[test]
fn an_answer_of_several_definitions_with_candidates_has_one_hint_line() {
    let shape = compact::shape("graph.neighbors").unwrap();
    let mut value = fixture("graph_neighbors.response");
    let answer = value["answers"][0].clone();
    let candidates = answer["edges"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|edge| edge["confidence"] == "candidate")
        .count();
    assert!(
        candidates > 1,
        "the fixture's answer has several candidate edges"
    );
    value["answers"] = json!([answer.clone(), answer]);
    let text = compact::render(shape, &value, Some(ASKED));
    let hints: Vec<&str> = text.lines().filter(|line| line.contains("hint:")).collect();
    assert_eq!(hints.len(), 1, "{text}");
    assert_eq!(text.lines().last(), Some(hints[0]), "{text}");
    assert!(hints[0].starts_with("hint: "), "{text}");

    value.as_object_mut().unwrap().remove("resolve_with");
    assert!(!compact::render(shape, &value, Some(ASKED)).contains("hint:"));
}
