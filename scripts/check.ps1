# Run from any directory. All commands operate on this checkout.
$ErrorActionPreference = 'Stop'
Push-Location -LiteralPath (Split-Path -Parent $PSScriptRoot)
try {
    cargo fmt --all -- --check
    if ($LASTEXITCODE -ne 0) { throw 'Rust formatting check failed.' }

    cargo clippy --workspace --all-targets --locked -- -D warnings
    if ($LASTEXITCODE -ne 0) { throw 'Clippy failed.' }

    # Gate these scaffold contracts even when the test runner exits successfully after a skip.
    # Required names are fully qualified within their test binary and unique in the workspace.
    $required = [System.Collections.Generic.Dictionary[string, int]]::new([StringComparer]::Ordinal)
    $required.Add('workspace_respects_architecture_boundaries', 0)
    $required.Add('scope::tests::equal_sequences_in_sibling_workspaces_remain_distinct_cache_keys', 0)

    cargo test --workspace --locked -- --format pretty --color never | ForEach-Object {
        Write-Output $_
        if ($_ -cmatch '^test (\S+) \.\.\. ok$' -and $required.ContainsKey($Matches[1])) {
            $required[$Matches[1]]++
        }
    }
    if ($LASTEXITCODE -ne 0) { throw 'Workspace tests failed.' }
    foreach ($test in $required.Keys) {
        if ($required[$test] -ne 1) {
            throw "Expected one passing execution of '$test', observed $($required[$test])."
        }
    }
}
finally {
    Pop-Location
}
