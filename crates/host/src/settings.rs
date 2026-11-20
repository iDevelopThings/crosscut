//! Reads a workspace's `crosscut.toml` ([ADR 0004](../../../docs/decisions/0004-project-configuration.md)).

use std::collections::BTreeMap;
use std::io;
use std::path::Path;

use crosscut_contracts::error::DomainError;
use crosscut_contracts::plugin::LanguageId;
use crosscut_contracts::resource::RequestContext;
use crosscut_contracts::settings::{
    ProjectSettings, SETTINGS_FILE, SettingValue, SettingsReader, WalkSettings,
};
use serde::Deserialize;

/// Reads the file from disk with `std::fs`, whole.
#[derive(Clone, Copy, Debug, Default)]
pub struct FileSettings;

/// The file as written. Unknown keys in the core's sections are refused.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    #[serde(default)]
    walk: Walk,
    #[serde(default)]
    languages: BTreeMap<String, toml::Table>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Walk {
    #[serde(default)]
    include: Vec<String>,
    #[serde(default)]
    exclude: Vec<String>,
}

impl SettingsReader for FileSettings {
    fn read(&self, cx: &RequestContext, root: &Path) -> Result<ProjectSettings, DomainError> {
        cx.check()?;
        let path = root.join(SETTINGS_FILE);
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(ProjectSettings::default());
            }
            Err(error) => {
                return Err(DomainError::Internal(format!(
                    "{}: {error}",
                    path.display()
                )));
            }
        };
        parse(&bytes)
    }
}

/// Parses the file's bytes.
fn parse(bytes: &[u8]) -> Result<ProjectSettings, DomainError> {
    let wrong =
        |message: String| DomainError::InvalidArgument(format!("{SETTINGS_FILE}: {message}"));
    let text = std::str::from_utf8(bytes).map_err(|_| wrong("not UTF-8".into()))?;
    let file: File = toml::from_str(text).map_err(|error| wrong(error.to_string()))?;
    for (list, patterns) in [
        ("include", &file.walk.include),
        ("exclude", &file.walk.exclude),
    ] {
        for (at, pattern) in patterns.iter().enumerate() {
            if let Some(why) = unusable(pattern) {
                return Err(wrong(format!("walk.{list}[{at}] {why}")));
            }
        }
    }
    Ok(ProjectSettings {
        walk: WalkSettings {
            include: file.walk.include,
            exclude: file.walk.exclude,
        },
        languages: file
            .languages
            .into_iter()
            .map(|(id, table)| (LanguageId(id), table_value(table)))
            .collect(),
    })
}

/// Why gitignore syntax would not read `pattern` as the one pattern it appears to be: the
/// matcher drops a comment, reads only a pattern's first line and trims trailing spaces,
/// which the walk's own reading of the pattern would not, so the walk and a tree listing
/// could disagree.
fn unusable(pattern: &str) -> Option<&'static str> {
    if pattern.trim().is_empty() {
        Some("is an empty pattern")
    } else if pattern.starts_with('#') {
        Some("is a comment in gitignore syntax; write \\# for a leading #")
    } else if pattern.contains(['\n', '\r']) {
        Some("holds a line break; give each pattern its own string")
    } else if pattern.ends_with(char::is_whitespace) {
        Some("ends with white space, which gitignore syntax drops")
    } else {
        None
    }
}

fn table_value(table: toml::Table) -> SettingValue {
    SettingValue::Table(
        table
            .into_iter()
            .map(|(key, value)| (key, value_of(value)))
            .collect(),
    )
}

fn value_of(value: toml::Value) -> SettingValue {
    match value {
        toml::Value::String(text) => SettingValue::String(text),
        toml::Value::Integer(value) => SettingValue::Integer(value),
        toml::Value::Float(value) => SettingValue::Float(value),
        toml::Value::Boolean(value) => SettingValue::Boolean(value),
        toml::Value::Datetime(value) => SettingValue::Datetime(value.to_string()),
        toml::Value::Array(items) => SettingValue::Array(items.into_iter().map(value_of).collect()),
        toml::Value::Table(table) => table_value(table),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused(text: &str) -> String {
        match parse(text.as_bytes()) {
            Err(DomainError::InvalidArgument(message)) => message,
            other => panic!("expected a refusal of {text:?}, got {other:?}"),
        }
    }

    #[test]
    fn a_file_gives_the_walk_patterns_and_each_languages_table_as_data() {
        let settings = parse(
            br#"
            [walk]
            include = ["tools/bin/"]
            exclude = ["Assets/"]

            [languages.toy]
            project = "build/All.proj"
            [languages.toy.server]
            args = ["--autoLoadProjects", "100"]
            "#,
        )
        .unwrap();
        assert_eq!(settings.walk.include, ["tools/bin/"]);
        assert_eq!(settings.walk.exclude, ["Assets/"]);
        let table = settings.languages[&LanguageId("toy".into())]
            .as_table()
            .unwrap()
            .clone();
        assert_eq!(table["project"].as_str(), Some("build/All.proj"));
        assert_eq!(
            table["server"].as_table().unwrap()["args"],
            SettingValue::Array(vec![
                SettingValue::String("--autoLoadProjects".into()),
                SettingValue::String("100".into()),
            ])
        );
        assert_eq!(parse(b"").unwrap(), ProjectSettings::default());
    }

    /// A mistake names the line, so the pass that reads it reports where it is.
    #[test]
    fn a_mistake_in_the_cores_sections_is_refused_with_its_line() {
        let message = refused("[walk]\ninclude = [\"a\"]\nexclud = [\"b\"]\n");
        assert!(
            message.contains("line 3") && message.contains("exclud"),
            "{message}"
        );
        let message = refused("[walk]\ninclude = \"a\"\n");
        assert!(message.contains("line 2"), "{message}");
        let message = refused("[walk\n");
        assert!(message.contains("line 1"), "{message}");
        let message = refused("[paths]\nexclude = []\n");
        assert!(message.contains("paths"), "{message}");
        let message = refused("[walk]\nexclude = [\" \"]\n");
        assert!(message.contains("walk.exclude[0] is an empty"), "{message}");
        let message = refused("[walk]\ninclude = [\"a\", \"#b\"]\n");
        assert!(
            message.contains("walk.include[1] is a comment"),
            "{message}"
        );
        let message = refused("[walk]\ninclude = [\"a\\nb\"]\n");
        assert!(
            message.contains("walk.include[0] holds a line break"),
            "{message}"
        );
        let message = refused("[walk]\ninclude = [\"tools/bin/ \"]\n");
        assert!(
            message.contains("walk.include[0] ends with white space"),
            "{message}"
        );
        assert!(parse(b"[walk]\nexclude = ['\\#notes']\n").is_ok());
        let message = refused("languages = 1\n");
        assert!(message.contains("line 1"), "{message}");
    }
}
