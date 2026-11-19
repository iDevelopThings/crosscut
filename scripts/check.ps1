# Run from any directory. All commands operate on this checkout.
$ErrorActionPreference = 'Stop'
Push-Location -LiteralPath (Split-Path -Parent $PSScriptRoot)
try {
    cargo fmt --all -- --check
    if ($LASTEXITCODE -ne 0) { throw 'Rust formatting check failed.' }

    cargo clippy --workspace --all-targets --locked -- -D warnings
    if ($LASTEXITCODE -ne 0) { throw 'Clippy failed.' }

    cargo test --workspace --locked
    if ($LASTEXITCODE -ne 0) { throw 'Workspace tests failed.' }
}
finally {
    Pop-Location
}
