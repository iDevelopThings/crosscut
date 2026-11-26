//! The compact text an MCP tool returns by default: the same answer as the JSON, in the
//! fewest tokens a model can read it in.
//!
//! One generic renderer owns every rule, driven by the shape of the values rather than by
//! the tool:
//!
//! - An object is a block of `key: value` lines, nested blocks indented two spaces. One whose
//!   values are all scalars is one line of `key=value` pairs, such as `revision` and
//!   `provenance`; an empty one is `{}`. Coverage is `coverage: complete`, or
//!   `coverage: partial` with a table of its gaps, each in full. The cursor comes last.
//! - An array of objects is a table: `key: N  (cols: a b c)`, then one row per element with
//!   its cells separated by spaces, `-` where the element lacks a field. An array inside an
//!   element is a table under its row, or a comma-separated cell when it holds scalars; an
//!   empty one is `[]`. A multi-line string of an element is a block scalar under its row.
//!   An array of strings or of arrays is `key: N`, then one element a line.
//! - A string is bare unless it would read as something else. A cell is a JSON string when it
//!   is empty or `-`, holds a space, a quote or a control character, or starts with `#`, `{`
//!   or `[`; a `key: value` line quotes it when it is empty, has a space at either end, holds
//!   `=` or starts with `"`, `#`, `{` or `[`. A quoted string is JSON, so a backslash in it is
//!   doubled (`"C:\\Program Files\\x"`). A string that reads as a number or a bool is
//!   written as one: `"1"` and `1`, `"true"` and `true`, look alike.
//! - A multi-line string is a YAML block scalar (`|`, `|-` or `|+` keeps its last newline).
//! - Where a location is in lines, it is one `at` field: the path and its span
//!   (`path:line:column-line:column`), lines (`path:first-last`) or line, and its byte ranges
//!   go, since a model never passes them back. A byte range with nothing in lines beside it
//!   is `start..end`.
//! - A table whose rows each have a place in a file in one column, the first such, and two
//!   consecutive rows of the same file, is `by file`: a line of the path, then its rows
//!   indented under it, where each place in that file is `:place`. A cell that is a string
//!   starting with `:` is therefore quoted.
//! - A table by file with no tables under its rows has `names nested` when a row's qualified
//!   name continues that of a row above it in the same file after a `.`: the row is indented
//!   under it and writes only the rest (`Widget`, then `render` for `Widget.render`).
//! - A table by file whose rows joined their own symbol (a match's enclosing definition) is
//!   `by symbol (columns)` where that is shorter: a line of those columns, then the rows of
//!   that symbol indented under it, without them. Names do not nest then.
//! - A column with one value in every row of three or more is said once in the header,
//!   `all: k=v`, where that is shorter, unless every column would be. Consecutive identical
//!   rows with nothing under them are one row ending in `×n`. A cell starting with `×` is
//!   therefore quoted.
//!
//! - `resolve_with`, the operations that resolve what a graph answer matched by name, is one
//!   `hint:` line at the end naming each one's tool and where to call it.
//!
//! Compact drops what another field it shows already says, and handles:
//!
//! - a symbol's `handle`: a later call names the symbol by its `at` (path and first line) or
//!   its qualified name, which the row shows, and the json form keeps the handle;
//! - byte ranges (`range`, `body`, `name_range`) of a location given in lines;
//! - `lines` beside a `span` over the same lines, and `line` when it is the first line shown;
//! - `name` when the `qualified_name` beside it is it, or ends with it after a character that
//!   cannot be part of a name (`Widget.render` ends with `render`, `Widget.prerender` does
//!   not);
//! - `language` of a symbol or a place in a file: beside a `path` and a `handle`, `line`,
//!   `lines`, `body_lines` or `span`, since the path names the file it is of;
//! - a field of an element's own `symbol`, merged into the element's row, that the row
//!   already holds with the same value. Any other symbol in an element (an edge's `from` and
//!   `to`) is written once in a `refs` table and named `#n` where it occurs.
//!
//! - `provenance`, which provider answered: the server's instructions say it once, and the
//!   json form keeps it;
//! - a revision's `workspace_id` when it is the workspace the call named, leaving the
//!   revision its sequence.
//!
//! Every name, kind, path, line, ID, cursor, count, limit and coverage gap stays, and the
//! cursors stay whole, since later calls take them. The `compact` tests hold every response
//! fixture to that.

use std::collections::HashMap;
use std::fmt::Write as _;

use serde_json::{Map, Value};

/// What one response needs beyond the generic rules. Every MCP tool has one, so a new
/// operation is described before it can render ([`shape`]).
pub struct Shape {
    pub method: &'static str,
    /// Top-level fields a client passes back whole to another call, written as one line of
    /// compact JSON so a model can copy them exactly.
    pub verbatim: &'static [&'static str],
}

const fn plain(method: &'static str) -> Shape {
    Shape {
        method,
        verbatim: &[],
    }
}

/// Every MCP tool's response description.
pub const SHAPES: &[Shape] = &[
    plain("workspace.open"),
    plain("workspace.status"),
    plain("workspace.release"),
    plain("workspace.index"),
    plain("graph.search_symbols"),
    plain("graph.file_outline"),
    plain("graph.index_coverage"),
    plain("graph.neighbors"),
    plain("graph.trace_paths"),
    plain("graph.change_impact"),
    plain("graph.architecture"),
    plain("graph.fan"),
    plain("graph.unreferenced"),
    plain("graph.symbol_source"),
    plain("graph.search_text"),
    plain("graph.rank_symbols"),
    plain("semantic.definition"),
    plain("semantic.references"),
    plain("semantic.diagnostics"),
    plain("semantic.generated_text"),
    plain("semantic.hover"),
    plain("semantic.implementations"),
    plain("semantic.call_hierarchy"),
    plain("semantic.prepare_rename"),
    plain("edit.apply"),
    // `anchor_resolve` takes the anchor back exactly as it was made.
    Shape {
        method: "anchor.create",
        verbatim: &["anchor"],
    },
    plain("anchor.resolve"),
];

