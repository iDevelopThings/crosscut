//! `docs/mcp-tools.md`, the reference of every MCP tool, rendered from the catalog the server
//! lists so the doc is exactly what a model sees. Set `CROSSCUT_BLESS=1` to rewrite it after an
//! intended change.
//!
//! A tool's name, description, annotation and parameters come from its listed [`Tool`]. The
//! tools carry no output schema (a compact result has no structured content, and an error
//! result's is the error data, not the response), so each output, and every type the doc
//! links to, comes from the protocol's wire schema: the one owner of the response schemas,
//! from which the direct client's types are generated too. Each example result is the compact
//! text the server writes for that tool's wire fixture.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;

use crosscut_mcp::{Format, McpServer, compact, error_result, lean_schema, tool_name, tool_result};
use crosscut_protocol::{Calls, WireError, wire_schema};
use rmcp::model::CallToolResult;
use serde_json::{Map, Value};

/// A wire fixture the protocol's own tests bless from domain values through the real
/// conversion, so an example is a real output. Every tool must have both of its own.
fn fixture(name: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../protocol/fixtures")
        .join(format!("{name}.json"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| {
        panic!(
            "no wire fixture {}: {e}; add it to crates/protocol/tests/wire.rs, as the other \
             operations do, and bless it",
            path.display()
        )
    });
    serde_json::from_str(&text).unwrap()
}

/// Text that stands for a text block holding the structured content as compact JSON.
const SAME_AS_STRUCTURED: &str = "<structuredContent as compact JSON>";

/// A tool result as a client receives it, with the text block that only repeats the
/// structured content shortened to a placeholder.
fn shown(result: &CallToolResult) -> Value {
    let compact = result.structured_content.as_ref().map(Value::to_string);
    let mut value = serde_json::to_value(result).unwrap();
    for block in value["content"].as_array_mut().unwrap() {
        if block["text"].as_str().map(str::to_owned) == compact {
            block["text"] = Value::String(SAME_AS_STRUCTURED.to_owned());
        }
    }
    value
}

/// Most array elements an example shows; the rest are counted in a comment. One element
/// more is shown rather than counted.
const SHOWN_ELEMENTS: usize = 2;

/// A compact result's text as a fenced block.
fn text_block(out: &mut String, result: &CallToolResult) {
    assert!(
        result.structured_content.is_none(),
        "a compact result has no structured content"
    );
    let [block] = result.content.as_slice() else {
        panic!("a compact result is one text block")
    };
    let text = &block.as_text().expect("a text block").text;
    write!(out, "```text\n{text}```\n\n").unwrap();
}

/// A JSON value as a fenced block, two-space indented like the fixtures, long arrays cut.
fn jsonc(out: &mut String, value: &Value) {
    fn write(out: &mut String, value: &Value, indent: usize) {
        let pad = "  ".repeat(indent + 1);
        let end = "  ".repeat(indent);
        match value {
            Value::Array(items) if !items.is_empty() => {
                out.push_str("[\n");
                let kept = if items.len() > SHOWN_ELEMENTS + 1 {
                    SHOWN_ELEMENTS
                } else {
                    items.len()
                };
                for (i, item) in items[..kept].iter().enumerate() {
                    out.push_str(&pad);
                    write(out, item, indent + 1);
                    out.push_str(if i + 1 < kept { ",\n" } else { "\n" });
                }
                if items.len() > kept {
                    writeln!(out, "{pad}// … {} more", items.len() - kept).unwrap();
                }
                write!(out, "{end}]").unwrap();
            }
            Value::Object(fields) if !fields.is_empty() => {
                out.push_str("{\n");
                for (i, (key, field)) in fields.iter().enumerate() {
                    write!(out, "{pad}{}: ", Value::String(key.clone())).unwrap();
                    write(out, field, indent + 1);
                    out.push_str(if i + 1 < fields.len() { ",\n" } else { "\n" });
                }
                write!(out, "{end}}}").unwrap();
            }
            other => out.push_str(&other.to_string()),
        }
    }
    out.push_str("```jsonc\n");
    write(out, value, 0);
    out.push_str("\n```\n\n");
}

struct NoCalls;

impl Calls for NoCalls {
    fn call(
        &self,
        method: &str,
        _: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, WireError>> + Send + 'static>> {
        panic!("the doc renderer calls nothing, but {method} was called")
    }
}

const DOC: &str = "docs/mcp-tools.md";
const BLESS: &str = "CROSSCUT_BLESS=1 cargo test -p crosscut-mcp --test tools_doc";

#[test]
fn the_checked_in_mcp_tools_doc_is_current() {
    let actual = render();
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(DOC);
    if std::env::var_os("CROSSCUT_BLESS").is_some() {
        std::fs::write(&path, &actual).unwrap();
    }
    let expected = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("missing {DOC}: {e}; rerun with CROSSCUT_BLESS=1"));
    assert!(
        expected.replace("\r\n", "\n") == actual,
        "{DOC} is stale; rerun with CROSSCUT_BLESS=1 ({BLESS})"
    );
}

