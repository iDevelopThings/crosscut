# Run from any directory. All commands operate on this checkout.
param([switch]$Harness)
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
    $required.Add('core_crates_do_not_name_a_language', 0)
    $required.Add('one_worker_per_view_and_one_shared_worker_fit_the_same_contract', 0)
    $required.Add('an_unknown_language_is_usable_through_the_plugin_interface_alone', 0)
    $required.Add('source::tests::positions_after_non_ascii_text_differ_by_encoding_and_round_trip', 0)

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

    if ($Harness) {
        $report = Join-Path ([IO.Path]::GetTempPath()) ("crosscut-harness-" + [Guid]::NewGuid() + ".xml")
        try {
            bun test tests/fake-model --reporter=junit --reporter-outfile $report
            if ($LASTEXITCODE -ne 0) { throw 'Scripted harness tests failed.' }
            [xml]$suite = Get-Content -LiteralPath $report -Raw
            $passed = @($suite.SelectNodes('//testcase[not(skipped or failure or error)]') | ForEach-Object { $_.GetAttribute('name') })
            foreach ($cli in @('claude', 'codex')) {
                $case = "$cli CLI returns the stdio MCP receipt to the scripted model"
                if (@($passed -ceq $case).Count -ne 1) { throw "Missing passing harness case: $case" }
            }
        }
        finally {
            if (Test-Path -LiteralPath $report) { Remove-Item -LiteralPath $report }
        }
    }
}
finally {
    Pop-Location
}
