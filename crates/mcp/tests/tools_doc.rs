//! `docs/mcp-tools.md`, the reference of every MCP tool, rendered from the catalog the server
//! lists so the doc is exactly what a model sees. Set `CROSSCUT_BLESS=1` to rewrite it after an
//! intended change.
//!
//! A tool's name, description, annotation and parameters come from its listed [`Tool`]. The
//! tools carry no output schema (an error result's structured content is the error data, not
//! the response), so the output comes from the same operation list, through the serialize
//! contract the server writes.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;

use crosscut_mcp::{McpServer, tool_name};
use crosscut_protocol::{Calls, ErrorData, OperationVisitor, WireError, visit_operations};
use schemars::JsonSchema;
use schemars::generate::{SchemaGenerator, SchemaSettings};
use serde_json::{Map, Value};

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

/// The response type of each operation, keyed by tool name, from one generator so a type
/// several responses share is one definition.
struct Responses {
    generator: SchemaGenerator,
    by_tool: HashMap<String, Value>,
    order: Vec<String>,
}

impl OperationVisitor for Responses {
    fn operation<Request, Response>(&mut self, method: &'static str, _: &'static str)
    where
        Request: JsonSchema + 'static,
        Response: JsonSchema + 'static,
    {
        let schema = self.generator.subschema_for::<Response>().to_value();
        self.by_tool.insert(tool_name(method), schema);
        self.order.push(tool_name(method));
    }
}

/// Every named type the doc can link to, from the tools' input schemas and the responses.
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
        let (schema, _) = without_null(schema);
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
                .map(|v| format!("`{v}`"))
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
            [] => "any".to_owned(),
            many => many.join(" or "),
        }
    }

    /// The fields of an object as table rows, inline objects expanded under `prefix`.
    fn rows(&mut self, out: &mut Vec<[String; 4]>, prefix: &str, schema: &Value, skip: &str) {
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
            let (inner, nullable) = without_null(field);
            let mut need = if required.contains(name.as_str()) && !nullable {
                "required".to_owned()
            } else {
                "optional".to_owned()
            };
            if let Some(default) = field.get("default") {
                write!(need, ", default `{}`", literal(default)).unwrap();
            }
            let text = description(field)
                .or_else(|| description(inner))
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
    let mut responses = Responses {
        generator: SchemaSettings::draft2020_12()
            .for_serialize()
            .into_generator(),
        by_tool: HashMap::new(),
        order: Vec::new(),
    };
    visit_operations(&mut responses);
    let names: Vec<&str> = tools.iter().map(|t| t.name.as_ref()).collect();
    assert_eq!(names, responses.order, "the catalog is the operation list");
    let error = responses.generator.subschema_for::<ErrorData>().to_value();

    let mut defs = Defs::default();
    for tool in &tools {
        if let Some(Value::Object(tool_defs)) = tool.input_schema.get("$defs") {
            defs.add(tool_defs);
        }
    }
    defs.add(&responses.generator.take_definitions(true));

    let error_name = ref_name(&error).expect("ErrorData is a named type");
    let mut r = Renderer {
        defs: &defs,
        error: error_name,
        used: BTreeSet::new(),
    };
    let mut body = String::new();
    body.push_str("## Tools\n\n");
    for tool in &tools {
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
        body.push_str("#### Parameters\n\n");
        let input = Value::Object((*tool.input_schema).clone());
        r.table(&mut body, &input, "");
        body.push_str("#### Output\n\n");
        let response = &responses.by_tool[name];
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
    }

    // The error data is written under Errors, not linked, and before the Types so the types
    // it names have sections.
    let mut errors = String::new();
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
         management methods are not tools). A tool's parameters are its input schema; a \
         successful call's structured content is its output. Call `workspace_open` first and \
         pass its `workspace_id` to the others.\n",
        tools.len()
    )
    .unwrap();
    doc.push_str("| Tool | Read-only |\n|---|---|\n");
    for tool in &tools {
        let name = tool.name.as_ref();
        let read_only = tool
            .annotations
            .as_ref()
            .and_then(|a| a.read_only_hint)
            .unwrap_or(false);
        writeln!(
            doc,
            "| [`{name}`](#{name}) | {} |",
            if read_only { "yes" } else { "no" }
        )
        .unwrap();
    }
    doc.push('\n');
    doc.push_str(&body);
    writeln!(
        doc,
        "## Errors\n\n\
         A failed call is an error tool result (`isError: true`) whose first text block is the \
         human message and whose structured content is the typed error data: an object whose \
         `code` string names the failure, with that failure's fields beside it ([ADR 0002, \
         Transport](decisions/0002-identity-transport-and-backends.md)). Branch on `code`, \
         never on the message. A tool name the server does not list fails the same way with \
         `unknown_method`. A cancelled call is an MCP protocol error, not a tool result.\n\n\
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
