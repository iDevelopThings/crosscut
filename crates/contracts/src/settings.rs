//! A workspace's own configuration: the `crosscut.toml` at its root
//! ([ADR 0004](../../../docs/decisions/0004-project-configuration.md)).
//!
//! The core owns the walk section. Each plugin owns the table under its [`LanguageId`] and
//! receives it as data, so nothing outside the plugin interprets a language's settings.

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;

use crate::error::DomainError;
use crate::plugin::LanguageId;
use crate::resource::RequestContext;

/// The file's name, at the root of the workspace.
pub const SETTINGS_FILE: &str = "crosscut.toml";

/// A value of the file, as TOML writes it. Equality compares floats by their bits, as
/// [`SettingValue::hash_into`] hashes them, so a value is equal to itself and equal values
/// hash alike.
#[derive(Clone, Debug)]
pub enum SettingValue {
    String(String),
    Integer(i64),
    Float(f64),
    Boolean(bool),
    /// A TOML date or time, as written.
    Datetime(String),
    Array(Vec<SettingValue>),
    Table(BTreeMap<String, SettingValue>),
}

impl PartialEq for SettingValue {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::String(a), Self::String(b)) | (Self::Datetime(a), Self::Datetime(b)) => a == b,
            (Self::Integer(a), Self::Integer(b)) => a == b,
            (Self::Float(a), Self::Float(b)) => a.to_bits() == b.to_bits(),
            (Self::Boolean(a), Self::Boolean(b)) => a == b,
            (Self::Array(a), Self::Array(b)) => a == b,
            (Self::Table(a), Self::Table(b)) => a == b,
            _ => false,
        }
    }
}

impl Eq for SettingValue {}

impl SettingValue {
    /// An empty table: a plugin's settings when the file has none for it.
    pub fn empty_table() -> Self {
        Self::Table(BTreeMap::new())
    }

    pub fn as_table(&self) -> Option<&BTreeMap<String, SettingValue>> {
        match self {
            Self::Table(table) => Some(table),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(text) => Some(text),
            _ => None,
        }
    }

    /// The name of the value's type, for a problem's message.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::String(_) => "a string",
            Self::Integer(_) => "an integer",
            Self::Float(_) => "a float",
            Self::Boolean(_) => "a boolean",
            Self::Datetime(_) => "a date or time",
            Self::Array(_) => "an array",
            Self::Table(_) => "a table",
        }
    }

    /// Feeds the value to a hash in a form that two equal values share and two different
    /// values do not, tables in key order.
    pub fn hash_into(&self, sink: &mut dyn FnMut(&[u8])) {
        fn framed(sink: &mut dyn FnMut(&[u8]), tag: u8, bytes: &[u8]) {
            sink(&[tag]);
            sink(&(bytes.len() as u64).to_le_bytes());
            sink(bytes);
        }
        match self {
            Self::String(text) => framed(sink, b's', text.as_bytes()),
            Self::Integer(value) => framed(sink, b'i', &value.to_le_bytes()),
            Self::Float(value) => framed(sink, b'f', &value.to_bits().to_le_bytes()),
            Self::Boolean(value) => framed(sink, b'b', &[u8::from(*value)]),
            Self::Datetime(text) => framed(sink, b'd', text.as_bytes()),
            Self::Array(items) => {
                framed(sink, b'a', &(items.len() as u64).to_le_bytes());
                for item in items {
                    item.hash_into(sink);
                }
            }
            Self::Table(table) => {
                framed(sink, b't', &(table.len() as u64).to_le_bytes());
                for (key, value) in table {
                    framed(sink, b'k', key.as_bytes());
                    value.hash_into(sink);
                }
            }
        }
    }
}

/// The core's walk section: gitignore-syntax patterns relative to the workspace root,
/// matched without regard to case. `include` wins over `exclude`, and both win over Git's
/// ignore rules and the plugins' exclusions.
#[derive(Clone, Debug, Default, Eq, Hash, PartialEq)]
pub struct WalkSettings {
    /// Files listed even where Git ignores them or a plugin excludes their directory.
    pub include: Vec<String>,
    /// Files left out although Git and the plugins would list them.
    pub exclude: Vec<String>,
}

