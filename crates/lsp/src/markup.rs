//! What the worker reads out of servers' hover text and symbol kinds, by the protocol's own
//! conventions rather than any one server's.

use crosscut_contracts::graph::SymbolKind;
use serde_json::Value;

/// A hover's `contents` as a signature and documentation. Every shape the protocol allows is
/// read as markdown: a `MarkupContent`, a `MarkedString` (a markdown string or a `{language,
/// value}` code block) or a list of them. The leading fenced code blocks, before any prose,
/// are the signature, joined by a line break; the rest, without the rules servers put between
/// sections, is the documentation. Plain text has no signature.
pub(crate) fn hover_parts(contents: &Value) -> (Option<String>, Option<String>) {
    let markdown = match contents {
        Value::Object(object)
            if object.get("kind").and_then(Value::as_str) == Some("plaintext") =>
        {
            let text = object
                .get("value")
                .and_then(Value::as_str)
                .unwrap_or_default();
            return (None, non_empty(text.trim()));
        }
        Value::Array(items) => items.iter().map(marked).collect::<Vec<_>>().join("\n\n"),
        other => marked(other),
    };
    split(&markdown)
}

fn marked(item: &Value) -> String {
    match item {
        Value::String(text) => text.clone(),
        Value::Object(object) => {
            let value = object
                .get("value")
                .and_then(Value::as_str)
                .unwrap_or_default();
            match object.get("language").and_then(Value::as_str) {
                Some(language) => format!("```{language}\n{value}\n```"),
                None => value.to_owned(),
            }
        }
        _ => String::new(),
    }
}

fn split(markdown: &str) -> (Option<String>, Option<String>) {
    let lines: Vec<&str> = markdown.lines().collect();
    let mut at = 0;
    let mut blocks = Vec::new();
    loop {
        while at < lines.len() && (lines[at].trim().is_empty() || rule(lines[at])) {
            at += 1;
        }
        let Some(fence) = lines.get(at).and_then(|line| opening(line)) else {
            break;
        };
        let start = at + 1;
        let mut end = start;
        while end < lines.len() && !lines[end].trim_start().starts_with(fence) {
            end += 1;
        }
        blocks.push(lines[start..end.min(lines.len())].join("\n"));
        at = end + 1;
    }
    let mut rest: Vec<&str> = lines.get(at..).unwrap_or_default().to_vec();
    while rest
        .first()
        .is_some_and(|line| line.trim().is_empty() || rule(line))
    {
        rest.remove(0);
    }
    while rest
        .last()
        .is_some_and(|line| line.trim().is_empty() || rule(line))
    {
        rest.pop();
    }
    let signature = blocks
        .iter()
        .map(|block| block.trim_end())
        .filter(|block| !block.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    (non_empty(&signature), non_empty(rest.join("\n").trim()))
}

/// The fence a line opens a code block with, if it does.
fn opening(line: &str) -> Option<&'static str> {
    let line = line.trim_start();
    ["```", "~~~"]
        .into_iter()
        .find(|fence| line.starts_with(fence))
}

fn rule(line: &str) -> bool {
    let line = line.trim();
    line.len() >= 3
        && ['-', '*', '_']
            .iter()
            .any(|&mark| line.chars().all(|c| c == mark))
}

fn non_empty(text: &str) -> Option<String> {
    (!text.is_empty()).then(|| text.to_owned())
}

/// A protocol `SymbolKind` number as the graph's kinds name it. The protocol's kinds the
/// graph has no word for keep the protocol's name.
pub(crate) fn symbol_kind(kind: Option<u64>) -> SymbolKind {
    let other = |word: &str| SymbolKind::Other(word.to_owned());
    match kind {
        Some(1) => other("file"),
        Some(2 | 4) => SymbolKind::Module,
        Some(3) => SymbolKind::Namespace,
        Some(5 | 10 | 23 | 26) => SymbolKind::Type,
        Some(6) => SymbolKind::Method,
        Some(7) => SymbolKind::Property,
        Some(8) => SymbolKind::Field,
        Some(9) => other("constructor"),
        Some(11) => SymbolKind::Interface,
        Some(12) => SymbolKind::Function,
        Some(13) => SymbolKind::Variable,
        Some(14) => SymbolKind::Constant,
        Some(22) => other("enum_member"),
        Some(24) => other("event"),
        Some(25) => other("operator"),
        _ => other("unknown"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn leading_code_blocks_are_the_signature_and_the_rest_the_documentation() {
        // A fence, a rule and a link after it.
        let (signature, documentation) = hover_parts(&json!({
            "kind": "markdown",
            "value": "```toy\nfunc Scale(s Square, k float64) float64\n```\n\n---\n\nScale multiplies.\n\n```toy\nexample()\n```\n\n---\n\n[link](x)"
        }));
        assert_eq!(
            signature.as_deref(),
            Some("func Scale(s Square, k float64) float64")
        );
        assert_eq!(
            documentation.as_deref(),
            Some("Scale multiplies.\n\n```toy\nexample()\n```\n\n---\n\n[link](x)")
        );
        // Two leading blocks, then nothing.
        let (signature, documentation) = hover_parts(&json!(
            "\n```toy\n(alias) function add(): number\n```\n```toy\nimport add\n```\n"
        ));
        assert_eq!(
            signature.as_deref(),
            Some("(alias) function add(): number\nimport add")
        );
        assert_eq!(documentation, None);
        // Marked strings, a code block first.
        let (signature, documentation) =
            hover_parts(&json!([{"language": "toy", "value": "int x"}, "The count."]));
        assert_eq!(signature.as_deref(), Some("int x"));
        assert_eq!(documentation.as_deref(), Some("The count."));
        // Plain text and prose first have no signature.
        assert_eq!(
            hover_parts(&json!({"kind": "plaintext", "value": " int x \n"})),
            (None, Some("int x".to_owned()))
        );
        assert_eq!(
            hover_parts(&json!("Prose.\n```c\nint x;\n```")),
            (None, Some("Prose.\n```c\nint x;\n```".to_owned()))
        );
    }
}