/// The description of `method`'s response, if it has one.
pub fn shape(method: &str) -> Option<&'static Shape> {
    SHAPES.iter().find(|shape| shape.method == method)
}

/// The answer as compact text. `asked` is the workspace the call named, which a revision of
/// it need not repeat.
pub fn render(shape: &Shape, value: &Value, asked: Option<&str>) -> String {
    let mut refs = Refs {
        asked: asked.map(str::to_owned),
        ..Refs::default()
    };
    let mut fields = match value {
        Value::Object(map) => {
            let mut fields = Vec::new();
            for (key, field) in map {
                if key == RESOLVE_WITH || is_provenance(key, field) {
                    continue;
                }
                if shape.verbatim.contains(&key.as_str()) {
                    fields.push((key.clone(), Node::Json(field.clone())));
                } else if let Some(node) = node(field, &mut refs) {
                    fields.push((key.clone(), node));
                }
            }
            // The answer's own symbol stays a line of its own rather than joining the header.
            record_fields(map, fields, false)
        }
        other => vec![("result".to_owned(), Node::Json(other.clone()))],
    };
    if !refs.rows.is_empty() {
        let rows = std::mem::take(&mut refs.rows)
            .into_iter()
            .enumerate()
            .map(|(n, mut row)| {
                row.insert(0, ("ref".to_owned(), Node::Ref(n + 1)));
                row
            })
            .collect();
        fields.push(("refs".to_owned(), Node::Records(rows)));
    }
    let mut out = String::new();
    block(&mut out, 0, &fields);
    if let Some(hint) = value.get(RESOLVE_WITH).and_then(hint) {
        out.push_str(&hint);
    }
    out
}

/// The top-level field naming what resolves an answer's inferred items.
const RESOLVE_WITH: &str = "resolve_with";

/// The `hint:` line for an answer's `resolve_with`, or `None` when it names nothing.
fn hint(resolvers: &Value) -> Option<String> {
    let calls: Vec<String> = resolvers
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .map(|method| {
            let at = match method {
                "semantic.references" => " at a symbol's name",
                "semantic.definition" => " at a site",
                "semantic.implementations" => " at an interface's name",
                _ => "",
            };
            format!("{}{at}", crate::tool_name(method))
        })
        .collect();
    if calls.is_empty() {
        return None;
    }
    Some(format!(
        "hint: candidates and counts are name matches; for compiler-resolved results call {} \
         (path, line, column)\n",
        calls.join(" or ")
    ))
}

/// A failure as compact text: the typed code and its scalar and list fields on the first line, so a
/// client that shows only text can branch on it, then the message, then any structured
/// fields.
pub fn render_error(data: &Value, message: &str) -> String {
    let mut refs = Refs::default();
    let mut out = String::from("error:");
    let mut rest = Vec::new();
    if let Value::Object(map) = data {
        if let Some(code) = map.get("code") {
            write!(out, " {}", cell(code)).unwrap();
        }
        // Each field under its own name, so a client can branch on it as on the json form.
        for (key, value) in map {
            if key == "code" {
                continue;
            }
            let Some(node) = node(value, &mut refs) else {
                continue;
            };
            // An object goes below, where its own fields are `k=v`.
            match (&node, inline(&node)) {
                (Node::Record(_), _) | (_, None) => rest.push((key.clone(), node)),
                (_, Some(text)) => write!(out, " {key}={text}").unwrap(),
            }
        }
    } else {
        write!(out, " {}", cell(data)).unwrap();
    }
    out.push('\n');
    out.push_str(message.trim_end());
    out.push('\n');
    block(&mut out, 0, &rest);
    out
}

/// An object's fields after the rules, in order.
type Fields = Vec<(String, Node)>;

/// A value after the rules, before it is written.
#[derive(Clone, PartialEq)]
enum Node {
    Scalar(Value),
    /// A string of several lines.
    Text(String),
    /// An array of scalars or of arrays.
    List(Vec<Node>),
    Record(Fields),
    Records(Vec<Fields>),
    /// Written as compact JSON.
    Json(Value),
    /// A symbol in the `refs` table.
    Ref(usize),
    /// A place: a path, a place in lines, or the path and the place, written `path:place`.
    At {
        path: Option<String>,
        place: Option<String>,
    },
}

/// Symbols an element names but is not (an edge's `from` and `to`), written once each in a
/// `refs` table and named `#n` where they occur.
#[derive(Default)]
struct Refs {
    index: HashMap<String, usize>,
    rows: Vec<Fields>,
    /// The workspace the call named.
    asked: Option<String>,
}

impl Refs {
    fn intern(&mut self, symbol: &Map<String, Value>) -> usize {
        let handle = symbol["handle"].as_str().unwrap_or_default().to_owned();
        if let Some(n) = self.index.get(&handle) {
            return *n;
        }
        let row = unmarked(record(symbol, self));
        self.rows.push(row);
        let n = self.rows.len();
        self.index.insert(handle, n);
        n
    }
}

fn is_symbol(value: &Value) -> bool {
    value.get("handle").is_some_and(Value::is_string) && value.get("qualified_name").is_some()
}

/// A `provenance` object: which provider answered, said once in the server's instructions,
/// so compact leaves it to the json form.
fn is_provenance(key: &str, value: &Value) -> bool {
    key == "provenance" && value.get("provider").is_some()
}

/// The sequence of a revision of the workspace the call named, which is all of it a model
/// needs.
fn own_revision<'a>(map: &'a Map<String, Value>, asked: Option<&str>) -> Option<&'a Value> {
    (map.len() == 2 && asked.is_some() && map.get("workspace_id").and_then(Value::as_str) == asked)
        .then(|| map.get("sequence"))
        .flatten()
}