/// Every named type the doc can link to: the wire schema's, which the tools' input schemas
/// must agree with.
#[derive(Default)]
struct Defs(BTreeMap<String, Value>);

impl Defs {
    fn add(&mut self, defs: &Map<String, Value>) {
        for (name, schema) in defs {
            match self.0.get(name) {
                Some(known) => assert_eq!(
                    known, schema,
                    "{name} has two schemas; the doc would need a section for each"
                ),
                None => {
                    self.0.insert(name.clone(), schema.clone());
                }
            }
        }
    }

    fn get(&self, name: &str) -> &Value {
        self.0
            .get(name)
            .unwrap_or_else(|| panic!("no definition {name}"))
    }

    /// A definition with no structure of its own (an ID string, a revision string) reads
    /// better as its scalar where it is used than as a section.
    fn is_scalar(&self, name: &str) -> bool {
        let schema = self.get(name);
        ["properties", "oneOf", "anyOf", "enum", "items"]
            .iter()
            .all(|key| schema.get(*key).is_none())
            && schema["type"].as_str().is_some_and(|t| t != "object")
    }
}

fn ref_name(schema: &Value) -> Option<&str> {
    schema["$ref"].as_str()?.strip_prefix("#/$defs/")
}

fn link(name: &str) -> String {
    format!("[`{name}`](#{})", name.to_lowercase())
}

