//! The fingerprint of a view's semantic inputs ([`InputFingerprint`]): everything besides
//! source bytes that can change what a symbol resolves to, plus the plugin's table of
//! `crosscut.toml` ([ADR 0004 §3]). Two views with equal fingerprints may share resolved
//! facts; a changed table, input file or tool is a different view.
//!
//! Semantic routing computes it when it builds a [`ViewSpec`](crosscut_contracts::semantic::ViewSpec).
//!
//! [ADR 0004 §3]: ../../../docs/decisions/0004-project-configuration.md#3-contracts

use crosscut_contracts::project::{InputFingerprint, SemanticInputs};
use crosscut_contracts::settings::SettingValue;
use crosscut_contracts::source::{ContentId, WorkspacePath};

/// The fingerprint of `inputs`, the content of each of its files as the view holds it, and
/// `settings`. `contents` gives each of `inputs.files` its content in the view, or `None`
/// for a file the view lacks; it is read in the order given, so callers pass `inputs.files`'
/// order. `read_from_disk` patterns are not fingerprinted: they decide where a view reads,
/// not what it resolves to ([`SemanticInputs`]).
pub fn fingerprint(
    inputs: &SemanticInputs,
    contents: &[(WorkspacePath, Option<ContentId>)],
    settings: &SettingValue,
) -> InputFingerprint {
    let mut hasher = blake3::Hasher::new();
    let mut put = |bytes: &[u8]| {
        hasher.update(&(bytes.len() as u64).to_le_bytes());
        hasher.update(bytes);
    };
    put(b"files");
    put(&(contents.len() as u64).to_le_bytes());
    for (path, content) in contents {
        put(path.as_str().as_bytes());
        match content {
            Some(ContentId(bytes)) => put(bytes),
            None => put(b"absent"),
        }
    }
    put(b"environment");
    put(&(inputs.environment.len() as u64).to_le_bytes());
    for (name, value) in &inputs.environment {
        put(name.as_bytes());
        put(value.as_bytes());
    }
    put(b"tools");
    put(&(inputs.tools.len() as u64).to_le_bytes());
    for tool in &inputs.tools {
        put(tool.name.as_bytes());
        put(tool.version.as_bytes());
    }
    put(b"generated roots");
    put(&(inputs.generated_roots.len() as u64).to_le_bytes());
    for root in &inputs.generated_roots {
        put(root.as_str().as_bytes());
    }
    put(b"settings");
    settings.hash_into(&mut put);
    InputFingerprint(*hasher.finalize().as_bytes())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crosscut_contracts::project::ToolVersion;

    fn path(text: &str) -> WorkspacePath {
        WorkspacePath::new(text).unwrap()
    }

    fn table(entries: &[(&str, SettingValue)]) -> SettingValue {
        SettingValue::Table(
            entries
                .iter()
                .map(|(key, value)| ((*key).to_owned(), value.clone()))
                .collect::<BTreeMap<_, _>>(),
        )
    }

    fn solution(name: &str) -> SettingValue {
        table(&[("solution", SettingValue::String(name.into()))])
    }

    #[test]
    fn a_changed_table_input_or_tool_changes_the_fingerprint_and_equal_ones_do_not() {
        let inputs = SemanticInputs {
            files: vec![path("app.toyproj")],
            tools: vec![ToolVersion {
                name: "sdk".into(),
                version: "11.0.100".into(),
            }],
            ..SemanticInputs::default()
        };
        let contents = vec![(path("app.toyproj"), Some(ContentId([1; 32])))];
        let base = fingerprint(&inputs, &contents, &solution("all.toyset"));

        assert_eq!(
            base,
            fingerprint(&inputs.clone(), &contents.clone(), &solution("all.toyset")),
            "equal inputs, contents and table give one fingerprint"
        );
        assert_ne!(
            base,
            fingerprint(&inputs, &contents, &solution("other.toyset")),
            "a changed table is a different view"
        );
        assert_ne!(
            base,
            fingerprint(&inputs, &contents, &SettingValue::empty_table()),
            "a removed table is a different view"
        );
        assert_ne!(
            base,
            fingerprint(
                &inputs,
                &[(path("app.toyproj"), Some(ContentId([2; 32])))],
                &solution("all.toyset")
            ),
            "an edited input file is a different view"
        );
        assert_ne!(
            base,
            fingerprint(
                &inputs,
                &[(path("app.toyproj"), None)],
                &solution("all.toyset")
            ),
            "a deleted input file is a different view"
        );
        let newer = SemanticInputs {
            tools: vec![ToolVersion {
                name: "sdk".into(),
                version: "11.0.200".into(),
            }],
            ..inputs.clone()
        };
        assert_ne!(
            base,
            fingerprint(&newer, &contents, &solution("all.toyset"))
        );
        let read = SemanticInputs {
            read_from_disk: vec!["**/*.json".into()],
            ..inputs.clone()
        };
        assert_eq!(
            base,
            fingerprint(&read, &contents, &solution("all.toyset")),
            "read_from_disk decides where a view reads, not what it resolves to"
        );
    }

    #[test]
    fn framing_keeps_adjacent_values_apart() {
        let inputs = SemanticInputs::default();
        let ab = table(&[("a", SettingValue::String("bc".into()))]);
        let abc = table(&[("ab", SettingValue::String("c".into()))]);
        assert_ne!(
            fingerprint(&inputs, &[], &ab),
            fingerprint(&inputs, &[], &abc)
        );
    }
}