fn node(value: &Value, refs: &mut Refs) -> Option<Node> {
    Some(match value {
        Value::Null => return None,
        Value::Object(map) if own_revision(map, refs.asked.as_deref()).is_some() => {
            Node::Scalar(own_revision(map, refs.asked.as_deref())?.clone())
        }
        Value::String(text) if text.contains('\n') => Node::Text(text.clone()),
        Value::Array(items) if !items.is_empty() && items.iter().all(Value::is_object) => {
            Node::Records(
                items
                    .iter()
                    .map(|item| record(item.as_object().unwrap(), refs))
                    .collect(),
            )
        }
        Value::Array(items) => Node::List(items.iter().filter_map(|i| node(i, refs)).collect()),
        Value::Object(map) => Node::Record(unmarked(record(map, refs))),
        scalar => Node::Scalar(scalar.clone()),
    })
}

/// An object's fields after the rules.
fn record(map: &Map<String, Value>, refs: &mut Refs) -> Fields {
    let mut fields = Vec::new();
    for (key, value) in map {
        if is_provenance(key, value) {
            continue;
        }
        if key != OWN && is_symbol(value) {
            fields.push((
                key.clone(),
                Node::Ref(refs.intern(value.as_object().unwrap())),
            ));
        } else if let Some(node) = node(value, refs) {
            fields.push((key.clone(), node));
        }
    }
    record_fields(map, fields, true)
}

/// The field holding an element's own symbol, as every response names it.
const OWN: &str = "symbol";

/// A field naming the columns an element's own symbol joined, which only a table reads.
const OWN_MARK: &str = "\u{1}own";

/// A record outside a table, without the mark only a table reads.
fn unmarked(mut fields: Fields) -> Fields {
    fields.retain(|(key, _)| key != OWN_MARK);
    fields
}

/// Applies the location, redundancy and symbol rules to an object's converted fields.
fn record_fields(map: &Map<String, Value>, mut fields: Fields, merge_own: bool) -> Fields {
    let mut drop: Vec<&str> = Vec::new();
    // A symbol is named back by its place or its qualified name.
    if map.get("handle").is_some_and(Value::is_string) && map.contains_key("qualified_name") {
        drop.push("handle");
    }
    let at = location(map, &mut drop);
    if let (Some(Value::String(qualified)), Some(Value::String(name))) =
        (map.get("qualified_name"), map.get("name"))
        && names_last(qualified, name)
    {
        drop.push("name");
    }
    let placed = ["handle", "line", "lines", "body_lines", "span"]
        .iter()
        .any(|key| map.contains_key(*key));
    if placed && map.contains_key("path") && map.get("language").is_some_and(Value::is_string) {
        drop.push("language");
    }
    fields.retain(|(key, _)| !drop.contains(&key.as_str()));
    if let Some(at) = at {
        fields.insert(0, ("at".to_owned(), at));
    }
    // An element's own symbol joins its row, less the fields the row has with the same value.
    if merge_own
        && map.get(OWN).is_some_and(is_symbol)
        && let Some(index) = fields.iter().position(|(k, _)| k == OWN)
        && let (_, Node::Record(inner)) = fields.remove(index)
    {
        let mut joined = Vec::new();
        for (field, value) in inner {
            let column = match fields.iter().find(|(k, _)| *k == field) {
                Some((_, same)) if *same == value => continue,
                Some(_) => format!("{OWN}.{field}"),
                None => field,
            };
            joined.push(Node::Scalar(Value::String(column.clone())));
            fields.push((column, value));
        }
        // Which fields came from the symbol, for a table to group its rows by it.
        fields.push((OWN_MARK.to_owned(), Node::List(joined)));
    }
    // A byte range left, where nothing gives the place in lines, is one value.
    for (_, node) in &mut fields {
        if let Node::Record(inner) = node
            && let [(a, Node::Scalar(end)), (b, Node::Scalar(start))] = inner.as_slice()
            && a == "end"
            && b == "start"
        {
            *node = Node::Scalar(Value::String(format!("{}..{}", start, end)));
        }
    }
    fields
}

/// Whether `qualified` is `name`, or ends with it after a character no name holds.
fn names_last(qualified: &str, name: &str) -> bool {
    match qualified.strip_suffix(name) {
        Some("") => true,
        Some(rest) => {
            !name.is_empty()
                && rest
                    .chars()
                    .next_back()
                    .is_some_and(|c| !c.is_alphanumeric() && c != '_' && c != '$')
        }
        None => false,
    }
}

fn lines_text(value: &Value) -> Option<(u64, u64)> {
    Some((value.get("first")?.as_u64()?, value.get("last")?.as_u64()?))
}

fn range_text(first: u64, last: u64) -> String {
    if first == last {
        first.to_string()
    } else {
        format!("{first}-{last}")
    }
}

/// A byte range: an object of `start` and `end` and nothing else.
fn is_bytes(value: Option<&Value>) -> bool {
    value
        .and_then(Value::as_object)
        .is_some_and(|o| o.len() == 2 && o.contains_key("start") && o.contains_key("end"))
}

/// The `at` of an object with a path or a place in lines, and the fields it replaces.
fn location(map: &Map<String, Value>, used: &mut Vec<&'static str>) -> Option<Node> {
    let path = map.get("path").and_then(Value::as_str);
    let point =
        |value: &Value| Some((value.get("line")?.as_u64()?, value.get("column")?.as_u64()?));
    let span = map
        .get("span")
        .and_then(|span| Some((point(span.get("start")?)?, point(span.get("end")?)?)));
    let lines = map.get("lines").and_then(lines_text);
    let body_lines = map.get("body_lines").and_then(lines_text);
    let line = map.get("line").and_then(Value::as_u64);
    let (place, first) = if let Some(((sl, sc), (el, ec))) = span {
        used.push("span");
        if lines == Some((sl, el)) {
            used.push("lines");
        }
        (Some(format!("{sl}:{sc}-{el}:{ec}")), Some(sl))
    } else if let Some((first, last)) = lines {
        used.push("lines");
        (Some(range_text(first, last)), Some(first))
    } else if let Some((first, last)) = body_lines {
        used.push("body_lines");
        (Some(range_text(first, last)), Some(first))
    } else if let Some(line) = line {
        used.push("line");
        (Some(line.to_string()), Some(line))
    } else {
        (None, None)
    };
    if place.is_some() {
        for bytes in ["range", "body", "name_range"] {
            if is_bytes(map.get(bytes)) {
                used.push(bytes);
            }
        }
        if line.is_some() && line == first {
            used.push("line");
        }
    }
    if path.is_some() {
        used.push("path");
    }
    (path.is_some() || place.is_some()).then(|| Node::At {
        path: path.map(str::to_owned),
        place,
    })
}

