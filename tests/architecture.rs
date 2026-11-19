//! Exercise the workspace dependency graph through the normal Cargo test entry point.

#[cfg(windows)]
#[test]
fn workspace_respects_architecture_boundaries() {
    let output = std::process::Command::new("pwsh")
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-File",
            "scripts/check-boundaries.ps1",
        ])
        .output()
        .expect("PowerShell 7 (pwsh) is required to check the workspace dependency graph");

    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Code outside `plugins/` never names a language or its backend. The daemon's plugin
/// registration list and manifest are the only exceptions.
#[test]
fn core_crates_do_not_name_a_language() {
    const FORBIDDEN: &[&str] = &[
        "csharp",
        "c#",
        "roslyn",
        "dotnet",
        "typescript",
        "tsserver",
        "tsconfig",
        "gopls",
        "golang",
    ];
    const EXEMPT: &[&str] = &["apps/daemon/Cargo.toml", "apps/daemon/src/plugins.rs"];

    fn visit(dir: &std::path::Path, files: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(dir).expect("readable source directory") {
            let path = entry.expect("directory entry").path();
            if path.is_dir() {
                visit(&path, files);
            } else if matches!(
                path.extension().and_then(|e| e.to_str()),
                Some("rs" | "toml")
            ) {
                files.push(path);
            }
        }
    }

    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    for dir in ["crates", "src", "apps"] {
        visit(&root.join(dir), &mut files);
    }
    assert!(files.len() > 10, "the scan found too few files to be real");

    let mut offences = Vec::new();
    for file in files {
        let relative = file
            .strip_prefix(root)
            .expect("file under the root")
            .to_string_lossy()
            .replace('\\', "/");
        if EXEMPT.contains(&relative.as_str()) {
            continue;
        }
        let text = std::fs::read_to_string(&file)
            .expect("UTF-8 source")
            .to_lowercase();
        for (number, line) in text.lines().enumerate() {
            if let Some(word) = FORBIDDEN.iter().find(|word| line.contains(**word)) {
                offences.push(format!("{relative}:{}: names `{word}`", number + 1));
            }
        }
    }
    assert!(offences.is_empty(), "{}", offences.join("\n"));
}
