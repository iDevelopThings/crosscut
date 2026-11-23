//! The compact rendering of every MCP tool's response, held to the rule in `compact`'s
//! module doc: it drops only what another shown field says, so every fact a model needs is
//! in the text, and a symbol's facts are on one line.

use std::collections::BTreeSet;
use std::path::Path;

use crosscut_mcp::compact;
use crosscut_protocol::{OperationVisitor, visit_operations};
use serde_json::{Map, Value};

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

/// A string as it may appear in the text: bare, or inside a JSON string.
fn shown(text: &str, value: &str) -> bool {
    let quoted = Value::String(value.to_owned()).to_string();
    text.contains(value) || text.contains(&quoted[1..quoted.len() - 1])
}

fn is_bytes(value: &Value) -> bool {
    value
        .as_object()
        .is_some_and(|o| o.len() == 2 && o.contains_key("start") && o.contains_key("end"))
}

fn first_line(map: &Map<String, Value>) -> Option<u64> {
    map.get("span")
        .and_then(|s| s["start"]["line"].as_u64())
        .or_else(|| map.get("lines").and_then(|l| l["first"].as_u64()))
        .or_else(|| map.get("body_lines").and_then(|l| l["first"].as_u64()))
        .or_else(|| map.get("line").and_then(Value::as_u64))
}

/// Checks every fact in `value` against `text`, adding each failure to `missing`.
fn facts(text: &str, key: &str, value: &Value, missing: &mut Vec<String>) {
    let lines: Vec<&str> = text.lines().collect();
    let on_one_line = |parts: &[String]| {
        lines
            .iter()
            .any(|line| parts.iter().all(|part| shown(line, part)))
    };
    let tokens: BTreeSet<&str> = text
        .split(|c: char| c.is_whitespace() || "=,:\"".contains(c))
        .collect();
    match value {
        Value::String(s) => {
            // A block scalar holds each line, indented.
            if !s.lines().all(|line| shown(text, line)) {
                missing.push(format!("{key}: {s}"));
            }
        }
        Value::Number(_) | Value::Bool(_) => {
            let token = value.to_string();
            if !tokens.contains(token.as_str()) && !text.contains(&format!("{key}: {token}")) {
                missing.push(format!("{key}: {token}"));
            }
        }
        Value::Array(items) => {
            // Each list says how many it holds.
            if !items.is_empty() && !text.contains(&format!("{key}: {}", items.len())) {
                let joined = items.iter().all(|i| !i.is_object() && !i.is_array());
                if !joined {
                    missing.push(format!("the count of {key}, {}", items.len()));
                }
            }
            for item in items {
                facts(text, key, item, missing);
            }
        }
        Value::Object(map) => {
            if map.contains_key("complete") && map.contains_key("gaps") {
                let state = if map["complete"] == true {
                    "coverage: complete"
                } else {
                    "coverage: partial"
                };
                if !text.contains(state) {
                    missing.push(format!("{key}: {state}"));
                }
                // Each gap in full, on one line.
                for gap in map["gaps"].as_array().unwrap() {
                    let parts: Vec<String> = gap
                        .as_object()
                        .unwrap()
                        .values()
                        .map(|v| v.as_str().unwrap().to_owned())
                        .collect();
                    if !on_one_line(&parts) {
                        missing.push(format!("the gap {gap} on one line"));
                    }
                }
            }
            // A symbol's name, kind, place and handle together.
            if let (Some(handle), Some(qualified)) = (
                map.get("handle").and_then(Value::as_str),
                map.get("qualified_name").and_then(Value::as_str),
            ) {
                let mut parts = vec![handle.to_owned(), qualified.to_owned()];
                if let Some(kind) = map.get("kind").and_then(Value::as_str) {
                    parts.push(kind.to_owned());
                }
                if let (Some(path), Some(line)) =
                    (map.get("path").and_then(Value::as_str), first_line(map))
                {
                    parts.push(format!("{path}:{line}"));
                }
                if !on_one_line(&parts) {
                    missing.push(format!("the symbol {parts:?} on one line"));
                }
            }
            // A place in lines, with its path.
            if let (Some(path), Some(line)) =
                (map.get("path").and_then(Value::as_str), first_line(map))
                && !shown(text, &format!("{path}:{line}"))
            {
                missing.push(format!("{path}:{line}"));
            }
            for (field, inner) in map {
                // Lines are written as a range, and a span as its two points.
                let range = match field.as_str() {
                    "lines" | "body_lines" if !map.contains_key("span") => {
                        let (first, last) = (&inner["first"], &inner["last"]);
                        Some(if first == last {
                            format!(":{first}")
                        } else {
                            format!(":{first}-{last}")
                        })
                    }
                    "lines" => continue,
                    "span" => Some(format!(
                        ":{}:{}-{}:{}",
                        inner["start"]["line"],
                        inner["start"]["column"],
                        inner["end"]["line"],
                        inner["end"]["column"]
                    )),
                    "line" if map.contains_key("path") => continue,
                    "complete" if map.contains_key("gaps") => continue,
                    _ => None,
                };
                if let Some(range) = range {
                    // Without a path the place starts the cell.
                    let bare = &range[1..];
                    if !text.contains(&range)
                        && !text
                            .lines()
                            .any(|l| l.split_whitespace().any(|c| c.starts_with(bare)))
                    {
                        missing.push(format!("{field}: {range}"));
                    }
                    continue;
                }
                // Byte ranges go where lines say the place; otherwise they stay.
                if is_bytes(inner) {
                    if first_line(map).is_none() {
                        let range = format!("{}..{}", inner["start"], inner["end"]);
                        if !text.contains(&range) {
                            missing.push(format!("{field}: {range}"));
                        }
                    }
                    continue;
                }
                facts(text, field, inner, missing);
            }
        }
        Value::Null => {}
    }
}