fn at_text(path: Option<&str>, place: Option<&str>) -> String {
    match (path, place) {
        (Some(path), Some(place)) => format!("{path}:{place}"),
        (Some(path), None) => path.to_owned(),
        (None, Some(place)) => place.to_owned(),
        (None, None) => String::new(),
    }
}

/// A scalar as a table cell or a `key=value` value: bare unless it would read as more than
/// one cell, as nothing, as absent or as a reference.
fn cell(value: &Value) -> String {
    match value {
        Value::String(text) => {
            let bare = !text.is_empty()
                && text != "-"
                && !text.starts_with(['#', '"', '{', '[', ':', '×'])
                && !text
                    .chars()
                    .any(|c| c.is_whitespace() || c == '"' || c.is_control());
            if bare {
                text.clone()
            } else {
                Value::String(text.clone()).to_string()
            }
        }
        other => other.to_string(),
    }
}

/// A node as one cell, or `None` for a table, which needs lines of its own.
fn inline(node: &Node) -> Option<String> {
    Some(match node {
        Node::Scalar(value) => cell(value),
        Node::Text(text) => Value::String(text.clone()).to_string(),
        Node::Json(value) => value.to_string(),
        Node::Ref(n) => format!("#{n}"),
        Node::At { path, place } => {
            cell(&Value::String(at_text(path.as_deref(), place.as_deref())))
        }
        Node::List(items) => {
            if items.is_empty() {
                return Some("[]".to_owned());
            }
            items
                .iter()
                .map(|item| match item {
                    Node::Scalar(Value::String(text)) if text.contains(',') => {
                        Some(Value::String(text.clone()).to_string())
                    }
                    Node::List(_) => inline(item).map(|inner| format!("[{inner}]")),
                    other => inline(other),
                })
                .collect::<Option<Vec<_>>>()?
                .join(",")
        }
        Node::Record(fields) if fields.is_empty() => "{}".to_owned(),
        Node::Record(fields) => format!("{{{}}}", one_line(fields)?),
        Node::Records(_) => return None,
    })
}

/// A record on one line, when every field is a scalar or a list of them.
fn one_line(fields: &[(String, Node)]) -> Option<String> {
    if fields.is_empty() {
        return Some("{}".to_owned());
    }
    if let [(key, node)] = fields
        && key == "at"
    {
        return inline(node);
    }
    let cells: Vec<String> = fields
        .iter()
        .map(|(key, node)| match node {
            Node::Record(_) => None,
            _ => inline(node).map(|text| format!("{key}={text}")),
        })
        .collect::<Option<_>>()?;
    Some(cells.join(" "))
}

/// Where a field goes in a block: the header, then lines, then blocks, then tables, then
/// the cursor.
fn rank(key: &str, node: &Node) -> u8 {
    match key {
        "coverage" | "revision" | "provenance" => 0,
        "next_cursor" => 5,
        "refs" => 4,
        _ => match node {
            Node::Records(_) => 3,
            Node::Text(_) => 2,
            Node::Record(fields) if one_line(fields).is_none() => 2,
            Node::List(items) if !items.is_empty() && is_table(items) => 3,
            _ => 1,
        },
    }
}

/// A list better written one element a line: of arrays, or of paths and other strings.
fn is_table(items: &[Node]) -> bool {
    items
        .iter()
        .all(|item| matches!(item, Node::List(_) | Node::Scalar(Value::String(_))))
}

fn block(out: &mut String, indent: usize, fields: &[(String, Node)]) {
    let pad = " ".repeat(indent);
    let mut order: Vec<&(String, Node)> = fields.iter().collect();
    order.sort_by_key(|(key, node)| (rank(key, node), column_rank(key)));
    for (key, node) in order {
        if key == "coverage"
            && let Node::Record(cover) = node
            && let Some(Node::Scalar(Value::Bool(complete))) =
                cover.iter().find(|(k, _)| k == "complete").map(|(_, n)| n)
        {
            let gaps = cover.iter().find(|(k, _)| k == "gaps").map(|(_, n)| n);
            let state = if *complete { "complete" } else { "partial" };
            writeln!(out, "{pad}coverage: {state}").unwrap();
            if let Some(Node::Records(rows)) = gaps {
                table(out, indent + 2, "gaps", rows);
            }
            continue;
        }
        match node {
            Node::Text(text) => {
                let chomp = match text.len() - text.trim_end_matches('\n').len() {
                    0 => "-",
                    1 => "",
                    _ => "+",
                };
                writeln!(out, "{pad}{key}: |{chomp}").unwrap();
                for line in text.trim_end_matches('\n').split('\n') {
                    writeln!(out, "{pad}  {line}").unwrap();
                }
                for _ in 1..text.len() - text.trim_end_matches('\n').len() {
                    writeln!(out).unwrap();
                }
            }
            Node::Records(rows) => table(out, indent, key, rows),
            Node::List(items) if rank(key, node) == 3 => {
                writeln!(out, "{pad}{key}: {}", items.len()).unwrap();
                for item in items {
                    let text = match item {
                        Node::List(inner) if inner.is_empty() => "[]".to_owned(),
                        Node::List(inner) => inner
                            .iter()
                            .map(|i| inline(i).unwrap_or_default())
                            .collect::<Vec<_>>()
                            .join(" "),
                        other => inline(other).unwrap_or_default(),
                    };
                    writeln!(out, "{pad}  {text}").unwrap();
                }
            }
            Node::Record(inner) => match one_line(inner) {
                Some(text) => writeln!(out, "{pad}{key}: {text}").unwrap(),
                None => {
                    writeln!(out, "{pad}{key}:").unwrap();
                    block(out, indent + 2, inner);
                }
            },
            Node::Scalar(Value::String(text)) => {
                let bare = !text.is_empty()
                    && text.trim() == text
                    && !text.contains('=')
                    && !text.starts_with(['"', '#', '{', '[']);
                if bare {
                    writeln!(out, "{pad}{key}: {text}").unwrap();
                } else {
                    writeln!(out, "{pad}{key}: {}", Value::String(text.clone())).unwrap();
                }
            }
            other => writeln!(out, "{pad}{key}: {}", inline(other).unwrap_or_default()).unwrap(),
        }
    }
}

