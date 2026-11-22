//! The `server` block a plugin's table of `crosscut.toml` may hold, the same for every server
//! a plugin describes with [`LspServer`](crate::LspServer)
//! ([ADR 0004 §2](../../../docs/decisions/0004-project-configuration.md#2-shape)).
//!
//! Checked when the file is read. Applied by the worker: `args` and `environment` when it
//! starts a view's process (a listening server's, from the view that starts it, since views
//! sharing a process share their table but for `settings`), `settings` and `unset` in each
//! view's `workspace/configuration` answers.

use std::collections::BTreeMap;

use crosscut_contracts::settings::{SettingValue, SettingsProblem};
use serde_json::Value;

/// A plugin table without the parts of its `server` block a session answers (`settings` and
/// `unset`): what acts on a server process, so views whose process tables are equal may share
/// one. A block left empty acts on nothing, as no block does.
pub fn process_table(table: &SettingValue) -> SettingValue {
    let mut table = table.clone();
    if let SettingValue::Table(entries) = &mut table
        && let Some(SettingValue::Table(server)) = entries.get_mut(SERVER_KEY)
    {
        server.remove("settings");
        server.remove("unset");
        if server.is_empty() {
            entries.remove(SERVER_KEY);
        }
    }
    table
}

/// A view's `server` block, read from its plugin table. Empty when the table has none.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ServerBlock {
    /// Appended to the plugin's arguments.
    pub args: Vec<String>,
    /// Added to the plugin's environment, replacing a variable of the same name (compared
    /// without regard to ASCII case, as Windows compares them).
    pub environment: Vec<(String, String)>,
    /// `workspace/configuration` answers by section, over the plugin's.
    pub settings: BTreeMap<String, Value>,
    /// Sections answered `null` whatever the plugin would answer.
    pub unset: Vec<String>,
}

impl ServerBlock {
    /// The block of a plugin's table. The table was checked with [`check_server`] when the
    /// file was read, so a value of the wrong kind is skipped, not reported again.
    pub fn of(table: &SettingValue) -> Self {
        let Some(block) = table
            .as_table()
            .and_then(|table| table.get(SERVER_KEY))
            .and_then(SettingValue::as_table)
        else {
            return Self::default();
        };
        let strings = |key: &str| -> Vec<String> {
            match block.get(key) {
                Some(SettingValue::Array(items)) => items
                    .iter()
                    .filter_map(|item| item.as_str().map(str::to_owned))
                    .collect(),
                _ => Vec::new(),
            }
        };
        let table_of = |key: &str| block.get(key).and_then(SettingValue::as_table);
        Self {
            args: strings("args"),
            environment: table_of("environment")
                .into_iter()
                .flatten()
                .filter_map(|(name, value)| Some((name.clone(), value.as_str()?.to_owned())))
                .collect(),
            settings: table_of("settings")
                .into_iter()
                .flatten()
                .map(|(section, value)| (section.clone(), json(value)))
                .collect(),
            unset: strings("unset"),
        }
    }

    /// `environment` laid over `base`: a variable named in both takes the block's value.
    pub fn environment_over(&self, base: Vec<(String, String)>) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = base
            .into_iter()
            .filter(|(name, _)| {
                !self
                    .environment
                    .iter()
                    .any(|(over, _)| over.eq_ignore_ascii_case(name))
            })
            .collect();
        out.extend(self.environment.iter().cloned());
        out
    }

    /// The answer for `section`, given what the plugin answers.
    pub fn configuration(&self, section: &str, plugin: Option<Value>) -> Option<Value> {
        if self.unset.iter().any(|unset| unset == section) {
            return None;
        }
        self.settings.get(section).cloned().or(plugin)
    }
}

/// A setting as the JSON a server receives. A date or time is sent as written.
fn json(value: &SettingValue) -> Value {
    match value {
        SettingValue::String(text) | SettingValue::Datetime(text) => Value::String(text.clone()),
        SettingValue::Integer(value) => Value::from(*value),
        SettingValue::Float(value) => Value::from(*value),
        SettingValue::Boolean(value) => Value::Bool(*value),
        SettingValue::Array(items) => Value::Array(items.iter().map(json).collect()),
        SettingValue::Table(table) => Value::Object(
            table
                .iter()
                .map(|(key, value)| (key.clone(), json(value)))
                .collect(),
        ),
    }
}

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