/// One line of a description, for a table cell: wrapped lines joined, paragraphs kept apart.
fn cell(text: &str) -> String {
    text.split("\n\n")
        .map(|paragraph| paragraph.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect::<Vec<_>>()
        .join("<br><br>")
        .replace('|', "\\|")
}

/// A constant as written in JSON, but a string without its quotes.
fn literal(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn description(schema: &Value) -> Option<&str> {
    schema["description"].as_str()
}

/// The keywords the doc shows. Any other would be dropped from it without a word, so a
/// schema that uses one fails the render instead, until the renderer learns to show it.
const SHOWN: &[&str] = &[
    "$schema",
    "$defs",
    "$ref",
    "description",
    "type",
    "properties",
    "required",
    "additionalProperties",
    "items",
    "anyOf",
    "oneOf",
    "enum",
    "const",
    "pattern",
    "default",
    // Of an integer only, where they say no more than its width and sign.
    "format",
    "minimum",
];

fn check(schema: &Value) {
    let Some(object) = schema.as_object() else {
        return;
    };
    let unshown: Vec<&String> = object
        .keys()
        .filter(|key| !SHOWN.contains(&key.as_str()))
        .collect();
    assert!(
        unshown.is_empty(),
        "the doc renderer does not show {unshown:?}, in {schema}"
    );
    if object.contains_key("format") || object.contains_key("minimum") {
        let integer = match &schema["type"] {
            Value::String(kind) => kind == "integer",
            Value::Array(kinds) => kinds.iter().all(|k| k == "integer" || k == "null"),
            _ => false,
        };
        assert!(integer, "an unshown format or bound, in {schema}");
    }
    if object.contains_key("properties") {
        assert!(
            !schema["additionalProperties"].is_object(),
            "a map beside named fields, in {schema}"
        );
    }
}

/// The schema without a null alternative, and whether there was one.
fn without_null(schema: &Value) -> (&Value, bool) {
    if let Some(any) = schema["anyOf"].as_array() {
        let rest: Vec<&Value> = any.iter().filter(|s| s["type"] != "null").collect();
        if rest.len() == 1 && any.len() == 2 {
            return (rest[0], true);
        }
    }
    (schema, false)
}

struct Renderer<'a> {
    defs: &'a Defs,
    /// The error data, written under Errors rather than as a type.
    error: &'a str,
    /// Sections the doc links to and so must render.
    used: BTreeSet<String>,
}

impl Renderer<'_> {
    fn use_def(&mut self, name: &str) {
        if self.defs.is_scalar(name) || !self.used.insert(name.to_owned()) {
            return;
        }
        // Mark what it links to now, so the Types section is closed before it is written.
        let schema = self.defs.get(name).clone();
        let mut ignored = String::new();
        self.definition(&mut ignored, &schema);
    }

    /// A type as one table cell: a link for a named type, the scalar otherwise.
    fn type_label(&mut self, schema: &Value) -> String {
        check(schema);
        let (schema, _) = without_null(schema);
        check(schema);
        if let Some(name) = ref_name(schema) {
            if self.defs.is_scalar(name) {
                return self.type_label(&self.defs.get(name).clone());
            }
            if name == self.error {
                return format!("[`{name}`](#errors)");
            }
            self.use_def(name);
            return link(name);
        }
        if let Some(value) = schema.get("const") {
            return format!("`{}`", literal(value));
        }
        if let Some(values) = schema["enum"].as_array() {
            return values
                .iter()
                .map(|v| format!("`{}`", literal(v)))
                .collect::<Vec<_>>()
                .join(" \\| ");
        }
        if let Some(any) = schema["anyOf"].as_array().or(schema["oneOf"].as_array()) {
            return any
                .iter()
                .map(|s| self.type_label(s))
                .collect::<Vec<_>>()
                .join(" or ");
        }
        let kinds: Vec<&str> = match &schema["type"] {
            Value::String(kind) => vec![kind.as_str()],
            Value::Array(kinds) => kinds
                .iter()
                .filter_map(Value::as_str)
                .filter(|k| *k != "null")
                .collect(),
            _ => vec![],
        };
        match kinds.as_slice() {
            ["array"] => format!("array of {}", self.type_label(&schema["items"])),
            ["object"] => match schema.get("additionalProperties") {
                Some(Value::Object(_)) if schema.get("properties").is_none() => format!(
                    "map of string to {}",
                    self.type_label(&schema["additionalProperties"])
                ),
                _ => "object".to_owned(),
            },
            ["integer"] => match schema["minimum"].as_u64() {
                Some(min) if min > 0 => format!("integer ≥ {min}"),
                _ => "integer".to_owned(),
            },
            ["string"] => match schema["pattern"].as_str() {
                Some(pattern) => format!("string `{pattern}`"),
                None => "string".to_owned(),
            },
            [kind] => (*kind).to_owned(),
            [] => {
                let keys = schema.as_object().map_or(0, |o| {
                    o.keys().filter(|k| k.as_str() != "description").count()
                });
                assert_eq!(keys, 0, "a schema the doc cannot name, {schema}");
                "any".to_owned()
            }
            many => many.join(" or "),
        }
    }

    /// The fields of an object as table rows, inline objects expanded under `prefix`.
    fn rows(&mut self, out: &mut Vec<[String; 4]>, prefix: &str, schema: &Value, skip: &str) {
        check(schema);
        let Some(properties) = schema["properties"].as_object() else {
            return;
        };
        let required: BTreeSet<&str> = schema["required"]
            .as_array()
            .map(|r| r.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        for (name, field) in properties {
            if name == skip {
                continue;
            }
            check(field);
            let (inner, nullable) = without_null(field);
            let mut need = if required.contains(name.as_str()) && !nullable {
                "required".to_owned()
            } else {
                "optional".to_owned()
            };
            if let Some(default) = field.get("default") {
                write!(need, ", default `{}`", literal(default)).unwrap();
            }
            // A field without its own words takes an ID's or a revision's, which are written in
            // place rather than linked.
            let scalar = ref_name(inner)
                .filter(|name| self.defs.is_scalar(name))
                .map(|name| self.defs.get(name));
            let text = description(field)
                .or_else(|| description(inner))
                .or_else(|| scalar.and_then(description))
                .map(cell)
                .unwrap_or_default();
            let path = format!("{prefix}{name}");
            // An object written in place has no section; its fields follow it.
            let (nested, nested_path) =
                if inner["type"] == "object" && inner.get("properties").is_some() {
                    (Some(inner), format!("{path}."))
                } else if inner["type"] == "array" && inner["items"].get("properties").is_some() {
                    (Some(&inner["items"]), format!("{path}[]."))
                } else {
                    (None, String::new())
                };
            let label = match nested {
                Some(_) if inner["type"] == "array" => "array of object".to_owned(),
                Some(_) => "object".to_owned(),
                None => self.type_label(field),
            };
            out.push([format!("`{path}`"), label, need, text]);
            if let Some(nested) = nested {
                self.rows(out, &nested_path, nested, "");
            }
        }
    }

    fn table(&mut self, out: &mut String, schema: &Value, skip: &str) {
        let mut rows = Vec::new();
        self.rows(&mut rows, "", schema, skip);
        if rows.is_empty() {
            out.push_str("None.\n\n");
            return;
        }
        out.push_str("| Name | Type | Required | Description |\n|---|---|---|---|\n");
        for [name, kind, need, text] in rows {
            writeln!(out, "| {name} | {kind} | {need} | {text} |").unwrap();
        }
        out.push('\n');
    }

    /// The property every variant fixes to a constant, if the union is tagged.
    fn tag(variants: &[Value]) -> Option<String> {
        let first = variants.first()?["properties"].as_object()?;
        first
            .iter()
            .find(|(name, _)| {
                variants
                    .iter()
                    .all(|v| v["properties"][name.as_str()].get("const").is_some())
            })
            .map(|(name, _)| name.clone())
    }

    /// One variant of a tagged union: a heading, then its fields and any union inside it,
    /// whose variants are listed with their fields in line.
    fn variant(&mut self, out: &mut String, variant: &Value, tag: &str) {
        check(variant);
        let value = literal(&variant["properties"][tag]["const"]);
        writeln!(out, "**`{tag}`: `{value}`**\n").unwrap();
        if let Some(text) = description(variant) {
            writeln!(out, "{}\n", text.trim()).unwrap();
        }
        if variant["properties"].as_object().map_or(0, Map::len) > 1 {
            self.table(out, variant, tag);
        }
        let Some(inner) = variant["oneOf"].as_array() else {
            return;
        };
        let inner_tag = Self::tag(inner).expect("a union inside a variant is tagged");
        writeln!(out, "And one of these, told apart by `{inner_tag}`:\n").unwrap();
        for case in inner {
            let mut rows = Vec::new();
            self.rows(&mut rows, "", case, &inner_tag);
            let value = literal(&case["properties"][inner_tag.as_str()]["const"]);
            let mut line = format!("- `{inner_tag}`: `{value}`");
            if !rows.is_empty() {
                let fields: Vec<String> = rows
                    .iter()
                    .map(|[name, kind, need, _]| {
                        let need = if need == "required" { "" } else { ", optional" };
                        format!("{name} ({kind}{need})")
                    })
                    .collect();
                write!(line, ", with {}", fields.join(", ")).unwrap();
            }
            if let Some(text) = description(case) {
                write!(line, ". {}", cell(text)).unwrap();
            }
            writeln!(out, "{line}").unwrap();
        }
        out.push('\n');
    }

    /// The body of a type's section, or of an inline object's.
    fn definition(&mut self, out: &mut String, schema: &Value) {
        check(schema);
        if let Some(text) = description(schema) {
            writeln!(out, "{}\n", text.trim()).unwrap();
        }
        if schema.get("properties").is_some() {
            self.table(out, schema, "");
        }
        if let Some(values) = schema["enum"].as_array() {
            out.push_str("One of: ");
            let values: Vec<String> = values.iter().map(|v| format!("`{}`", literal(v))).collect();
            writeln!(out, "{}.\n", values.join(", ")).unwrap();
        }
        let Some(variants) = schema["oneOf"].as_array() else {
            return;
        };
        // Plain values, some documented one by one and the rest together.
        if variants
            .iter()
            .all(|v| v.get("const").is_some() || v.get("enum").is_some())
        {
            out.push_str("One of:\n\n| Value | Description |\n|---|---|\n");
            for variant in variants {
                check(variant);
                let text = description(variant).map(cell).unwrap_or_default();
                let values = match variant["enum"].as_array() {
                    Some(values) => values.clone(),
                    None => vec![variant["const"].clone()],
                };
                for value in values {
                    writeln!(out, "| `{}` | {text} |", literal(&value)).unwrap();
                }
            }
            out.push('\n');
            return;
        }
        match Self::tag(variants) {
            Some(tag) => {
                let also = if schema.get("properties").is_some() {
                    "Also one of these"
                } else {
                    "One of these"
                };
                writeln!(out, "{also}, told apart by `{tag}`:\n").unwrap();
                for variant in variants {
                    self.variant(out, variant, &tag);
                }
            }
            None => {
                out.push_str("One of:\n\n");
                for variant in variants {
                    let mut line = self.type_label(variant);
                    if let Some(text) = description(variant) {
                        write!(line, ": {}", cell(text)).unwrap();
                    }
                    writeln!(out, "- {line}").unwrap();
                }
                out.push('\n');
            }
        }
    }
}

fn render() -> String {
    let tools = McpServer::new(Arc::new(NoCalls)).tools().to_vec();
    let wire = wire_schema();
    let operations = wire["operations"].as_array().unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t.name.as_ref()).collect();
    let methods: Vec<String> = operations
        .iter()
        .map(|o| tool_name(o["method"].as_str().unwrap()))
        .collect();
    assert_eq!(
        names, methods,
        "the catalog is the wire schema's operation list"
    );
    let responses: Vec<&Value> = operations.iter().map(|o| &o["response"]).collect();
    let error = &wire["messages"]["error_data"];

    let mut defs = Defs::default();
    // As a tool lists them: the doc shows what a model is sent.
    let mut wire_defs = wire["$defs"].as_object().unwrap().clone();
    lean_schema(&mut wire_defs);
    defs.add(&wire_defs);
    for tool in &tools {
        if let Some(Value::Object(tool_defs)) = tool.input_schema.get("$defs") {
            defs.add(tool_defs);
        }
    }

    let error_name = ref_name(error).expect("ErrorData is a named type");
    let mut r = Renderer {
        defs: &defs,
        error: error_name,
        used: BTreeSet::new(),
    };
    let mut body = String::new();
    body.push_str("## Tools\n\n");
    for (tool, response) in tools.iter().zip(&responses) {
        let name = tool.name.as_ref();
        let read_only = tool
            .annotations
            .as_ref()
            .and_then(|a| a.read_only_hint)
            .unwrap_or(false);
        writeln!(body, "### {name}\n").unwrap();
        writeln!(
            body,
            "{}\n",
            tool.description.as_deref().unwrap_or("").trim()
        )
        .unwrap();
        writeln!(
            body,
            "Read-only: **{}**{}\n",
            if read_only { "yes" } else { "no" },
            if read_only {
                " (`readOnlyHint`; a client may run it beside other calls)"
            } else {
                ""
            }
        )
        .unwrap();
        writeln!(
            body,
            "Loaded up front: {}\n",
            if always_load(tool) {
                "**yes** (`_meta` `anthropic/alwaysLoad`: Claude Code puts its schema in the prompt)"
            } else {
                "**no** (Claude Code finds it through tool search)"
            }
        )
        .unwrap();
        body.push_str("#### Parameters\n\n");
        let input = Value::Object((*tool.input_schema).clone());
        r.table(&mut body, &input, "");
        body.push_str("#### Output\n\n");

        // The response type is the output itself, so it is written here, not linked.
        let response = match ref_name(response) {
            Some(def) => defs.get(def),
            None => response,
        };
        r.table(&mut body, response, "");
        if response.get("oneOf").is_some() {
            let mut rest = String::new();
            let mut stripped = response.clone();
            stripped.as_object_mut().unwrap().remove("properties");
            stripped.as_object_mut().unwrap().remove("description");
            r.definition(&mut rest, &stripped);
            body.push_str(&rest);
        }
        body.push_str("#### Example\n\nArguments:\n\n");
        let request = fixture(&format!("{name}.request"));
        jsonc(&mut body, &request);
        body.push_str("Result:\n\n");
        let method = operations
            .iter()
            .map(|o| o["method"].as_str().unwrap())
            .find(|method| tool_name(method) == name)
            .unwrap();
        let response = fixture(&format!("{name}.response"));
        let shape = compact::shape(method).unwrap();
        text_block(
            &mut body,
            &tool_result(
                shape,
                Ok(response),
                Format::Compact,
                request["workspace_id"].as_str(),
            ),
        );
    }

    // The error data is written under Errors, not linked, and before the Types so the types
    // it names have sections.
    let mut errors = String::new();
    let gone: WireError = serde_json::from_value(fixture("error_workspace_gone")).unwrap();
    errors.push_str("For example, a call naming a workspace whose checkout was deleted:\n\n");
    text_block(&mut errors, &error_result(&gone, Format::Compact));
    errors.push_str("And with `format: \"json\"`:\n\n");
    jsonc(&mut errors, &shown(&error_result(&gone, Format::Json)));
    r.definition(&mut errors, &defs.get(error_name).clone());

    let written = r.used.clone();
    let mut types = String::new();
    for name in &written {
        writeln!(types, "### {name}\n").unwrap();
        r.definition(&mut types, &defs.get(name).clone());
    }
    assert_eq!(&written, &r.used, "a section links to a type with none");

    let mut doc = String::new();
    writeln!(
        doc,
        "# MCP tools\n\n\
         <!-- Generated by crates/mcp/tests/tools_doc.rs from the tools the server lists. \
         Do not edit; rerun `{BLESS}`. -->\n\n\
         Crosscut serves {} tools over MCP, one per protocol operation (the direct client's \
         management methods are not tools). A tool's parameters are its input schema. Call \
         `workspace_open` first and pass its `workspace_id` to the others.\n\n\
         Every tool also takes `format`. By default, `compact`, a result is one text block \
         holding the output as terse text, with no structured content. A field is a \
         `key: value` line, an object of scalars one line of `key=value` pairs, and an array \
         of objects `name: N  (cols: …)` followed by one row per element, with `-` where an \
         element lacks a field and a JSON string where a cell holds spaces. A place is one \
         `at` cell, `path:first-last` or `path:line:column-line:column`, in place of its byte \
         ranges; the symbols an edge names are `#n`, each listed once under `refs`. Handles, \
         IDs and cursors are whole. With `format: \"json\"` the output is the structured \
         content instead, and the text block holds it again as JSON.\n\n\
         Each example is the protocol's wire fixture for that tool, as the compact text a \
         model receives: the values (the `toy` language, the IDs, the paths) are synthetic, but \
         the shapes are exact. The arguments cut an array of more than {} elements after \
         {SHOWN_ELEMENTS}, counting the rest in a `// …` comment; the fixtures in \
         `crates/protocol/fixtures` are whole, and are the json form.\n",
        tools.len(),
        SHOWN_ELEMENTS + 1
    )
    .unwrap();
    doc.push_str("| Tool | Read-only | Loaded up front |\n|---|---|---|\n");
    for tool in &tools {
        let name = tool.name.as_ref();
        let read_only = tool
            .annotations
            .as_ref()
            .and_then(|a| a.read_only_hint)
            .unwrap_or(false);
        writeln!(
            doc,
            "| [`{name}`](#{name}) | {} | {} |",
            if read_only { "yes" } else { "no" },
            if always_load(tool) { "yes" } else { "no" }
        )
        .unwrap();
    }
    doc.push('\n');
    doc.push_str(&body);
    writeln!(
        doc,
        "## Errors\n\n\
         A failed call is an error tool result (`isError: true`). Its typed error data is an \
         object whose `code` string names the failure, with that failure's fields beside it \
         ([ADR 0002, Transport](decisions/0002-identity-transport-and-backends.md)). In \
         compact the text's first line is `error:`, the code and those fields as `key=value`, \
         and its second the human message; in json the data is the structured content and \
         the message the first text block. Branch on `code`, never on the message. A tool name the server does not list fails the same way with \
         `unknown_method`.\n\n\
         Only a call the client itself cancels through MCP ends as a protocol error rather than \
         a tool result. A call the daemon stops, such as when it shuts down, still answers \
         `cancelled`, and one that runs out of time answers `deadline_exceeded`, both as error \
         tool results.\n\n\
         {errors}"
    )
    .unwrap();
    doc.push_str("## Types\n\n");
    doc.push_str(&types);
    let doc = doc.trim_end().to_owned() + "\n";
    // No trailing spaces from empty description cells.
    doc.lines()
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join("\n")
        + "\n"
}

/// Whether the tool is marked for Claude Code to load up front.
fn always_load(tool: &rmcp::model::Tool) -> bool {
    tool.meta
        .as_ref()
        .and_then(|meta| meta.0.get("anthropic/alwaysLoad"))
        == Some(&Value::Bool(true))
}