/// Columns first and last in a row; the rest keep the order they first appear in.
const FIRST: &[&str] = &["ref", "qualified_name", "name", "kind", "at"];
const LAST: &[&str] = &["detail", "message", "preview"];

fn column_rank(column: &str) -> usize {
    if let Some(n) = FIRST.iter().position(|c| *c == column) {
        return n;
    }
    match LAST
        .iter()
        .position(|c| column == *c || column.ends_with(&format!(".{c}")))
    {
        Some(n) => 200 + n,
        None => 100,
    }
}

/// A cell of a row: its column, its text, the path and place it holds when it is a place in
/// a file, and whether it came from the element's own symbol.
struct Cell {
    column: String,
    text: String,
    at: Option<(String, String)>,
    own: bool,
}

fn cell_of(column: String, node: &Node) -> Cell {
    let at = match node {
        Node::At {
            path: Some(path),
            place: Some(place),
        } => Some((path.clone(), place.clone())),
        _ => None,
    };
    Cell {
        column,
        text: inline(node).unwrap_or_default(),
        at,
        own: false,
    }
}

/// A row's cells by column, and the tables and texts under it.
fn cells(fields: &[(String, Node)], prefix: &str, row: &mut Vec<Cell>, under: &mut Fields) {
    for (key, node) in fields {
        if key == OWN_MARK {
            continue;
        }
        let column = format!("{prefix}{key}");
        match node {
            Node::Records(_) | Node::Text(_) => under.push((column, node.clone())),
            Node::Record(inner) if inner.is_empty() => row.push(Cell {
                column,
                text: "{}".to_owned(),
                at: None,
                own: false,
            }),
            Node::Record(inner) => {
                if let [(at, value)] = inner.as_slice()
                    && at == "at"
                {
                    row.push(cell_of(column, value));
                    continue;
                }
                // The nested location is the field itself; its other fields are beside it.
                for (k, n) in inner {
                    if k == "at" {
                        row.push(cell_of(column.clone(), n));
                    } else {
                        cells(
                            std::slice::from_ref(&(k.clone(), n.clone())),
                            &format!("{column}."),
                            row,
                            under,
                        );
                    }
                }
            }
            other => row.push(cell_of(column, other)),
        }
    }
    // The cells the element's own symbol joined, named by the mark.
    if prefix.is_empty()
        && let Some((_, Node::List(joined))) = fields.iter().find(|(key, _)| key == OWN_MARK)
    {
        for cell in row.iter_mut() {
            let field = cell.column.split('.').next().unwrap_or_default();
            cell.own = joined.iter().any(|j| {
                matches!(j, Node::Scalar(Value::String(name))
                    if *name == cell.column || name == field
                        || cell.column.starts_with(&format!("{name}.")))
            });
        }
    }
}

/// The path a row is grouped under: that of its cell in `column`.
fn row_path<'a>(row: &'a [Cell], column: &str) -> Option<&'a str> {
    row.iter()
        .find(|c| c.column == column)
        .and_then(|c| c.at.as_ref())
        .map(|(path, _)| path.as_str())
}

/// The rest of `name` after `parent` and a `.`, when `name` is a member of it.
fn member<'a>(name: &'a str, parent: &str) -> Option<&'a str> {
    name.strip_prefix(parent)?
        .strip_prefix('.')
        .filter(|rest| !rest.is_empty())
}

/// One row to write: its cells, the tables under it, and how many identical rows it stands
/// for.
struct Row {
    cells: Vec<Cell>,
    under: Fields,
    count: usize,
}

impl Row {
    fn text(&self, column: &str) -> Option<&str> {
        self.cells
            .iter()
            .find(|c| c.column == column)
            .map(|c| c.text.as_str())
    }
}

/// A cell as a row in a file writes it: a place in that file is `:place`.
fn shown(cell: &Cell, file: Option<&str>) -> String {
    match &cell.at {
        Some((path, place)) if Some(path.as_str()) == file => format!(":{place}"),
        _ => cell.text.clone(),
    }
}

/// Whether writing `rows` by file under `column` is shorter: the paths its places in each
/// row's file no longer repeat outweigh a path line per run of one file and the deeper
/// indent of every row.
fn grouping_saves(rows: &[Row], column: &str, indent: usize) -> bool {
    let mut saved = 0isize;
    let mut file = None;
    for row in rows {
        let here = row_path(&row.cells, column);
        if here != file {
            let path = here.unwrap_or_default();
            saved -= (indent + 3 + cell(&Value::String(path.to_owned())).len()) as isize;
            file = here;
        }
        saved -= 2;
        for c in &row.cells {
            if let Some((path, _)) = &c.at
                && Some(path.as_str()) == here
            {
                saved += path.len() as isize;
            }
        }
    }
    saved > 0
}