fn compact_of(method: &str) -> (Value, String) {
    let shape = compact::shape(method).unwrap();
    let value = fixture(&format!("{}.response", method.replace('.', "_")));
    let text = compact::render(shape, &value);
    (value, text)
}

#[test]
fn compact_keeps_every_fact_of_each_response_fixture() {
    let mut failures = Vec::new();
    for method in methods() {
        let (value, text) = compact_of(method);
        let mut missing = Vec::new();
        facts(&text, "", &value, &mut missing);
        // The header, each on its line.
        if let Some(revision) = value.get("revision") {
            let parts: Vec<String> = match revision {
                Value::Object(map) => map
                    .values()
                    .map(|v| v.as_str().unwrap().to_owned())
                    .collect(),
                other => vec![other.as_str().unwrap().to_owned()],
            };
            let ok = text.lines().any(|line| {
                line.trim_start().starts_with("revision:") && parts.iter().all(|p| line.contains(p))
            });
            if !ok {
                missing.push(format!("revision {parts:?}"));
            }
        }
        if let Some(provenance) = value.get("provenance") {
            let line = format!(
                "provenance: provider={} version={}",
                provenance["provider"].as_str().unwrap(),
                provenance["version"].as_str().unwrap()
            );
            if !text.contains(&line) {
                missing.push(line);
            }
        }
        if let Some(cursor) = value.get("next_cursor").and_then(Value::as_str)
            && !text.contains(&format!("next_cursor: {cursor}\n"))
        {
            missing.push(format!("next_cursor: {cursor}"));
        }
        if !missing.is_empty() {
            failures.push(format!("{method}:\n  {}\n{text}", missing.join("\n  ")));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Compact is smaller than the JSON a client showed before (`Value::to_string`). Run with
/// `CROSSCUT_SIZES=1` and `--nocapture` for the table of sizes.
#[test]
fn compact_is_smaller_than_the_json() {
    let mut table = String::from(
        "| Tool | pretty JSON | JSON | compact | of JSON |
|---|---:|---:|---:|---:|
",
    );
    for method in methods() {
        let (value, text) = compact_of(method);
        let json = value.to_string().len();
        let pretty = serde_json::to_string_pretty(&value).unwrap().len();
        table.push_str(&format!(
            "| {} | {pretty} | {json} | {} | {}% |
",
            method.replace('.', "_"),
            text.len(),
            text.len() * 100 / json
        ));
        assert!(
            text.len() < json,
            "{method}: compact {} ≥ JSON {json}
{text}",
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
        let data = &error["data"];
        let message = error["message"].as_str().unwrap();
        let text = compact::render_error(data, message);
        let mut lines = text.lines();
        let first = lines.next().unwrap();
        assert!(
            first.starts_with(&format!("error: {} ", data["code"].as_str().unwrap()))
                || first == format!("error: {}", data["code"].as_str().unwrap()),
            "{stem}: {text}"
        );
        assert_eq!(lines.next(), Some(message), "{stem}: {text}");
        for (field, value) in data.as_object().unwrap() {
            if field == "code" {
                continue;
            }
            match value {
                Value::String(s) => assert!(
                    first.contains(&format!(
                        "{field}={}",
                        if s.contains(' ') {
                            Value::String(s.clone()).to_string()
                        } else {
                            s.clone()
                        }
                    )),
                    "{stem}: {field} in {text}"
                ),
                Value::Number(_) | Value::Bool(_) => assert!(
                    first.contains(&format!("{field}={value}")),
                    "{stem}: {field} in {text}"
                ),
                _ => {
                    let mut missing = Vec::new();
                    facts(&text, field, value, &mut missing);
                    assert!(missing.is_empty(), "{stem}: {missing:?} in {text}");
                }
            }
        }
    }
    assert!(seen > 10, "the error fixtures are where they were");
}
