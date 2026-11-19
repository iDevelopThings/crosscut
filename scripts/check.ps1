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
    # Milestone 1 part A: wire, store, root identity, registry.
    $required.Add('every_error_code_has_a_fixture', 0)
    $required.Add('id::tests::revision_sequence_round_trips_u64_max_as_a_string', 0)
    $required.Add('tests::records_survive_reopen_including_high_bit_values', 0)
    $required.Add('root_identity_is_unchanged_by_branch_switch_and_worktree_move', 0)
    $required.Add('root_identity_changes_when_worktree_is_removed_and_added_at_the_same_path', 0)
    $required.Add('concurrent_opens_of_one_new_root_create_one_workspace', 0)
    $required.Add('a_restarted_registry_keeps_ids_and_forgets_attachments', 0)
    $required.Add('a_restarted_registry_reports_nested_checkouts_without_reopening', 0)
    $required.Add('an_unknown_toy_language_appears_in_status_with_its_capabilities', 0)
    # The registry on real Git with the real store (apps/daemon/tests/workspace_registry.rs).
    $required.Add('real_unrelated_repositories_with_the_same_leaf_names_get_distinct_ids', 0)
    $required.Add('real_external_linked_worktree_joins_its_repository_with_its_own_workspace', 0)
    $required.Add('real_reopening_a_checkout_or_subdirectory_returns_the_same_workspace_and_resolved_root', 0)
    $required.Add('real_release_twice_and_disconnect_leave_other_connections_attached', 0)
    $required.Add('real_worktree_removed_and_added_at_the_same_path_gets_a_new_workspace', 0)
    $required.Add('real_worktree_move_keeps_the_workspace_id_after_reopening', 0)
    $required.Add('real_submodule_is_its_own_repository_with_the_superproject_as_parent', 0)
    $required.Add('real_nested_independent_repository_is_its_own_repository', 0)
    $required.Add('real_plain_directory_is_one_workspace_and_its_subdirectory_reuses_it', 0)
    $required.Add('real_bare_repository_is_no_checkout_listing_its_worktrees', 0)
    $required.Add('real_restart_on_the_same_database_keeps_ids_and_nested_and_forgets_attachments', 0)
    $required.Add('real_wire_dispatch_opens_status_and_releases_two_checkouts_on_one_connection', 0)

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