/// The symbol a row is grouped under in a table by symbol: its file and the cells its own
/// symbol joined, as written.
fn symbol_key(row: &Row, file: Option<&str>, columns: &[String]) -> Vec<String> {
    columns
        .iter()
        .map(|column| {
            row.cells
                .iter()
                .find(|c| c.column == *column)
                .map_or_else(|| "-".to_owned(), |c| shown(c, file))
        })
        .collect()
}

fn table(out: &mut String, indent: usize, key: &str, rows: &[Fields]) {
    let pad = " ".repeat(indent);
    let mut built: Vec<Row> = rows
        .iter()
        .map(|fields| {
            let mut cells_of_row = Vec::new();
            let mut under = Vec::new();
            cells(fields, "", &mut cells_of_row, &mut under);
            Row {
                cells: cells_of_row,
                under,
                count: 1,
            }
        })
        .collect();
    let mut columns: Vec<String> = Vec::new();
    for row in &built {
        for cell in &row.cells {
            if !columns.contains(&cell.column) {
                columns.push(cell.column.clone());
            }
        }
    }
    columns.sort_by_key(|c| column_rank(c));

    // A column with one value in every row of three or more is said once, `all: k=v`, where
    // that is shorter.
    let mut all: Vec<(String, String)> = Vec::new();
    if built.len() >= 3 {
        for column in &columns {
            let first = built[0].text(column);
            if let Some(first) = first
                && built.iter().all(|row| row.text(column) == Some(first))
                && built.len() * (first.len() + 1) > column.len() + first.len() + 2
            {
                all.push((column.clone(), first.to_owned()));
            }
        }
        // Not every column: a row needs a cell.
        if all.len() == columns.len() {
            all.clear();
        }
        columns.retain(|c| !all.iter().any(|(k, _)| k == c));
        for row in &mut built {
            row.cells.retain(|c| columns.contains(&c.column));
        }
    }

    // Identical rows in a row, with nothing under them, are one row and a count, `×n`.
    let mut merged: Vec<Row> = Vec::with_capacity(built.len());
    for row in built {
        if let Some(last) = merged.last_mut()
            && last.under.is_empty()
            && row.under.is_empty()
            && last.cells.len() == row.cells.len()
            && last
                .cells
                .iter()
                .zip(&row.cells)
                .all(|(a, b)| a.column == b.column && a.text == b.text)
        {
            last.count += 1;
            continue;
        }
        merged.push(row);
    }
    let built = merged;

    // Rows are grouped by file when every row has a place in a file in one column, the
    // first such, and that is shorter.
    let group = columns
        .iter()
        .find(|column| {
            built
                .iter()
                .all(|row| row_path(&row.cells, column).is_some())
        })
        .filter(|column| grouping_saves(&built, column, indent))
        .cloned();

    // In a table by file, rows of one symbol in a row (matches inside one definition) are
    // grouped under a line of the cells their own symbol joined, where that is shorter.
    let own: Vec<String> = columns
        .iter()
        .filter(|column| {
            built
                .iter()
                .any(|row| row.cells.iter().any(|c| c.column == **column && c.own))
        })
        .cloned()
        .collect();
    let mut by_symbol = false;
    if let Some(group) = &group
        && !own.is_empty()
        && built.iter().all(|row| row.under.is_empty())
    {
        let mut saved = 0isize;
        let mut last: Option<Vec<String>> = None;
        for row in &built {
            let file = row_path(&row.cells, group);
            let here = symbol_key(row, file, &own);
            let width = here.iter().map(|t| t.len() + 1).sum::<usize>() as isize;
            if last.as_ref() == Some(&here) {
                saved += width;
            } else {
                saved -= (indent + 5) as isize;
            }
            saved -= 2;
            last = Some(here);
        }
        by_symbol = saved > 0;
    }
    let row_columns: Vec<String> = if by_symbol {
        columns
            .iter()
            .filter(|c| !own.contains(c))
            .cloned()
            .collect()
    } else {
        columns.clone()
    };

    // A qualified name that is a member of one in a row above, in the same file, is written
    // as the rest of it, indented under that row: only in a table by file, whose path lines
    // say which file a row is of. Not where a row has tables under it, which would read as
    // nested rows, nor by symbol.
    let nests = group.is_some() && !by_symbol && built.iter().all(|row| row.under.is_empty());
    let mut depths = Vec::with_capacity(built.len());
    let mut names: Vec<Option<String>> = Vec::with_capacity(built.len());
    let mut open: Vec<String> = Vec::new();
    let mut file = None;
    for row in &built {
        let here = group.as_deref().and_then(|g| row_path(&row.cells, g));
        if here != file {
            open.clear();
            file = here;
        }
        let name = row
            .text("qualified_name")
            .filter(|text| nests && !text.starts_with('"'));
        let Some(name) = name else {
            open.clear();
            depths.push(0);
            names.push(None);
            continue;
        };
        while open
            .last()
            .is_some_and(|parent| member(name, parent).is_none())
        {
            open.pop();
        }
        depths.push(open.len());
        names.push(
            open.last()
                .and_then(|parent| member(name, parent))
                .map(str::to_owned),
        );
        open.push(name.to_owned());
    }
    let nested = depths.iter().any(|d| *d > 0);

    let mut how = Vec::new();
    if group.is_some() {
        how.push("by file".to_owned());
    }
    if by_symbol {
        how.push(format!("by symbol ({})", own.join(" ")));
    }
    if nested {
        how.push("names nested".to_owned());
    }
    let mut suffix = String::new();
    if !how.is_empty() {
        write!(suffix, "  {}", how.join(", ")).unwrap();
    }
    if !all.is_empty() {
        let pairs: Vec<String> = all.iter().map(|(k, v)| format!("{k}={v}")).collect();
        write!(suffix, "  all: {}", pairs.join(" ")).unwrap();
    }
    if row_columns.is_empty() && !by_symbol {
        writeln!(out, "{pad}{key}: {}{suffix}", rows.len()).unwrap();
    } else {
        writeln!(
            out,
            "{pad}{key}: {}  (cols: {}){suffix}",
            rows.len(),
            row_columns.join(" ")
        )
        .unwrap();
    }
    let base = indent + if group.is_some() { 4 } else { 2 } + if by_symbol { 2 } else { 0 };
    let mut file: Option<&str> = None;
    let mut symbol: Option<Vec<String>> = None;
    for (n, row) in built.iter().enumerate() {
        if let Some(group) = &group {
            let here = row_path(&row.cells, group);
            if here != file {
                writeln!(
                    out,
                    "{pad}  {}",
                    cell(&Value::String(here.unwrap_or_default().to_owned()))
                )
                .unwrap();
                file = here;
                symbol = None;
            }
        }
        if by_symbol {
            let here = symbol_key(row, file, &own);
            if symbol.as_ref() != Some(&here) {
                writeln!(out, "{pad}    {}", here.join(" ")).unwrap();
                symbol = Some(here);
            }
        }
        let mut line: Vec<String> = row_columns
            .iter()
            .map(|column| {
                let Some(cell) = row.cells.iter().find(|c| c.column == *column) else {
                    return "-".to_owned();
                };
                if column == "qualified_name"
                    && let Some(rest) = &names[n]
                {
                    return rest.clone();
                }
                shown(cell, file)
            })
            .collect();
        if row.count > 1 {
            line.push(format!("×{}", row.count));
        }
        let row_pad = " ".repeat(base + 2 * depths[n]);
        // An element of tables alone is a list item.
        if line.is_empty() {
            writeln!(out, "{row_pad}-").unwrap();
        } else {
            writeln!(out, "{row_pad}{}", line.join(" ")).unwrap();
        }
        block(out, base + 2, &row.under);
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const ROWS: Shape = Shape {
        method: "test.rows",
        verbatim: &[],
    };

    fn rendered(value: Value) -> String {
        render(&ROWS, &value, None)
    }

    #[test]
    fn a_name_goes_only_where_the_qualified_name_ends_with_it_as_a_whole_name() {
        let text = rendered(json!({"items": [
            {"qualified_name": "Shop.Widget.render", "name": "render"},
            {"qualified_name": "Shop::render", "name": "render"},
            {"qualified_name": "render", "name": "render"},
            {"qualified_name": "Foo.Barname", "name": "name"},
            {"qualified_name": "Foo.my_name", "name": "name"},
            {"qualified_name": "Foo.render", "name": "Render"},
        ]}));
        assert_eq!(
            text,
            "items: 6  (cols: qualified_name name)\n  Shop.Widget.render -\n  Shop::render -\n  \
             render -\n  Foo.Barname name\n  Foo.my_name name\n  Foo.render Render\n"
        );
    }

    #[test]
    fn a_language_goes_only_beside_a_place_in_a_file() {
        let text = rendered(json!({
            "symbols": [{"qualified_name": "a", "kind": "function", "language": "x",
                "path": "src/a.x", "body_lines": {"first": 1, "last": 2}, "handle": "h"}],
            "files": [{"path": "src/a.x", "language": "x", "change": "modified"}],
            "packages": [{"root": "lib", "language": "x"}],
        }));
        // The symbol's handle goes too: its place names it.
        assert!(text.contains("  a function src/a.x:1-2\n"), "{text}");
        assert!(
            text.contains("files: 1  (cols: at change language)\n  src/a.x modified x\n"),
            "{text}"
        );
        assert!(
            text.contains("packages: 1  (cols: language root)\n  x lib\n"),
            "{text}"
        );
    }

    #[test]
    fn a_symbol_is_an_object_with_a_handle_and_a_qualified_name() {
        assert!(is_symbol(&json!({"handle": "h", "qualified_name": "a"})));
        assert!(!is_symbol(&json!({"handle": "h"})));
        assert!(!is_symbol(&json!({"qualified_name": "a"})));
        assert!(!is_symbol(&json!({"handle": 7, "qualified_name": "a"})));
        assert!(!is_symbol(&json!("h")));
    }

    #[test]
    fn only_a_field_named_symbol_that_is_a_symbol_joins_its_row() {
        let text = rendered(json!({"rows": [
            // Not a symbol: no handle, so it stays a field of its own.
            {"status": "live", "symbol": {"qualified_name": "a", "kind": "type"}},
            // Not an object at all.
            {"status": "gone", "symbol": "a"},
            // A symbol: it joins the row, less what the row repeats and its handle.
            {"status": "live", "kind": "type", "symbol": {"qualified_name": "b", "kind": "type",
                "handle": "hb"}},
        ]}));
        assert_eq!(
            text,
            "rows: 3  (cols: qualified_name kind status symbol.kind symbol.qualified_name \
             symbol)\n  - - live type a -\n  - - gone - - a\n  b type live - - -\n",
            "{text}"
        );
    }

    #[test]
    fn strings_that_would_read_as_something_else_are_quoted() {
        let text = rendered(json!({"a": "#1", "b": "x=y", "c": "{}", "d": "", "e": {},
            "f": [[], [1, 2]], "rows": [{"g": "#2", "h": "[]", "i": {}}]}));
        assert_eq!(
            text,
            "a: \"#1\"\nb: \"x=y\"\nc: \"{}\"\nd: \"\"\ne: {}\nf: 2\n  []\n  1 2\n\
             rows: 1  (cols: g h i)\n  \"#2\" \"[]\" {}\n",
            "{text}"
        );
    }

    fn symbol(name: &str, path: &str, first: u64, last: u64) -> Value {
        json!({"qualified_name": name, "kind": "type", "path": path,
            "lines": {"first": first, "last": last}})
    }

    /// Lines, each ended with a newline.
    fn lines(lines: &[&str]) -> String {
        lines.iter().map(|line| format!("{line}\n")).collect()
    }

    #[test]
    fn members_in_one_file_nest_under_their_container_and_its_places_drop_the_path() {
        let text = rendered(json!({"symbols": [
            symbol("Widget", "src/widget.x", 1, 9),
            symbol("Widget.render", "src/widget.x", 2, 5),
            symbol("Widget.render.inner", "src/widget.x", 3, 4),
            symbol("Widget.size", "src/widget.x", 6, 6),
            // A longer name, not a member.
            symbol("WidgetFactory", "src/widget.x", 10, 12),
        ]}));
        assert_eq!(
            text,
            lines(&[
                "symbols: 5  (cols: qualified_name at)  by file, names nested  all: kind=type",
                "  src/widget.x",
                "    Widget :1-9",
                "      render :2-5",
                "        inner :3-4",
                "      size :6",
                "    WidgetFactory :10-12",
            ])
        );
    }

    #[test]
    fn rows_are_by_file_only_where_that_is_shorter_and_names_nest_only_by_file() {
        // Each row in a file of its own: the same name in two files is not nested.
        let apart = rendered(json!({"symbols": [
            symbol("Widget", "src/a.x", 1, 3),
            symbol("Widget.render", "src/b.x", 5, 5),
        ]}));
        assert_eq!(
            apart,
            lines(&[
                "symbols: 2  (cols: qualified_name kind at)",
                "  Widget type src/a.x:1-3",
                "  Widget.render type src/b.x:5",
            ])
        );
        // One pair in a file among single rows saves less than its path lines cost.
        let mostly_single = rendered(json!({"symbols": [
            symbol("A", "src/a.x", 1, 1),
            symbol("B", "src/b.x", 1, 1),
            symbol("C", "src/c.x", 1, 1),
            symbol("C.d", "src/c.x", 2, 2),
        ]}));
        assert!(!mostly_single.contains("by file"), "{mostly_single}");
        assert!(
            mostly_single.contains("\n  C.d src/c.x:2\n"),
            "{mostly_single}"
        );
    }

    #[test]
    fn rows_with_tables_under_them_are_by_file_but_not_nested() {
        let row = |name: &str, line: u64| {
            json!({"qualified_name": name, "path": "src/widget.x", "line": line,
                "edges": [{"kind": "calls", "path": "src/widget.x", "line": line}]})
        };
        let text = rendered(json!({"answers": [row("Widget", 1), row("Widget.render", 2)]}));
        assert!(text.contains(")  by file\n"), "{text}");
        assert!(!text.contains("names nested"), "{text}");
        assert!(text.contains("\n    Widget.render :2\n"), "{text}");
    }

    #[test]
    fn a_path_line_with_a_space_is_quoted_and_a_cell_starting_with_a_colon_too() {
        let row =
            |line: u64, note: &str| json!({"path": "my src/widget.x", "line": line, "note": note});
        let text = rendered(json!({"matches": [row(1, ":x"), row(2, "×2"), row(3, "y")]}));
        assert_eq!(
            text,
            lines(&[
                "matches: 3  (cols: at note)  by file",
                "  \"my src/widget.x\"",
                "    :1 \":x\"",
                "    :2 \"×2\"",
                "    :3 y",
            ])
        );
    }

    #[test]
    fn a_column_with_one_value_in_every_row_is_said_once_and_identical_rows_are_counted() {
        let edge = |site: u64, from: &str| {
            json!({"name": "TryParse", "kind": "calls", "candidates": 8, "from": from,
                "path": format!("src/{from}.x"), "line": site})
        };
        let text = rendered(json!({"edges": [
            edge(13, "a"), edge(170, "b"), edge(170, "b"), edge(9, "c"),
        ]}));
        assert_eq!(
            text,
            lines(&[
                // `candidates=8` would be longer than its cells.
                "edges: 4  (cols: at candidates from)  all: name=TryParse kind=calls",
                "  src/a.x:13 8 a",
                "  src/b.x:170 8 b ×2",
                "  src/c.x:9 8 c",
            ])
        );
        // Two rows: a header pair would not be shorter, and identical rows that have tables
        // under them stay apart.
        let two = rendered(json!({"edges": [edge(13, "a"), edge(14, "a")]}));
        assert!(!two.contains("all:"), "{two}");
        let under = |n: u64| json!({"name": "x", "items": [{"n": n}]});
        let apart = rendered(json!({"rows": [under(1), under(1)]}));
        assert!(!apart.contains('×'), "{apart}");
    }

    #[test]
    fn matches_in_one_symbol_go_under_a_line_of_it_where_that_is_shorter() {
        let symbol = |name: &str, first: u64, last: u64| {
            json!({"qualified_name": name, "kind": "method", "handle": format!("h{name}"),
                "path": "src/widget.x", "lines": {"first": first, "last": last}})
        };
        let found = |line: u64, preview: &str, own: Value| json!({"path": "src/widget.x", "line": line, "preview": preview, "symbol": own});
        let text = rendered(json!({"matches": [
            found(3, "a.conflicts()", symbol("Widget.render", 2, 9)),
            found(5, "b.conflicts()", symbol("Widget.render", 2, 9)),
            found(7, "c.conflicts()", symbol("Widget.render", 2, 9)),
            found(12, "d.conflicts()", symbol("Widget.size", 11, 14)),
        ]}));
        assert_eq!(
            text,
            lines(&[
                "matches: 4  (cols: at preview)  by file, by symbol (qualified_name symbol.at)  \
                 all: kind=method",
                "  src/widget.x",
                "    Widget.render :2-9",
                "      :3 a.conflicts()",
                "      :5 b.conflicts()",
                "      :7 c.conflicts()",
                "    Widget.size :11-14",
                "      :12 d.conflicts()",
            ])
        );
        // Each match in a symbol of its own: no symbol lines.
        let apart = rendered(json!({"matches": [
            found(3, "a", symbol("A", 2, 4)),
            found(6, "b", symbol("B", 5, 7)),
            found(9, "c", symbol("C", 8, 10)),
        ]}));
        assert!(!apart.contains("by symbol"), "{apart}");
    }
}
