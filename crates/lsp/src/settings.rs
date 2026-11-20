//! The `server` block a plugin's table of `crosscut.toml` may hold, the same for every server
//! a plugin describes with [`LspServer`](crate::LspServer)
//! ([ADR 0004 §2](../../../docs/decisions/0004-project-configuration.md#2-shape)).
//!
//! Checked when the file is read. Applied when a view's server is launched, which lands with
//! the first semantic query that uses it.

use std::collections::BTreeMap;

use crosscut_contracts::settings::{SettingValue, SettingsProblem};

/// The key of the block in a plugin's table.
pub const SERVER_KEY: &str = "server";

/// Every problem with a `server` block: `args` a list of strings, `environment` a table of
/// strings, `settings` a table of `workspace/configuration` answers by section, `unset` a
/// list of sections. Keys are relative to the block.
pub fn check_server(block: &SettingValue) -> Vec<SettingsProblem> {
    let Some(table) = block.as_table() else {
        return vec![SettingsProblem::new(
            "",
            format!("is {}, not a table", block.kind()),
        )];
    };
    let mut problems = Vec::new();
    for (key, value) in table {
        match key.as_str() {
            "args" | "unset" => problems.extend(strings(value).into_iter().map(|p| p.under(key))),
            "environment" => match value.as_table() {
                Some(variables) => {
                    for (name, value) in variables {
                        if value.as_str().is_none() {
                            problems.push(SettingsProblem::new(
                                format!("{key}.{name}"),
                                format!("is {}, not a string", value.kind()),
                            ));
                        }
                    }
                }
                None => problems.push(not_a_table(key, value)),
            },
            "settings" => {
                if value.as_table().is_none() {
                    problems.push(not_a_table(key, value));
                }
            }
            _ => problems.push(unknown(key)),
        }
    }
    problems
}

/// Every problem with a plugin's table whose only keys are `allowed` and the `server` block.
/// `check` judges each allowed key's value.
pub fn check_table(
    table: &SettingValue,
    allowed: &[&str],
    check: &dyn Fn(&str, &SettingValue) -> Option<String>,
) -> Vec<SettingsProblem> {
    let Some(entries): Option<&BTreeMap<String, SettingValue>> = table.as_table() else {
        return vec![SettingsProblem::new(
            "",
            format!("is {}, not a table", table.kind()),
        )];
    };
    let mut problems = Vec::new();
    for (key, value) in entries {
        if key == SERVER_KEY {
            problems.extend(check_server(value).into_iter().map(|p| p.under(key)));
        } else if allowed.contains(&key.as_str()) {
            if let Some(message) = check(key, value) {
                problems.push(SettingsProblem::new(key.clone(), message));
            }
        } else {
            problems.push(unknown(key));
        }
    }
    problems
}

fn strings(value: &SettingValue) -> Vec<SettingsProblem> {
    match value {
        SettingValue::Array(items) => items
            .iter()
            .enumerate()
            .filter(|(_, item)| item.as_str().is_none())
            .map(|(at, item)| {
                SettingsProblem::new(
                    format!("[{at}]"),
                    format!("is {}, not a string", item.kind()),
                )
            })
            .collect(),
        other => vec![SettingsProblem::new(
            "",
            format!("is {}, not an array", other.kind()),
        )],
    }
}

fn not_a_table(key: &str, value: &SettingValue) -> SettingsProblem {
    SettingsProblem::new(key, format!("is {}, not a table", value.kind()))
}

fn unknown(key: &str) -> SettingsProblem {
    SettingsProblem::new(key, "is not a known key")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(text: &str) -> SettingValue {
        SettingValue::String(text.into())
    }

    fn table(entries: &[(&str, SettingValue)]) -> SettingValue {
        SettingValue::Table(
            entries
                .iter()
                .map(|(k, v)| ((*k).to_owned(), v.clone()))
                .collect(),
        )
    }

    #[test]
    fn a_server_block_names_each_wrong_key_and_value() {
        let block = table(&[
            (
                "args",
                SettingValue::Array(vec![s("--x"), SettingValue::Integer(1)]),
            ),
            (
                "environment",
                table(&[("A", s("1")), ("B", SettingValue::Boolean(true))]),
            ),
            ("settings", table(&[("section", s("value"))])),
            ("unset", s("section")),
            ("program", s("other.exe")),
        ]);
        let found: Vec<String> = check_server(&block)
            .into_iter()
            .map(|p| p.under("server").to_string())
            .collect();
        assert_eq!(
            found,
            [
                "server.args[1]: is an integer, not a string",
                "server.environment.B: is a boolean, not a string",
                "server.program: is not a known key",
                "server.unset: is a string, not an array",
            ]
        );
        assert!(check_server(&table(&[("args", SettingValue::Array(vec![s("a")]))])).is_empty());
    }
}
