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