impl WalkSettings {
    pub fn is_empty(&self) -> bool {
        self.include.is_empty() && self.exclude.is_empty()
    }

    /// Feeds the patterns to a hash, so a base built from a Git tree is keyed by what its
    /// listing depends on.
    pub fn hash_into(&self, sink: &mut dyn FnMut(&[u8])) {
        for (tag, patterns) in [(b'+', &self.include), (b'-', &self.exclude)] {
            sink(&[tag]);
            sink(&(patterns.len() as u64).to_le_bytes());
            for pattern in patterns {
                sink(&(pattern.len() as u64).to_le_bytes());
                sink(pattern.as_bytes());
            }
        }
    }
}

/// Why gitignore syntax would not read `pattern` as the one pattern it appears to be, for
/// every setting that takes patterns (the walk's and a plugin's): the matcher drops a
/// comment, reads only a pattern's first line and trims trailing spaces, so what was written
/// and what is matched would disagree (ADR 0004 §4).
pub fn unusable_pattern(pattern: &str) -> Option<&'static str> {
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

/// The core's links section: the checkouts the workspace's code depends on (ADR 0009).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LinkSettings {
    /// Directories, relative to the workspace's root or absolute.
    pub checkouts: Vec<String>,
    /// Whether what a plugin finds the project is built from is linked too.
    pub detect: bool,
}

impl Default for LinkSettings {
    fn default() -> Self {
        Self {
            checkouts: Vec::new(),
            detect: true,
        }
    }
}

/// A workspace's settings: the defaults when it has no file.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProjectSettings {
    pub walk: WalkSettings,
    pub links: LinkSettings,
    /// Each plugin's table, by the plugin's ID, unread by the core.
    pub languages: BTreeMap<LanguageId, SettingValue>,
}

/// Something wrong with a plugin's table, at the dotted path of the key beneath the table,
/// empty for the table itself.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SettingsProblem {
    pub key: String,
    pub message: String,
}

impl SettingsProblem {
    pub fn new(key: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            message: message.into(),
        }
    }

    /// The problem as seen from one level up: `prefix.key`, or `prefix[n]` for an item.
    pub fn under(self, prefix: &str) -> Self {
        let key = if self.key.is_empty() {
            prefix.to_owned()
        } else if self.key.starts_with('[') {
            format!("{prefix}{}", self.key)
        } else {
            format!("{prefix}.{}", self.key)
        };
        Self { key, ..self }
    }
}

impl fmt::Display for SettingsProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.key, self.message)
    }
}

/// Reads a workspace's [`SETTINGS_FILE`].
pub trait SettingsReader: Send + Sync {
    /// The settings of the workspace rooted at `root`, read from disk whether Git tracks,
    /// ignores or does not know the file. The defaults when there is no file. Fails with
    /// [`DomainError::InvalidArgument`] naming the file and the line or key when the file does
    /// not parse or a core section has a key it does not define, and with another error when
    /// the file cannot be read. Checks the request before it starts. Does not check the
    /// language tables: see [`LanguagePlugin::check_settings`](crate::plugin::LanguagePlugin::check_settings).
    fn read(&self, cx: &RequestContext, root: &Path) -> Result<ProjectSettings, DomainError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn digest(value: &SettingValue) -> Vec<u8> {
        let mut out = Vec::new();
        value.hash_into(&mut |bytes| out.extend_from_slice(bytes));
        out
    }

    /// `ViewSpec` is `Eq` and carries a table, so equality must be an equivalence: a float
    /// compares by its bits, as it hashes.
    #[test]
    fn equality_agrees_with_the_hash_even_for_floats() {
        let nan = SettingValue::Float(f64::NAN);
        assert_eq!(nan, nan.clone(), "a value equals itself");
        let zero = SettingValue::Float(0.0);
        let negative = SettingValue::Float(-0.0);
        assert_ne!(zero, negative);
        assert_ne!(digest(&zero), digest(&negative));
        assert_ne!(SettingValue::String("1".into()), SettingValue::Integer(1));
        assert_ne!(
            SettingValue::String("x".into()),
            SettingValue::Datetime("x".into())
        );
    }
}
