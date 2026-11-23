//! The compact text an MCP tool returns by default: the same answer as the JSON, in the
//! fewest tokens a model can read it in.
//!
//! One generic renderer owns every rule, driven by the shape of the values rather than by
//! the tool:
//!
//! - An object is a block of `key: value` lines, nested blocks indented two spaces. One whose
//!   values are all scalars is one line of `key=value` pairs, such as `revision` and
//!   `provenance`. Coverage is `coverage: complete`, or `coverage: partial` with a table of
//!   its gaps, each in full. The cursor comes last.
//! - An array of objects is a table: `key: N  (cols: a b c)`, then one row per element with
//!   its cells separated by spaces. A cell with a space, a quote or nothing in it is a JSON
//!   string; `-` is a field the element does not have. An array inside an element is a
//!   table under its row, or a comma-separated cell when it holds scalars.
//! - A multi-line string is a YAML block scalar (`|`, `|-` or `|+` keeps its last newline).
//! - Where a location is in lines, it is one `at` field: the path and its span
//!   (`path:line:column-line:column`), lines (`path:first-last`) or line, and its byte ranges
//!   go, since a model never passes them back. A byte range with nothing in lines beside it
//!   is `start..end`.
//!
//! Compact drops only what another field it shows already says:
//!
//! - byte ranges (`range`, `body`, `name_range`) of a location given in lines;
//! - `lines` beside a `span` over the same lines, and `line` when it is the first line shown;
//! - `name` when the `qualified_name` beside it ends with it;
//! - `language` beside a `path`, which names the file it is of;
//! - a field of an element's own `symbol`, merged into the element's row, that the row
//!   already holds with the same value. Any other symbol in an element (an edge's `from` and
//!   `to`) is written once in a `refs` table and named `#n` where it occurs.
//!
//! Every name,
//! kind, path, line, handle, ID, cursor, count, limit, coverage gap, revision and
//! provenance stays, and the handles and cursors stay whole, since later calls take them.
//! The `compact` tests hold every response fixture to that.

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

/// The answer as compact text.
pub fn render(shape: &Shape, value: &Value) -> String {
    let mut refs = Refs::default();
    let mut fields = match value {
        Value::Object(map) => {
            let mut fields = Vec::new();
            for (key, field) in map {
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
    out
}

/// A failure as compact text: the typed code and its scalar fields on the first line, so a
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
            match inline(&node) {
                Some(text) => write!(out, " {key}={text}").unwrap(),
                None => rest.push((key.clone(), node)),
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
}

/// Symbols an element names but is not (an edge's `from` and `to`), written once each in a
/// `refs` table and named `#n` where they occur.
#[derive(Default)]
struct Refs {
    index: HashMap<String, usize>,
    rows: Vec<Fields>,
}

impl Refs {
    fn intern(&mut self, symbol: &Map<String, Value>) -> usize {
        let handle = symbol["handle"].as_str().unwrap_or_default().to_owned();
        if let Some(n) = self.index.get(&handle) {
            return *n;
        }
        let row = record(symbol, self);
        self.rows.push(row);
        let n = self.rows.len();
        self.index.insert(handle, n);
        n
    }
}

fn is_symbol(value: &Value) -> bool {
    value.get("handle").is_some_and(Value::is_string) && value.get("qualified_name").is_some()
}

fn node(value: &Value, refs: &mut Refs) -> Option<Node> {
    Some(match value {
        Value::Null => return None,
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
        Value::Object(map) => Node::Record(record(map, refs)),
        scalar => Node::Scalar(scalar.clone()),
    })
}

/// An object's fields after the rules.
fn record(map: &Map<String, Value>, refs: &mut Refs) -> Fields {
    let mut fields = Vec::new();
    for (key, value) in map {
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

/// Applies the location, redundancy and symbol rules to an object's converted fields.
fn record_fields(map: &Map<String, Value>, mut fields: Fields, merge_own: bool) -> Fields {
    let mut drop: Vec<&str> = Vec::new();
    let at = location(map, &mut drop);
    if let (Some(Value::String(qualified)), Some(Value::String(name))) =
        (map.get("qualified_name"), map.get("name"))
        && qualified.ends_with(name.as_str())
    {
        drop.push("name");
    }
    if map.contains_key("path") && map.get("language").is_some_and(Value::is_string) {
        drop.push("language");
    }
    fields.retain(|(key, _)| !drop.contains(&key.as_str()));
    if let Some(at) = at {
        fields.insert(0, ("at".to_owned(), Node::Scalar(Value::String(at))));
    }
    // An element's own symbol joins its row, less the fields the row has with the same value.
    if merge_own
        && map.get(OWN).is_some_and(is_symbol)
        && let Some(index) = fields.iter().position(|(k, _)| k == OWN)
        && let (_, Node::Record(inner)) = fields.remove(index)
    {
        for (field, value) in inner {
            match fields.iter().find(|(k, _)| *k == field) {
                Some((_, same)) if *same == value => {}
                Some(_) => fields.push((format!("{OWN}.{field}"), value)),
                None => fields.push((field, value)),
            }
        }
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
fn location(map: &Map<String, Value>, used: &mut Vec<&'static str>) -> Option<String> {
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
    match (path, place) {
        (Some(path), Some(place)) => {
            used.push("path");
            Some(format!("{path}:{place}"))
        }
        (Some(path), None) => {
            used.push("path");
            Some(path.to_owned())
        }
        (None, Some(place)) => Some(place),
        (None, None) => None,
    }
}

/// A scalar as a table cell or a `key=value` value: bare unless it would read as more than
/// one cell, as nothing, as absent or as a reference.
fn cell(value: &Value) -> String {
    match value {
        Value::String(text) => {
            let bare = !text.is_empty()
                && text != "-"
                && !text.starts_with(['#', '"'])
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
        Node::Record(fields) => format!("{{{}}}", one_line(fields)?),
        Node::Records(_) => return None,
    })
}

/// A record on one line, when every field is a scalar or a list of them.
fn one_line(fields: &[(String, Node)]) -> Option<String> {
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
                let bare = !text.is_empty() && text.trim() == text && !text.starts_with('"');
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
const LAST: &[&str] = &["detail", "message", "preview", "handle"];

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

/// A row's cells by column, and the tables under it.
fn cells(
    fields: &[(String, Node)],
    prefix: &str,
    row: &mut Vec<(String, String)>,
    under: &mut Vec<(String, Vec<Fields>)>,
) {
    for (key, node) in fields {
        let column = format!("{prefix}{key}");
        match node {
            Node::Records(rows) => under.push((column, rows.clone())),
            Node::Record(inner) => {
                if let [(at, value)] = inner.as_slice()
                    && at == "at"
                {
                    row.push((column, inline(value).unwrap_or_default()));
                    continue;
                }
                // The nested location is the field itself; its other fields are beside it.
                for (k, n) in inner {
                    if k == "at" {
                        if let Some(text) = inline(n) {
                            row.push((column.clone(), text));
                        }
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
            other => row.push((column, inline(other).unwrap_or_default())),
        }
    }
}

fn table(out: &mut String, indent: usize, key: &str, rows: &[Fields]) {
    let pad = " ".repeat(indent);
    let built: Vec<_> = rows
        .iter()
        .map(|fields| {
            let mut row = Vec::new();
            let mut under = Vec::new();
            cells(fields, "", &mut row, &mut under);
            (row, under)
        })
        .collect();
    let mut columns: Vec<String> = Vec::new();
    for (row, _) in &built {
        for (column, _) in row {
            if !columns.contains(column) {
                columns.push(column.clone());
            }
        }
    }
    columns.sort_by_key(|c| column_rank(c));
    if columns.is_empty() {
        writeln!(out, "{pad}{key}: {}", rows.len()).unwrap();
    } else {
        writeln!(
            out,
            "{pad}{key}: {}  (cols: {})",
            rows.len(),
            columns.join(" ")
        )
        .unwrap();
    }
    for (row, under) in built {
        let line: Vec<&str> = columns
            .iter()
            .map(|c| {
                row.iter()
                    .find(|(k, _)| k == c)
                    .map_or("-", |(_, v)| v.as_str())
            })
            .collect();
        // An element of tables alone is a list item.
        if line.is_empty() {
            writeln!(out, "{pad}  -").unwrap();
        } else {
            writeln!(out, "{pad}  {}", line.join(" ")).unwrap();
        }
        for (k, rows) in under {
            table(out, indent + 4, &k, &rows);
        }
    }
}
