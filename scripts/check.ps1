# Run from any directory. All commands operate on this checkout.
param([switch]$Harness, [switch]$Acceptance)
$ErrorActionPreference = 'Stop'
Push-Location -LiteralPath (Split-Path -Parent $PSScriptRoot)
try {
    cargo fmt --all -- --check
    if ($LASTEXITCODE -ne 0) { throw 'Rust formatting check failed.' }

    cargo clippy --workspace --all-targets --locked -- -D warnings
    if ($LASTEXITCODE -ne 0) { throw 'Clippy failed.' }

    # Without test targets, so a dependency feature enabled only for tests cannot hide a
    # library that does not build on its own.
    cargo check --workspace --locked
    if ($LASTEXITCODE -ne 0) { throw 'The workspace does not build without its test targets.' }

    # Gate these contracts even when the test runner exits successfully after a skip.
    # Required names are fully qualified within their test binary and unique in the workspace.
    $required = [System.Collections.Generic.Dictionary[string, int]]::new([StringComparer]::Ordinal)
    # The agent hook (ADR 0008).
    $required.Add('hook::command::tests::only_whole_prints_of_files_are_found', 0)
    $required.Add('hook::command::tests::searches_give_their_pattern_targets_and_filters', 0)
    $required.Add('hook::tests::a_read_of_most_of_a_file_is_whole_unless_asked_by_its_length', 0)
    $required.Add('hook::tests::only_words_that_look_like_names_are_looked_up', 0)
    $required.Add('hook::tests::a_filter_for_other_files_leaves_the_search_alone', 0)
    # Scaffold contracts.
    $required.Add('workspace_respects_architecture_boundaries', 0)
    $required.Add('core_crates_do_not_name_a_language', 0)
    $required.Add('the_language_scan_rejects_a_file_naming_a_language_and_accepts_a_neutral_one', 0)
    $required.Add('scope::tests::equal_sequences_in_sibling_workspaces_remain_distinct_cache_keys', 0)
    $required.Add('one_worker_per_view_and_one_shared_worker_fit_the_same_contract', 0)
    $required.Add('two_languages_returning_the_same_sharing_key_get_separate_workers', 0)
    $required.Add('an_unknown_language_is_usable_through_the_plugin_interface_alone', 0)
    $required.Add('views_on_one_base_share_a_checkout_and_a_view_whose_inputs_changed_reads_its_own', 0)
    $required.Add('a_path_map_returns_view_paths_beneath_its_root_and_external_files_elsewhere', 0)
    $required.Add('a_worker_refuses_a_base_checkout_of_another_repository_tree_or_conversion', 0)
    $required.Add('tests::validate_accepts_both_session_shapes_and_rejects_each_inconsistency', 0)
    $required.Add('settings::tests::a_server_block_names_each_wrong_key_and_value', 0)
    $required.Add('uri::tests::file_uris_encode_drive_paths_spaces_and_unicode', 0)
    $required.Add('uri::tests::uris_in_every_form_servers_send_decode_to_one_path', 0)
    $required.Add('jsonrpc::tests::frames_round_trip_with_non_ascii_bodies_and_extra_headers', 0)
    $required.Add('jsonrpc::tests::a_truncated_body_or_missing_length_is_an_error', 0)
    $required.Add('text::tests::a_byte_order_mark_shifts_offsets_but_is_not_sent', 0)
    $required.Add('requests_correlate_out_of_order_and_an_interrupted_request_is_cancelled_at_the_server', 0)
    $required.Add('a_daemon_serves_each_view_its_own_session_and_restarts_when_its_port_was_taken', 0)
    $required.Add('every_process_of_a_daemon_gets_a_log_directory_of_its_own', 0)
    $required.Add('a_views_server_block_reaches_its_process_and_its_configuration_answers', 0)
    $required.Add('a_bundled_server_is_started_from_beside_the_daemon_or_reported_missing', 0)
    $required.Add('a_server_the_checkout_installs_is_started_from_it_or_reported_missing', 0)
    $required.Add('generated_text_for_a_revision_the_view_moved_past_is_expired', 0)
    $required.Add('coverage_joins_its_own_answer_and_a_cancelled_requests_never_reaches_a_later_one', 0)
    $required.Add('a_generated_location_round_trips_its_uri_and_its_text_is_read_once_per_revision', 0)
    $required.Add('a_reported_failure_fails_every_view_with_its_reason_and_stops_the_worker', 0)
    $required.Add('a_listening_server_starts_with_the_first_views_block_and_answers_each_view_its_own', 0)
    $required.Add('inputs::tests::framing_keeps_adjacent_values_apart', 0)
    $required.Add('inputs::tests::a_changed_table_input_or_tool_changes_the_fingerprint_and_equal_ones_do_not', 0)
    $required.Add('settings::tests::equality_agrees_with_the_hash_even_for_floats', 0)
    $required.Add('readiness_follows_each_signal_and_answers_while_loading_are_partial', 0)
    $required.Add('a_base_view_shows_its_overlay_as_documents_and_follows_its_revisions', 0)
    $required.Add('deleted_base_files_are_shown_the_way_the_plugin_describes', 0)
    $required.Add('a_base_checkout_is_refused_before_anything_starts_when_it_cannot_serve_the_view', 0)
    $required.Add('pulled_diagnostics_are_complete_for_the_revision_and_unavailable_without_a_provider', 0)
    $required.Add('pushed_diagnostics_wait_for_the_opened_version', 0)
    $required.Add('diagnostics_asked_by_a_request_come_from_its_answer_or_the_publications_before_it', 0)
    $required.Add('what_a_checkout_lacks_is_a_gap_on_each_answer_until_it_is_installed', 0)
    $required.Add('unversioned_diagnostics_are_always_partial_whether_stale_or_silent', 0)
    $required.Add('locations_decode_every_uri_form_and_external_unreadable_and_stale_files_are_reported', 0)
    $required.Add('an_own_checkout_view_sends_watched_file_events_for_the_registered_patterns', 0)
    $required.Add('a_view_opening_every_file_follows_its_revisions_and_past_the_limit_searches_are_partial_and_renames_refused', 0)
    $required.Add('a_server_that_exits_stops_the_worker_with_its_exit_code_and_stderr', 0)
    $required.Add('a_rename_becomes_file_operations_bound_to_the_revisions_content', 0)
    $required.Add('a_file_a_rename_moves_that_the_answer_leaves_out_joins_its_operations', 0)
    $required.Add('a_new_name_the_plugin_refuses_is_invalid_argument_and_never_sent', 0)
    $required.Add('an_operation_the_server_does_not_offer_is_unavailable_and_never_sent', 0)
    $required.Add('a_declared_method_the_server_then_lacks_is_unavailable', 0)
    $required.Add('calls_stay_aligned_when_one_end_cannot_be_located', 0)
    $required.Add('markup::tests::leading_code_blocks_are_the_signature_and_the_rest_the_documentation', 0)
    $required.Add('reference_pages_continue_only_with_a_cursor_from_the_same_call_and_revision', 0)
    $required.Add('identical_requests_share_one_server_call_and_requests_on_a_file_share_one_document', 0)
    $required.Add('a_sync_that_cannot_read_its_revision_changes_nothing_and_can_be_retried', 0)
    $required.Add('an_overlay_file_the_server_cannot_be_shown_stays_a_gap_after_later_syncs', 0)
    $required.Add('a_definition_and_a_sync_do_not_wait_for_a_diagnostics_request', 0)
    $required.Add('pushed_diagnostics_after_a_sync_wait_for_a_publication_made_after_it', 0)
    $required.Add('shutdown_ends_every_view_at_once', 0)
    $required.Add('an_abandoned_open_ends_its_process_and_frees_its_place', 0)
    $required.Add('an_own_checkout_answer_is_partial_while_the_disk_is_ahead_of_its_revision', 0)
    $required.Add('an_answer_that_straddles_the_end_of_loading_is_partial_and_not_reused', 0)
    $required.Add('concurrent_requests_on_threads_keep_their_file_open_until_each_is_answered', 0)
    $required.Add('a_request_on_a_replaced_revision_never_changes_a_document_a_newer_one_is_using', 0)
    $required.Add('a_diagnostics_request_on_a_replaced_revision_retries_at_once', 0)
    # Transport: pipe, preamble, direct mode, MCP and the bridge.
    $required.Add('the_operation_list_and_dispatch_name_the_same_methods', 0)
    $required.Add('every_listed_operation_names_its_scope_and_malformed_params_name_none', 0)
    $required.Add('the_checked_in_wire_schema_is_current_and_lists_every_operation', 0)
    $required.Add('the_direct_clients_generated_types_match_the_schema', 0)
    $required.Add('state_dirs_match_the_shared_fixture', 0)
    $required.Add('pipe_names_match_the_shared_fixture', 0)
    $required.Add('endpoint::tests::the_pipe_name_ignores_case_separators_and_a_trailing_separator_only', 0)
    $required.Add('rpc::tests::requests_notifications_and_each_malformed_line_parse_as_json_rpc_says', 0)
    $required.Add('rpc::tests::a_response_carries_its_id_and_either_a_result_or_the_wire_error', 0)
    $required.Add('tools_are_the_protocol_operations_with_their_request_schemas', 0)
    $required.Add('the_checked_in_mcp_tools_doc_is_current', 0)
    $required.Add('every_tool_takes_a_format_that_defaults_to_compact', 0)
    $required.Add('a_result_is_compact_text_by_default_and_structured_content_in_json', 0)
    $required.Add('a_failure_is_an_error_result_with_its_typed_code_in_either_format', 0)
    $required.Add('every_tool_has_exactly_one_compact_shape', 0)
    $required.Add('compact_reads_back_as_each_response_fixture_less_only_the_listed_drops', 0)
    $required.Add('compact::tests::a_name_goes_only_where_the_qualified_name_ends_with_it_as_a_whole_name', 0)
    $required.Add('compact::tests::a_language_goes_only_beside_a_place_in_a_file', 0)
    $required.Add('compact::tests::a_symbol_is_an_object_with_a_handle_and_a_qualified_name', 0)
    $required.Add('compact::tests::only_a_field_named_symbol_that_is_a_symbol_joins_its_row', 0)
    $required.Add('compact::tests::strings_that_would_read_as_something_else_are_quoted', 0)
    $required.Add('compact_is_smaller_than_the_json', 0)
    $required.Add('a_compact_error_leads_with_its_code_and_fields_then_the_message', 0)
    $required.Add('a_stateless_request_is_served_without_initialize', 0)
    $required.Add('calls_on_one_connection_run_concurrently_and_a_cancelled_one_is_dropped', 0)
    $required.Add('the_server_ends_when_the_client_closes_the_stream', 0)
    $required.Add('direct_mode_serves_the_lifecycle_and_answers_each_malformed_line_with_its_json_rpc_error', 0)
    $required.Add('a_preamble_of_another_version_or_shape_is_refused_with_a_plain_message_and_closed', 0)
    $required.Add('an_mcp_preamble_of_another_version_is_served', 0)
    $required.Add('only_one_of_several_concurrent_daemons_claims_the_pipe', 0)
    $required.Add('closing_a_connection_releases_only_its_own_attachments', 0)
    $required.Add('one_mcp_connection_serves_two_repositories_at_once_each_with_its_own_answer', 0)
    $required.Add('a_cancelled_direct_request_answers_cancelled_while_its_git_is_still_held', 0)
    $required.Add('the_daemon_exits_after_its_idle_period_and_never_while_a_client_is_connected', 0)
    $required.Add('daemon_stop_answers_then_ends_the_daemon_and_every_connection', 0)
    $required.Add('the_pipe_grants_access_to_the_current_user_alone', 0)
    $required.Add('closing_a_direct_connection_with_a_call_in_flight_releases_at_once', 0)
    $required.Add('closing_an_mcp_connection_with_a_call_in_flight_releases_at_once', 0)
    $required.Add('a_burst_from_one_repository_fills_its_own_queue_while_another_repositorys_calls_succeed', 0)
    $required.Add('two_worktrees_and_two_spellings_of_one_repository_share_its_share', 0)
    $required.Add('daemon_status_reports_the_daemon_and_is_answered_while_every_thread_is_held', 0)
    $required.Add('daemon_usage_counts_the_daemon_and_every_helper_it_started', 0)
    $required.Add('usage::tests::members_are_ordered_from_the_root_with_their_live_parents', 0)
    $required.Add('usage::tests::a_parent_id_reused_by_a_later_member_is_not_taken_as_the_parent', 0)
    $required.Add('the_meter_measures_its_job_holds_nothing_open_and_keeps_exited_processes_in_its_totals', 0)
    $required.Add('a_checkout_lists_tracked_and_untracked_files_with_their_stat_and_drops_ignored_ones', 0)
    $required.Add('exclusions_drop_only_their_plugins_files_unless_every_plugin_excludes_the_directory', 0)
    $required.Add('tracked_paths_match_the_index_without_regard_to_case_when_git_ignores_case', 0)
    $required.Add('a_tree_one_plugin_declares_is_skipped_for_every_file', 0)
    $required.Add('walk_settings_force_files_in_and_out_past_git_and_the_plugins', 0)
    $required.Add('settings::tests::a_file_gives_the_walk_patterns_and_each_languages_table_as_data', 0)
    $required.Add('settings::tests::a_mistake_in_the_cores_sections_is_refused_with_its_line', 0)
    $required.Add('a_root_that_is_gone_is_an_error_not_an_empty_listing', 0)
    $required.Add('a_root_removed_or_replaced_while_it_is_walked_is_an_error', 0)
    $required.Add('a_root_that_cannot_be_listed_is_an_error_not_an_empty_listing', 0)
    $required.Add('tracked_paths_match_the_index_exactly_when_git_heeds_case', 0)
    $required.Add('an_ignore_file_that_cannot_be_read_is_a_gap', 0)
    $required.Add('plugins::tests::the_shipped_plugins_skip_dependency_and_build_trees', 0)
    $required.Add('structural_tests::every_shipped_dialect_compiles_and_every_fixture_yields_its_recorded_facts', 0)
    $required.Add('structural_tests::incremental_parses_yield_what_fresh_parses_do_across_every_dialect', 0)
    $required.Add('structural_tests::a_cancelled_extraction_stops_and_the_extractor_serves_the_next_one', 0)
    $required.Add('structural_tests::rules_the_extractor_cannot_interpret_are_unavailable_with_the_reason', 0)
    $required.Add('edits::tests::edits_turn_the_old_text_into_the_new_one_with_exact_positions', 0)
    $required.Add('edits::tests::distant_changes_are_separate_edits_narrowed_to_the_bytes_that_differ', 0)
    $required.Add('facts::tests::definitions_nest_by_their_bodies_and_duplicates_collapse', 0)
    $required.Add('facts::tests::references_take_the_innermost_definition_and_skip_definition_names', 0)
    $required.Add('rules::tests::captures_map_to_roles_and_unknown_ones_are_refused', 0)
    $required.Add('structural_tests::every_dialect_pins_its_rules_version_to_its_query', 0)
    # The indexer over the daemon's real parts (apps/daemon/src/indexing_tests.rs) and through the pipe (apps/daemon/tests/indexing.rs).
    $required.Add('indexing_tests::two_worktrees_of_one_commit_share_one_base_and_the_second_parses_nothing', 0)
    $required.Add('indexing_tests::a_snapshot_on_a_tree_base_names_the_tree_and_its_differences_are_the_overlay', 0)
    $required.Add('indexing_tests::a_base_that_also_holds_a_nested_checkouts_tree_names_no_tree', 0)
    $required.Add('indexing_tests::a_base_built_from_a_listing_names_no_tree_and_no_conversion', 0)
    $required.Add('indexing_tests::a_base_built_while_a_worktree_has_unstaged_edits_holds_the_trees_bytes', 0)
    $required.Add('indexing_tests::a_reindex_reads_only_what_changed_parses_it_incrementally_and_keeps_one_revision', 0)
    $required.Add('indexing_tests::a_lookup_in_one_repository_or_worktree_examines_none_of_anothers_candidates', 0)
    $required.Add('indexing_tests::status_lists_a_nested_independent_repository_once_indexed_and_keeps_it_on_reopen', 0)
    $required.Add('indexing_tests::an_overlay_that_would_outgrow_its_bound_moves_the_view_to_another_base', 0)
    $required.Add('indexing_tests::a_base_left_being_collected_is_collected_to_the_end_then_built_again', 0)
    $required.Add('indexing_tests::concurrent_passes_of_two_worktrees_build_their_base_once', 0)
    $required.Add('indexing_tests::a_requester_that_gives_up_stops_waiting_and_the_pass_still_publishes', 0)
    $required.Add('indexing_tests::a_requester_that_gives_up_leaves_the_others_their_answer', 0)
    $required.Add('indexing_tests::walk_settings_choose_a_revisions_files_and_key_its_tree_base', 0)
    $required.Add('indexing_tests::a_wrong_settings_file_fails_the_pass_and_the_previous_revision_keeps_serving', 0)
    $required.Add('indexing_tests::an_amendment_the_overlay_cannot_hold_moves_the_view_to_another_base', 0)
    $required.Add('indexing_tests::status_answers_for_the_latest_revision_when_a_pass_collects_the_one_it_read', 0)
    $required.Add('indexing_tests::a_submodule_that_is_not_checked_out_stays_listed_after_a_pass', 0)
    $required.Add('two_worktrees_and_a_second_repository_index_and_search_through_one_mcp_connection', 0)
    $required.Add('search_tests::a_search_waits_for_the_first_pass_and_names_its_revision_provider_and_coverage', 0)
    $required.Add('search_tests::a_search_during_the_first_pass_waits_for_it_and_starts_no_other', 0)
    $required.Add('search_tests::a_prefix_ignores_case_and_kinds_and_a_directory_narrow_the_search', 0)
    $required.Add('search_tests::a_symbol_carries_its_qualified_name_and_lines', 0)
    $required.Add('maintenance_tests::the_scheduler_drains_a_retired_workspace_and_a_stopped_drain_resumes', 0)
    $required.Add('maintenance_tests::a_pass_whose_base_is_collected_before_it_publishes_chooses_again', 0)
    $required.Add('search_tests::pages_continue_by_cursor_and_another_workspace_cannot_present_one', 0)
    $required.Add('search_tests::a_cursor_survives_a_publishing_pass_and_the_least_recently_used_past_eight_expires', 0)
    $required.Add('search_tests::a_file_that_does_not_parse_makes_the_answer_partial_and_names_it', 0)
    $required.Add('search_tests::files_no_rules_index_make_the_answer_partial_where_they_are', 0)
    $required.Add('search_tests::files_no_rules_index_are_counted_by_a_walk_of_changed_paths', 0)
    $required.Add('search_tests::an_answer_before_this_daemons_first_pass_ends_says_coverage_is_not_known', 0)
    $required.Add('search_tests::rules_that_cannot_be_used_are_unavailable_in_status_and_a_gap_where_their_files_are', 0)
    # File outlines and index coverage over the daemon's real parts (apps/daemon/src/outline_tests.rs).
    $required.Add('outline_tests::an_outline_lists_each_files_declarations_and_a_file_that_does_not_parse_is_a_gap', 0)
    $required.Add('outline_tests::an_outline_reflects_an_unstaged_edit_made_just_before_the_call', 0)
    $required.Add('outline_tests::an_outline_pages_by_cursor_and_refuses_one_of_another_workspace_file_or_operation', 0)
    $required.Add('outline_tests::index_coverage_reports_what_is_indexed_its_revision_and_its_gaps', 0)
    $required.Add('dispatch_runs_a_file_outline_and_an_index_coverage_with_every_parameter', 0)
    $required.Add('a_malformed_outline_or_coverage_is_refused_before_it_reaches_the_operation', 0)
    $required.Add('dispatch_runs_a_symbol_source_a_text_search_and_a_ranked_search_with_every_parameter', 0)
    $required.Add('edge_tests::neighbors_give_callers_and_callees_with_their_sites_in_each_language', 0)
    $required.Add('edge_tests::an_edit_made_just_before_the_call_is_in_the_edges', 0)
    $required.Add('edge_tests::two_same_named_definitions_in_different_files_give_ambiguous_candidates', 0)
    $required.Add('edge_tests::a_trace_gives_the_paths_within_its_depth_and_says_when_a_bound_cut_it', 0)
    $required.Add('edge_tests::a_trace_lists_one_gap_per_bound_with_how_much_it_cut', 0)
    $required.Add('edge_tests::a_deleted_declarations_edges_are_gone_at_the_next_revision', 0)
    $required.Add('edge_tests::another_workspaces_handle_or_cursor_is_refused', 0)
    # The recorded graph corpus (tests/fixtures/corpus): each case's answer or its recorded known miss.
    $required.Add('corpus_tests::every_corpus_case_gives_its_recorded_answer_or_its_recorded_miss', 0)
    $required.Add('snapshot::tests::a_revision_collected_between_reading_latest_and_holding_it_is_refused', 0)
    $required.Add('snapshot::tests::a_held_revision_is_kept_and_holds_none_of_the_revisions_after_it', 0)
    $required.Add('snapshot::tests::a_workspace_first_seen_holds_nothing_older_than_its_latest_revision', 0)
    $required.Add('snapshot::tests::cursors_keep_their_revision_for_the_grace_period_and_at_most_eight', 0)
    # Read your own writes (ADR 0006): the watch (crates/host/tests/watch.rs), the composed service
    # (apps/daemon/src/freshness_tests.rs) and the real daemon over MCP (apps/daemon/tests/freshness.rs).
    $required.Add('a_barrier_returns_after_the_delayed_sink_has_every_earlier_change', 0)
    $required.Add('a_barrier_never_joins_a_cookie_issued_before_it_arrived', 0)
    $required.Add('freshness_tests::a_checkout_unwatched_by_three_timeouts_is_watched_again_once_reopened', 0)
    $required.Add('freshness_tests::a_burst_past_the_path_limit_becomes_one_full_pass', 0)
    $required.Add('slots::slot_tests::an_interactive_flood_does_not_starve_background_work', 0)
    $required.Add('slots::slot_tests::interactive_work_goes_first', 0)
    $required.Add('slots::slot_tests::repositories_take_turns_within_a_class', 0)
    $required.Add('cookies_are_never_counted_and_leave_nothing_behind', 0)
    $required.Add('changes_are_classified_by_the_walks_rules_and_gits', 0)
    $required.Add('an_overflow_marks_a_rescan_and_resolves_waiting_barriers_and_the_watch_stays_live', 0)
    $required.Add('a_late_cookie_times_out_at_a_second_and_three_in_a_row_unwatch_the_checkout', 0)
    $required.Add('a_deleted_root_is_released_at_once_and_reported_gone', 0)
    $required.Add('a_unc_path_is_remote_and_a_local_one_is_not', 0)
    $required.Add('a_nested_checkout_is_classified_under_its_own_ignore_rules', 0)
    $required.Add('a_walk_of_paths_lists_what_the_whole_walk_lists_beneath_each_path', 0)
    $required.Add('a_walk_records_the_repository_state_files_it_depends_on', 0)
    $required.Add('freshness_tests::touching_a_file_runs_one_pass_that_publishes_nothing_and_the_next_query_runs_none', 0)
    $required.Add('freshness_tests::two_same_size_writes_within_one_tick_are_both_indexed', 0)
    $required.Add('freshness_tests::a_burst_of_fifty_edits_costs_one_or_two_passes_and_the_query_sees_every_edit', 0)
    $required.Add('freshness_tests::renames_unignores_and_walk_pattern_edits_are_seen_by_the_next_query', 0)
    $required.Add('freshness_tests::a_rename_that_changes_only_case_leaves_nothing_at_the_old_spelling', 0)
    $required.Add('freshness_tests::an_overflow_while_a_barrier_waits_resolves_it_into_a_full_catch_up', 0)
    $required.Add('freshness_tests::an_overflow_after_the_barrier_sends_the_call_to_a_full_catch_up', 0)
    $required.Add('freshness_tests::repository_state_changes_are_seen_by_the_next_query_without_counting_anything', 0)
    $required.Add('freshness_tests::a_worktree_deleted_while_watched_is_gone_and_once_recreated_is_watched_again', 0)
    $required.Add('freshness_tests::a_thousand_calls_with_no_edits_run_no_pass_and_leave_git_status_unchanged', 0)
    $required.Add('freshness_tests::a_catch_up_held_past_two_seconds_answers_partial', 0)
    $required.Add('freshness_tests::a_cancelled_waiter_leaves_and_the_pass_publishes_for_the_other', 0)
    $required.Add('freshness_tests::a_late_cookie_fails_the_barrier_at_a_second_and_marks_a_rescan', 0)
    $required.Add('freshness_tests::an_unwatched_checkout_answers_unwatched_without_a_pass', 0)
    $required.Add('freshness_tests::a_catch_up_beside_eight_cold_passes_is_recorded', 0)
    $required.Add('every_search_through_mcp_finds_the_name_written_just_before_it_in_a_main_checkout', 0)
    $required.Add('every_search_through_mcp_finds_the_name_written_just_before_it_in_a_linked_worktree', 0)
    $required.Add('view_collection::holding_an_old_revision_keeps_it_whole_and_collects_every_revision_after_it_but_the_latest', 0)
    $required.Add('symbol_index::definition_names_list_each_name_of_the_view_once_in_fold_order_in_pages_of_any_limit', 0)
    $required.Add('anchors::tests::line_endings_do_not_change_the_hash_and_other_bytes_do', 0)
    $required.Add('anchors::tests::a_range_moves_with_its_unchanged_lines_and_widens_over_changed_ones', 0)
    $required.Add('anchors::tests::words_split_on_code_boundaries', 0)
    $required.Add('read_bounds_tests::a_text_search_page_stops_at_its_file_or_byte_bound_and_its_cursor_walks_on_to_the_end', 0)
    $required.Add('read_bounds_tests::a_ranked_search_over_more_names_than_its_bound_ranks_the_first_and_says_so', 0)
    $required.Add('read_bounds_tests::a_ranked_page_stops_after_its_bound_of_names_and_its_cursor_walks_on_to_the_end', 0)
    $required.Add('view_collection::a_version_only_a_collected_revision_held_goes_and_one_a_kept_revision_also_holds_stays', 0)
    $required.Add('view_collection::a_keep_list_longer_than_the_limit_is_refused_and_deletes_nothing', 0)
    $required.Add('view_collection::collect_revisions_deletes_at_most_limit_revisions_skipping_the_held_ones', 0)
    $required.Add('view_collection::collect_revisions_deletes_at_most_a_page_of_overlay_files_per_call_past_the_ones_held', 0)
    $required.Add('dispatch_runs_a_symbol_search_with_every_parameter', 0)
    $required.Add('dispatch_runs_neighbors_and_a_trace_with_every_parameter', 0)
    # Semantic routing (ADR 0003): the composed service over a scripted server (apps/daemon/src/semantic_tests.rs).
    $required.Add('dispatch_runs_a_definition_by_line_or_by_offset', 0)
    $required.Add('dispatch_runs_references_diagnostics_and_generated_text', 0)
    $required.Add('dispatch_runs_hover_implementations_and_call_hierarchy', 0)
    $required.Add('semantic_tests::references_and_diagnostics_answer_each_worktree_from_its_own_bytes_as_they_stand', 0)
    $required.Add('semantic_tests::a_generated_locations_text_is_readable_at_its_revision_and_expires_after_a_sync', 0)
    $required.Add('semantic_tests::sixteen_views_over_eight_worktrees_and_two_repositories_share_a_worker_that_holds_eight', 0)
    $required.Add('semantic_tests::an_overlay_that_edits_a_semantic_input_reads_its_own_checkout_and_one_that_does_not_shares_the_base', 0)
    $required.Add('semantic_tests::a_view_whose_inputs_change_is_closed_and_reopened_on_its_own_checkout', 0)
    $required.Add('semantic_tests::a_shared_base_view_syncs_to_a_newer_revision_in_the_same_session', 0)
    $required.Add('semantic_tests::one_repositorys_burst_does_not_hold_up_another_repositorys_call_on_a_shared_worker', 0)
    $required.Add('semantic_tests::a_server_that_crashes_on_every_start_is_given_up_after_a_bounded_number_of_restarts', 0)
    $required.Add('semantic_tests::a_server_that_stops_is_restarted_and_its_views_reopened', 0)
    $required.Add('semantic_tests::a_given_up_server_is_tried_again_after_a_wait_and_serves_once_installed', 0)
    $required.Add('semantic_tests::a_worker_restarted_after_its_idle_stop_finds_its_base_checkout_prepared', 0)
    $required.Add('semantic_tests::an_edit_made_while_a_definition_runs_makes_it_partial_and_the_next_one_complete_once_the_view_syncs', 0)
    $required.Add('a_malformed_search_is_refused_before_it_reaches_the_operation', 0)
    $required.Add('structural::tests::a_cursor_round_trips_and_a_malformed_one_is_refused', 0)
    $required.Add('structural::tests::a_handle_round_trips_and_a_malformed_one_is_refused', 0)
    # Source bytes for the indexer (crates/host/tests/source.rs).
    $required.Add('a_trees_files_are_the_bytes_a_fresh_clone_writes_and_the_files_its_walk_lists', 0)
    $required.Add('a_trees_bytes_follow_its_own_attributes_not_the_worktrees', 0)
    $required.Add('a_tree_lists_what_the_walk_lists_under_the_same_settings', 0)
    $required.Add('two_concurrent_acquisitions_of_one_key_prepare_once', 0)
    $required.Add('a_cancelled_waiter_leaves_the_others_preparation_running', 0)
    $required.Add('a_different_conversion_hash_gets_another_checkout', 0)
    $required.Add('a_checkout_is_deleted_after_its_grace_period_and_not_before', 0)
    $required.Add('its_disk_use_is_reported_and_counted_against_the_budget', 0)
    $required.Add('a_written_files_bytes_equal_the_base_maps_under_two_autocrlf_settings', 0)
    $required.Add('a_failed_prepare_step_leaves_nothing_and_stands_until_it_lapses', 0)
    $required.Add('a_prepare_step_sees_the_repository_of_its_tree_without_touching_the_source', 0)
    $required.Add('a_bare_program_name_starts_a_cmd_shim_on_the_processes_path', 0)
    $required.Add('a_step_for_each_matching_file_runs_once_per_written_file_in_path_order', 0)
    $required.Add('a_prepared_checkout_outlives_its_store_and_an_unprepared_one_does_not', 0)
    $required.Add('grace_at_least_lengthens_the_grace_period_and_never_shortens_it', 0)
    $required.Add('the_idle_checkout_released_longest_ago_is_evicted_first', 0)
    $required.Add('a_tree_entry_that_cannot_be_written_as_itself_is_refused', 0)
    $required.Add('a_preparation_that_panics_fails_its_waiters_and_is_not_joined_later', 0)
    $required.Add('the_last_waiter_leaving_ends_a_running_step_and_removes_its_checkout', 0)
    $required.Add('a_job_process_tree_is_measured_moved_and_ended_as_one_inside_its_starters_job', 0)
    $required.Add('a_tree_is_listed_beneath_its_prefix_without_its_submodules', 0)
    $required.Add('a_tree_that_does_not_exist_is_an_error', 0)
    $required.Add('a_tree_read_stops_when_cancelled_or_when_the_visitor_breaks', 0)
    $required.Add('a_working_file_is_read_whole_with_its_stat_and_a_missing_one_is_none', 0)
    $required.Add('tests::the_reported_csharp_grammar_version_is_the_locked_one', 0)
    $required.Add('tests::the_settings_table_takes_a_solution_builds_restores_inputs_and_the_server_block', 0)
    # The C# plugin (ADR 0005 §2-4): placement and sharing keys, prepare steps and its two
    # servers. Its routing over the daemon's real parts is in tests/scenarios/csharp.
    $required.Add('tests::it_recognizes_its_files_and_offers_the_language_server_answers', 0)
    $required.Add('backend::tests::views_share_a_process_only_when_their_table_agrees_on_what_acts_on_it', 0)
    $required.Add('backend::tests::a_fork_key_starts_the_csharp_worker_and_an_own_key_the_dedicated_server', 0)
    $required.Add('backend::tests::the_base_restores_its_solution_then_builds_and_restores_each_entry_expanding_patterns', 0)
    $required.Add('worker::tests::the_worker_description_is_consistent_and_names_the_views_solution_beneath_the_base', 0)
    # The Go and TypeScript plugins (ADR 0003 §2): discovery, placement and their servers'
    # diagnostics. Their routing over the daemon's real parts with gopls and
    # typescript-language-server is in tests/scenarios/go and tests/scenarios/typescript.
    $required.Add('tests::it_recognizes_go_files_and_offers_the_language_server_answers', 0)
    $required.Add('tests::it_recognizes_typescript_files_and_offers_the_language_server_answers', 0)
    # The installed TypeScript chooses tsc --lsp or typescript-language-server; the scenario
    # native_compiler_by_installed_version installs both with bun.
    $required.Add('installed::tests::the_installed_major_version_chooses_the_server', 0)
    $required.Add('installed::tests::a_nested_platform_package_is_found', 0)
    # An npm alias of TypeScript 7 and the [languages.typescript] typescript setting; the
    # scenario installed_by_alias_or_setting installs them with bun.
    $required.Add('installed::tests::an_aliased_typescript_7_wins_over_the_plain_package', 0)
    $required.Add('installed::tests::each_directory_upward_is_asked_for_an_alias_then_its_own_install', 0)
    $required.Add('installed::tests::the_setting_names_the_package_whatever_detection_would_choose', 0)
    $required.Add('installed::tests::the_setting_is_a_relative_path_inside_the_checkout', 0)
    $required.Add('server::tests::the_named_package_is_the_tsserver_the_server_runs', 0)
    $required.Add('backend::tests::each_key_names_its_server_and_a_missing_compiler_is_unavailable', 0)
    $required.Add('discovery::tests::embed_directives_give_each_pattern_quoted_or_not_without_its_all_prefix', 0)
    $required.Add('discovery::tests::an_embed_pattern_is_anchored_at_its_files_directory', 0)
    $required.Add('discovery::tests::project_files_manifests_and_lockfiles_are_inputs_and_sources_are_not', 0)
    $required.Add('backend::tests::every_view_joins_the_daemon_of_its_process_configuration_on_the_checkout_its_inputs_allow', 0)
    $required.Add('server::tests::tsserver_diagnostics_become_protocol_items_counted_from_zero', 0)
    # Provider restart, cancellation and stale diagnostics with the real C# worker, gopls and
    # typescript-language-server (apps/daemon/src/restart_tests.rs).
    $required.Add('restart_tests::a_killed_gopls_daemon_restarts_and_answers_each_view_at_its_current_revision', 0)
    $required.Add('restart_tests::a_killed_typescript_server_restarts_its_view_alone_at_the_current_revision', 0)
    $required.Add('restart_tests::a_killed_csharp_worker_restarts_and_answers_its_views_at_the_current_revision', 0)
    $required.Add('restart_tests::a_cancelled_call_cancels_its_server_request_and_frees_its_slot_while_its_sharer_is_answered', 0)
    $required.Add('server::tests::a_tsserver_rename_of_a_module_moves_its_file_keeping_the_extension', 0)
    $required.Add('server::tests::a_new_name_is_an_identifier_or_for_a_moved_module_a_file_name', 0)
    # Milestone 2's cross-repository isolation cases through the pipe (apps/daemon/src/isolation_tests.rs).
    # The edit service (ADR 0007): its journal, recovery after a stopped apply, and the splice
    # that keeps encoding and line endings. Rename preview and apply through the daemon's real
    # parts are in tests/scenarios.
    $required.Add('edit_tests::recovery_after_a_stop_mid_apply_finishes_the_plan_and_preserves_an_external_edit', 0)
    $required.Add('a_daemon_killed_mid_apply_is_recovered_by_the_next_one_on_its_state_directory', 0)
    # Every scenario of tests/scenarios, one daemon per language with its real server
    # (apps/daemon/src/scenario_tests.rs); each runner fails when its directory is empty.
    $required.Add('scenario_tests::go_scenarios', 0)
    $required.Add('scenario_tests::typescript_scenarios', 0)
    $required.Add('scenario_tests::csharp_scenarios', 0)
    $required.Add('scenario_tests::mixed_scenarios', 0)
    # Markdown beside Go: headings as sections, code names as references in any language.
    $required.Add('scenario_tests::markdown_scenarios', 0)
    $required.Add('scenario_tests::cpp_scenarios', 0)
    $required.Add('scenario_tests::a_pattern_matches_what_it_describes_and_names_where_it_does_not', 0)
    $required.Add('source::tests::character_columns_skip_a_byte_order_mark_and_count_scalar_values', 0)
    $required.Add('text::tests::a_server_that_counts_the_mark_is_sent_it_and_counts_it_on_the_first_line_only', 0)
    $required.Add('journal::tests::records_read_back_by_state_and_workspace_and_are_removed_whole', 0)
    $required.Add('dispatch_prepares_a_rename_and_applies_a_plan', 0)
    $required.Add('edit::tests::a_splice_keeps_every_other_byte_and_the_files_line_ending', 0)
    $required.Add('edit::tests::an_edit_a_backend_could_only_get_wrong_is_refused', 0)
    $required.Add('edit::tests::a_staged_file_is_named_beside_its_target_by_its_plan', 0)
    $required.Add('isolation_tests::two_repositories_sharing_a_symbol_and_its_files_answer_each_session_from_its_own_workspace', 0)
    $required.Add('isolation_tests::two_csharp_repositories_on_one_tree_each_get_their_own_worker_and_answers', 0)
    $required.Add('isolation_tests::a_lead_disconnected_during_a_call_leaves_its_reviewer_and_the_other_repository_served', 0)
    $required.Add('isolation_tests::a_worktree_recreated_at_its_path_refuses_the_old_workspaces_handle_cursors_and_revision', 0)
    $required.Add('tests::the_reported_go_grammar_version_is_the_locked_one', 0)
    $required.Add('tests::the_reported_typescript_grammar_version_is_the_locked_one', 0)
    $required.Add('tests::the_reported_markdown_grammar_version_is_the_locked_one', 0)
    $required.Add('tests::it_recognizes_markdown_files_and_has_no_backend', 0)
    $required.Add('tests::the_reported_cpp_grammar_version_is_the_locked_one', 0)
    $required.Add('tests::the_vendored_cpp_grammar_is_the_one_its_version_names', 0)
    $required.Add('a_conflicted_file_is_listed', 0)
    $required.Add('nested_checkouts_are_walked_under_their_own_rules_and_another_worktree_is_not_entered', 0)
    $required.Add('a_plain_directory_lists_everything_and_walks_a_repository_inside_it', 0)
    $required.Add('links_are_reported_as_gaps_and_not_followed', 0)
    $required.Add('a_name_that_cannot_be_a_workspace_path_is_a_gap', 0)
    $required.Add('conversion_settings_differ_exactly_when_their_inputs_do', 0)
    $required.Add('a_cancelled_walk_stops_and_reports_the_interruption', 0)
    $required.Add('a_nested_repository_inside_a_tracked_directory_is_its_own_checkout', 0)
    $required.Add('a_nested_checkout_that_cannot_be_read_is_a_gap_and_the_rest_is_walked', 0)
    $required.Add('ignored_and_index_only_attributes_files_count_toward_the_conversion', 0)
    $required.Add('usage::tests::concurrent_askers_share_measurements_on_the_measuring_thread', 0)
    $required.Add('usage::tests::a_connection_past_its_allowance_is_refused_until_one_is_answered', 0)
    $required.Add('an_mcp_connection_refuses_a_call_past_its_places', 0)
    $required.Add('admission::tests::a_share_runs_its_limit_and_a_freed_thread_goes_round_robin_to_shares_below_theirs', 0)
    $required.Add('admission::tests::a_share_past_its_waiting_limit_is_busy_and_another_is_still_admitted', 0)
    $required.Add('admission::tests::a_thread_granted_to_a_waiter_that_then_leaves_goes_to_the_next_and_all_is_forgotten', 0)
    $required.Add('admission::tests::a_connection_holds_its_places_and_no_more', 0)
    $required.Add('fair::tests::an_origin_passed_over_keeps_its_turn_and_is_served_once_eligible', 0)
    $required.Add('a_direct_client_that_never_reads_is_no_longer_read_and_others_are_still_served', 0)
    $required.Add('the_bridge_tries_again_when_a_daemon_closes_without_answering', 0)
    $required.Add('concurrent_first_bridges_start_one_daemon_and_each_gets_its_own_answer', 0)
    $required.Add('the_host_sees_end_of_file_when_stdin_closes_although_the_daemon_lives_on', 0)
    $required.Add('daemon_start_and_stop_manage_the_daemon_of_the_state_directory', 0)
    $required.Add('a_refused_preamble_is_the_bridges_plain_error', 0)
    $required.Add('a_bridge_replaces_a_daemon_of_another_build_and_open_sessions_carry_on', 0)
    $required.Add('a_session_keeps_its_workspace_attached_and_watched_across_a_daemon_swap', 0)
    $required.Add('peer::tests::a_pipe_served_by_another_account_is_refused', 0)
    $required.Add('peer::tests::the_owner_check_accepts_this_user_and_refuses_any_other', 0)
    $required.Add('relay::tests::the_session_tracks_unanswered_requests_and_the_handshake_across_split_lines', 0)
    $required.Add('relay::tests::every_request_of_a_chunk_the_daemon_never_took_is_answered', 0)
    $required.Add('relay::tests::a_host_line_split_across_a_reconnect_arrives_whole', 0)
    $required.Add('relay::tests::the_host_s_attachments_are_reopened_once_per_root_and_released_with_the_last', 0)
    $required.Add('relay::tests::a_compact_answer_names_its_attachment_by_its_key_not_by_the_first_att_', 0)
    $required.Add('server::tests::the_gopls_description_is_consistent', 0)
    $required.Add('server::tests::the_typescript_language_server_description_is_consistent', 0)
    $required.Add('native::tests::the_native_typescript_description_is_consistent', 0)
    $required.Add('server::tests::the_roslyn_description_is_consistent_and_opens_the_views_anchor_under_the_server_root', 0)
    $required.Add('source::tests::positions_after_non_ascii_text_differ_by_encoding_and_round_trip', 0)
    $required.Add('source::tests::a_span_is_the_lines_of_its_first_and_last_bytes', 0)
    # Management (milestone 5): the memory budget and its labelled grants, the log's tail,
    # index progress mid-pass, and every management method through dispatch. Worker state,
    # warm and restart with gopls are in tests/scenarios/go/worker_management.json; the rest
    # through the real daemon is in the TypeScript client's tests.
    $required.Add('budget::tests::a_claim_waits_for_room_in_turn_and_a_dropped_grant_makes_it', 0)
    $required.Add('a_helper_claims_its_memory_before_it_starts_and_is_labelled_by_its_process', 0)
    $required.Add('log::tests::the_tail_is_the_last_lines_oldest_first_and_says_when_more_came_before', 0)
    $required.Add('indexing_tests::a_running_pass_reports_its_phase_and_what_it_has_walked_and_read', 0)
    $required.Add('dispatch_runs_each_management_method', 0)
    $required.Add('the_workspace_listing_pages_by_repository_then_workspace_and_names_who_holds_each', 0)
    $required.Add('semantic_tests::restarting_a_given_up_worker_clears_its_failures_and_serves_at_once', 0)
    $required.Add('semantic_tests::a_call_in_flight_when_its_worker_is_restarted_is_answered_by_the_successor', 0)
    $required.Add('semantic_tests::warming_while_the_first_query_runs_opens_the_view_once_and_both_are_answered', 0)
    # Wire (crates/protocol): JSON-RPC error objects with typed data, schemas, dispatch surface.
    $required.Add('every_error_code_has_a_fixture', 0)
    $required.Add('id::tests::revision_sequence_round_trips_u64_max_as_a_string', 0)
    $required.Add('every_error_code_with_data_has_a_fully_typed_data_schema', 0)
    $required.Add('the_untyped_data_check_rejects_free_form_schemas', 0)
    $required.Add('every_error_is_a_json_rpc_error_object_with_typed_data_beside_its_code', 0)
    $required.Add('deserialization_rejects_a_mismatched_integer_or_data_for_another_code', 0)
    $required.Add('every_fixture_validates_against_its_generated_schema', 0)
    $required.Add('the_schema_validator_rejects_values_the_schema_forbids', 0)
    $required.Add('an_interruption_has_one_wire_form_wherever_it_was_observed', 0)
    $required.Add('store_failures_carry_each_kind_with_its_detail', 0)
    $required.Add('dispatch_does_not_expose_connection_or_maintenance_calls', 0)
    # Git probe and root identity (crates/host): interruption stops the whole process tree,
    # Git's output cannot wedge it, and Git's wording never decides plain.
    $required.Add('root_identity_is_unchanged_by_branch_switch_and_worktree_move', 0)
    $required.Add('root_identity_changes_when_worktree_is_removed_and_added_at_the_same_path', 0)
    $required.Add('probe_refuses_a_worktree_whose_git_file_points_nowhere', 0)
    $required.Add('probe_without_git_executable_handles_plain_directories_and_refuses_repositories', 0)
    $required.Add('probe_decides_plain_by_markers_when_git_fails_with_unfamiliar_text', 0)
    $required.Add('probe_with_a_passed_deadline_or_raised_cancel_starts_no_git', 0)
    $required.Add('probe_stops_git_and_its_descendants_when_the_deadline_passes_mid_call', 0)
    $required.Add('probe_stops_git_and_its_descendants_when_cancelled_from_another_thread', 0)
    $required.Add('probe_without_a_deadline_stops_git_and_its_descendants_at_its_own_time_limit', 0)
    $required.Add('probe_drains_large_output_on_both_pipes_without_deadlock', 0)
    # Store (crates/sqlite): indexed reads, reads beside writes, fair bounded queues,
    # interruption, atomic bounded batches, typed failures, pruning.
    $required.Add('tests::records_survive_reopen_including_high_bit_values', 0)
    $required.Add('tests::every_statement_of_every_store_is_served_by_an_index_with_and_without_statistics', 0)
    $required.Add('view_tests::a_lookup_in_one_repository_examines_only_its_own_candidates_whatever_another_holds', 0)
    $required.Add('view_tests::an_exact_lookup_examines_only_candidates_of_exactly_that_name_not_its_case_variants', 0)
    $required.Add('view_tests::a_prefix_whose_candidates_kinds_all_reject_stops_after_exactly_page_limit_examined', 0)
    $required.Add('view_tests::superseded_versions_are_examined_until_collect_revisions_removes_them', 0)
    $required.Add('fact_store::get_many_answers_a_prefix_that_stops_before_the_record_past_the_row_limit', 0)
    $required.Add('fact_store::get_all_returns_every_files_facts_when_together_they_pass_the_row_limit', 0)
    $required.Add('fact_store::a_sweep_deletes_only_unreferenced_records_stored_before_the_cutoff', 0)
    $required.Add('hash_cache_store::prune_retired_refuses_a_workspace_with_stat_rows_until_forget_workspace_drains_them', 0)
    $required.Add('view_store::every_retained_revision_reads_exactly_its_own_files_through_every_read', 0)
    $required.Add('view_store::the_row_limit_splits_a_pass_across_calls_posting_whole_files_only', 0)
    $required.Add('view_store::a_publication_that_fails_part_way_writes_nothing', 0)
    $required.Add('view_store::each_revision_names_its_base_with_the_origin_it_was_built_from', 0)
    $required.Add('view_store::extending_a_base_with_entries_equal_to_its_own_adds_only_the_new_ones', 0)
    $required.Add('view_store::a_base_lists_its_own_entries_in_pages_whatever_uses_it', 0)
    $required.Add('view_collection::a_workspace_revived_between_forget_calls_holds_whole_revisions_or_none', 0)
    $required.Add('view_collection::prune_waits_for_forget_workspace_to_drain_the_overlay_and_then_deletes_the_record', 0)
    $required.Add('view_collection::collect_revisions_deletes_at_most_the_row_limit_of_postings_per_call', 0)
    $required.Add('view_collection::an_unreferenced_old_base_is_deleted_with_its_postings_over_several_bounded_calls', 0)
    $required.Add('symbol_index::paging_through_a_name_in_both_streams_with_any_limit_yields_exactly_the_models_hits', 0)
    $required.Add('symbol_index::a_cursor_of_another_revision_or_list_or_a_malformed_one_is_refused', 0)
    $required.Add('symbol_index::a_definition_hit_carries_its_lines_and_containers', 0)
    $required.Add('view_collection::a_workspace_revived_after_forget_finished_cannot_reuse_a_sequence', 0)
    $required.Add('view_collection::prune_fails_while_the_overlay_holds_revisions_or_entries_and_takes_the_emptied_map_with_it', 0)
    $required.Add('view_store::an_index_cursor_is_refused_with_any_target_but_the_one_that_issued_it', 0)
    $required.Add('fact_store::a_sweep_cursor_of_another_sweep_is_refused_and_its_own_continues', 0)
    $required.Add('symbol_index::counts_and_gaps_match_the_model_with_errors_files_without_a_profile_and_a_hidden_base_gap', 0)
    $required.Add('db::tests::a_read_completes_while_a_write_is_held_open_and_sees_the_state_before_it', 0)
    $required.Add('tests::a_store_read_completes_while_a_registry_write_is_held_open_and_sees_the_old_state', 0)
    $required.Add('db::tests::queued_interactive_jobs_run_before_queued_background_jobs', 0)
    $required.Add('db::tests::a_full_class_queue_refuses_a_submit_as_busy_while_the_other_class_still_queues', 0)
    $required.Add('db::tests::a_waiting_reader_is_interrupted_promptly_by_cancellation_and_its_job_never_runs', 0)
    $required.Add('db::tests::a_waiting_reader_is_interrupted_at_its_deadline_and_its_job_never_runs', 0)
    $required.Add('db::tests::a_queued_write_whose_caller_is_cancelled_returns_interrupted_and_never_runs', 0)
    $required.Add('db::tests::a_queued_write_whose_deadline_passes_returns_interrupted_and_never_runs', 0)
    $required.Add('db::tests::a_call_already_interrupted_is_refused_before_it_waits_or_runs', 0)
    $required.Add('db::tests::an_origin_behind_another_origins_backlog_runs_after_at_most_one_more_backlog_job', 0)
    $required.Add('db::tests::a_released_reader_goes_to_the_waiter_the_policy_picks', 0)
    $required.Add('db::tests::a_full_origin_queue_refuses_that_origin_as_busy_while_another_origin_queues_and_runs', 0)
    $required.Add('db::tests::a_full_origin_waiter_queue_refuses_that_origin_while_another_origin_waits_and_reads', 0)
    $required.Add('db::tests::a_queued_background_write_runs_after_at_most_the_configured_interactive_streak', 0)
    $required.Add('db::tests::a_batch_above_the_limit_is_refused_and_a_page_is_clamped', 0)
    $required.Add('fair::tests::a_continuous_interactive_supply_cannot_starve_one_background_entry', 0)
    $required.Add('fair::tests::a_withdrawn_entry_is_never_served_frees_its_slot_and_drops_an_empty_origin', 0)
    $required.Add('tests::concurrent_find_or_create_in_one_transaction_creates_one_repository_and_all_see_its_id', 0)
    $required.Add('tests::prune_deletes_old_retired_workspaces_their_nested_rows_and_unreferenced_repositories', 0)
    $required.Add('error::tests::sqlite_result_codes_map_to_their_store_error_kind', 0)
    $required.Add('error::tests::a_statement_that_does_not_match_the_schema_is_internal_and_a_bad_stored_value_is_corrupt', 0)
    # Registry (crates/service): no registry lock across I/O, one transaction per open,
    # connections and cancellation, resolve cost and failures, maintenance.
    $required.Add('concurrent_opens_of_one_new_root_create_one_workspace', 0)
    $required.Add('a_restarted_registry_keeps_ids_and_forgets_attachments', 0)
    $required.Add('a_restarted_registry_reports_nested_checkouts_without_reopening', 0)
    $required.Add('an_unknown_toy_language_appears_in_status_with_its_capabilities', 0)
    $required.Add('resolve_returns_while_another_open_is_blocked_in_a_slow_probe', 0)
    $required.Add('an_open_completes_while_another_open_is_blocked_in_a_slow_probe', 0)
    $required.Add('resolve_returns_while_another_open_is_held_inside_its_store_transaction', 0)
    $required.Add('an_open_waiting_for_the_writer_leaves_when_cancelled_or_out_of_time_without_the_holder_finishing', 0)
    $required.Add('every_open_is_exactly_one_store_transaction', 0)
    $required.Add('a_failed_write_leaves_no_repository_and_no_workspace_and_a_retry_succeeds', 0)
    $required.Add('an_open_for_a_connection_that_is_not_connected_is_refused_before_any_work', 0)
    $required.Add('disconnect_during_an_open_held_in_the_probe_leaves_no_attachment', 0)
    $required.Add('disconnect_during_an_open_held_in_its_store_transaction_leaves_no_attachment', 0)
    $required.Add('an_open_already_cancelled_or_out_of_time_runs_no_probe_and_no_store_call', 0)
    $required.Add('a_cancellation_during_a_submodule_probe_starts_no_superproject_probe', 0)
    $required.Add('a_cancellation_seen_before_the_write_registers_nothing_and_mints_no_attachment', 0)
    $required.Add('a_cancellation_during_the_write_keeps_the_record_and_mints_no_attachment', 0)
    $required.Add('an_interrupted_probe_reports_its_own_reason_and_never_invalid_root', 0)
    $required.Add('resolve_costs_one_store_snapshot_and_one_identity_query', 0)
    $required.Add('identity_failures_of_a_registered_root_are_gone_or_io_and_never_invalid_root', 0)
    $required.Add('a_failed_retirement_is_retried_on_the_next_resolve', 0)
    $required.Add('a_plain_ancestor_retired_after_it_was_verified_is_not_reused', 0)
    $required.Add('resolve_does_not_retire_a_workspace_reopened_at_its_new_path_after_the_comparison', 0)
    $required.Add('open_resolve_status_and_construction_never_prune', 0)
    $required.Add('maintenance_retires_a_gone_checkout_unopened_for_retention_then_prunes_it_after_retention_again', 0)
    $required.Add('maintenance_leaves_a_recently_opened_gone_checkout_and_a_long_unopened_present_one_live', 0)
    $required.Add('maintenance_retires_a_replaced_checkout_unopened_for_retention', 0)
    $required.Add('maintenance_leaves_a_checkout_whose_root_cannot_be_read_for_a_later_pass', 0)
    $required.Add('maintenance_does_not_retire_a_workspace_reopened_after_it_was_checked', 0)
    $required.Add('a_maintenance_pass_is_bounded_reports_more_and_the_next_pass_continues', 0)
    $required.Add('a_checkout_retired_as_gone_is_revived_with_its_id_when_the_same_directory_is_opened', 0)
    $required.Add('a_store_failure_during_maintenance_is_an_error_and_a_following_open_succeeds', 0)
    $required.Add('a_cancelled_maintenance_pass_stops_between_checks_and_writes_nothing', 0)
    # The registry on real Git with the real store (apps/daemon/tests/workspace_registry.rs).
    $required.Add('real_a_moved_worktree_retired_as_gone_is_revived_with_its_original_id_at_its_new_path', 0)
    $required.Add('real_a_removed_worktree_left_unopened_is_retired_by_maintenance_then_pruned_and_its_id_becomes_unknown', 0)
    $required.Add('real_a_workspace_retired_by_recreation_is_pruned_after_retention_and_its_id_becomes_unknown', 0)
    $required.Add('real_a_worktree_whose_git_file_points_nowhere_is_an_invalid_root_and_registers_nothing', 0)
    $required.Add('real_an_already_cancelled_open_registers_nothing_and_mints_no_attachment', 0)
    $required.Add('real_an_open_cancelled_while_git_runs_registers_nothing_and_leaves_no_git_process', 0)
    $required.Add('real_bare_repository_is_no_checkout_listing_its_worktrees', 0)
    $required.Add('real_concurrent_opens_of_one_new_checkout_from_many_connections_register_it_once', 0)
    $required.Add('real_disconnect_during_an_open_held_inside_git_leaves_no_attachment', 0)
    $required.Add('real_external_linked_worktree_joins_its_repository_with_its_own_workspace', 0)
    $required.Add('real_nested_independent_repository_is_its_own_repository', 0)
    $required.Add('real_plain_directory_is_one_workspace_and_its_subdirectory_reuses_it', 0)
    $required.Add('real_release_twice_and_disconnect_leave_other_connections_attached', 0)
    $required.Add('real_reopening_a_checkout_or_subdirectory_returns_the_same_workspace_and_resolved_root', 0)
    $required.Add('real_restart_on_the_same_database_keeps_ids_and_nested_and_forgets_attachments', 0)
    $required.Add('real_submodule_is_its_own_repository_with_the_superproject_as_parent', 0)
    $required.Add('real_unrelated_repositories_with_the_same_leaf_names_get_distinct_ids', 0)
    $required.Add('real_wire_dispatch_opens_status_and_releases_two_checkouts_on_one_connection', 0)
    $required.Add('real_wire_open_on_a_connection_that_never_connected_is_cancelled_before_git_runs', 0)
    $required.Add('real_worktree_move_keeps_the_workspace_id_after_reopening', 0)
    $required.Add('real_worktree_removed_and_added_at_the_same_path_gets_a_new_workspace', 0)
    $required.Add('sqlite_conformance::repositories_are_found_by_id_and_by_kind_plus_the_whole_anchor_identity', 0)
    $required.Add('sqlite_conformance::workspaces_by_identity_lists_live_first_then_latest_retired_within_one_repository_and_incarnation', 0)
    $required.Add('sqlite_conformance::live_workspaces_at_ignores_case_and_separators_and_skips_retired_records', 0)
    $required.Add('sqlite_conformance::repositories_page_in_id_order_including_high_bit_ids', 0)
    $required.Add('sqlite_conformance::live_workspaces_in_pages_one_repositorys_live_workspaces_in_id_order_with_their_nested_lists', 0)
    $required.Add('sqlite_conformance::live_workspaces_opened_before_is_oldest_first_continues_within_equal_times_and_excludes_the_bound', 0)
    $required.Add('sqlite_conformance::a_put_replaces_the_record_by_id_including_its_whole_nested_list_in_order', 0)
    $required.Add('sqlite_conformance::a_page_limit_of_zero_returns_nothing_and_a_larger_limit_is_clamped', 0)
    $required.Add('sqlite_conformance::prune_takes_at_most_limit_oldest_retirement_first_and_a_short_result_means_none_are_left', 0)
    $required.Add('sqlite_conformance::prune_deletes_repositories_left_unused_and_keeps_one_with_a_child_or_a_workspace', 0)
    $required.Add('sqlite_conformance::prune_with_a_limit_above_the_batch_limit_is_refused_and_deletes_nothing', 0)
    $required.Add('sqlite_conformance::a_transaction_past_the_batch_limit_is_refused_and_rolled_back', 0)
    $required.Add('sqlite_conformance::a_nested_list_past_the_batch_limit_is_refused_and_nothing_is_written', 0)
    $required.Add('sqlite_conformance::a_write_breaking_a_reference_is_a_constraint_failure_and_rolls_back_the_whole_job', 0)
    $required.Add('sqlite_conformance::a_job_that_returns_an_error_rolls_back_every_write_and_the_next_job_runs', 0)
    $required.Add('sqlite_conformance::a_job_that_panics_rolls_back_and_is_reported_as_internal', 0)
    $required.Add('sqlite_conformance::a_transaction_reads_its_own_writes', 0)
    $required.Add('sqlite_conformance::a_read_sees_one_state_while_a_transaction_commits_during_it', 0)
    $required.Add('sqlite_conformance::calls_with_an_interrupted_context_run_nothing', 0)
    $required.Add('memory_conformance::repositories_are_found_by_id_and_by_kind_plus_the_whole_anchor_identity', 0)
    $required.Add('memory_conformance::workspaces_by_identity_lists_live_first_then_latest_retired_within_one_repository_and_incarnation', 0)
    $required.Add('memory_conformance::live_workspaces_at_ignores_case_and_separators_and_skips_retired_records', 0)
    $required.Add('memory_conformance::repositories_page_in_id_order_including_high_bit_ids', 0)
    $required.Add('memory_conformance::live_workspaces_in_pages_one_repositorys_live_workspaces_in_id_order_with_their_nested_lists', 0)
    $required.Add('memory_conformance::live_workspaces_opened_before_is_oldest_first_continues_within_equal_times_and_excludes_the_bound', 0)
    $required.Add('memory_conformance::a_put_replaces_the_record_by_id_including_its_whole_nested_list_in_order', 0)
    $required.Add('memory_conformance::a_page_limit_of_zero_returns_nothing_and_a_larger_limit_is_clamped', 0)
    $required.Add('memory_conformance::prune_takes_at_most_limit_oldest_retirement_first_and_a_short_result_means_none_are_left', 0)
    $required.Add('memory_conformance::prune_deletes_repositories_left_unused_and_keeps_one_with_a_child_or_a_workspace', 0)
    $required.Add('memory_conformance::prune_with_a_limit_above_the_batch_limit_is_refused_and_deletes_nothing', 0)
    $required.Add('memory_conformance::a_transaction_past_the_batch_limit_is_refused_and_rolled_back', 0)
    $required.Add('memory_conformance::a_nested_list_past_the_batch_limit_is_refused_and_nothing_is_written', 0)
    $required.Add('memory_conformance::a_write_breaking_a_reference_is_a_constraint_failure_and_rolls_back_the_whole_job', 0)
    $required.Add('memory_conformance::a_job_that_returns_an_error_rolls_back_every_write_and_the_next_job_runs', 0)
    $required.Add('memory_conformance::a_job_that_panics_rolls_back_and_is_reported_as_internal', 0)
    $required.Add('memory_conformance::a_transaction_reads_its_own_writes', 0)
    $required.Add('memory_conformance::a_read_sees_one_state_while_a_transaction_commits_during_it', 0)
    $required.Add('memory_conformance::calls_with_an_interrupted_context_run_nothing', 0)
    $required.Add('an_open_whose_probe_answer_went_stale_before_its_write_attaches_to_the_current_checkout', 0)
    $required.Add('an_open_whose_checkout_is_replaced_and_registered_while_it_waits_for_the_writer_attaches_to_the_new_one', 0)
    $required.Add('an_open_of_a_checkout_replaced_faster_than_it_can_be_registered_is_busy_after_three_probes', 0)
    $required.Add('an_open_costs_one_probe_one_identity_query_one_snapshot_and_one_transaction', 0)
    $required.Add('registration_writes_queue_under_their_repository_and_maintenance_under_none', 0)
    $required.Add('a_retired_workspace_whose_own_directory_is_back_is_gone_and_reopening_revives_it', 0)
    $required.Add('a_directory_that_changes_repository_replaces_its_old_record_in_both_directions', 0)
    $required.Add('sqlite_conformance::retired_workspaces_before_lists_exactly_what_prune_then_deletes_in_order', 0)
    $required.Add('memory_conformance::retired_workspaces_before_lists_exactly_what_prune_then_deletes_in_order', 0)
    $required.Add('a_maintenance_pass_at_the_largest_settings_stays_within_one_batch_of_writes', 0)
    $required.Add('identity::tests::transient_query_failure_is_an_error_not_a_legacy_identity', 0)
    $required.Add('identity::tests::classifier_accepts_exactly_the_unsupported_codes', 0)
    $required.Add('the_literal_scan_rejects_extension_and_manifest_literals_and_accepts_near_misses', 0)
    $required.Add('a_moved_worktree_keeps_its_id_even_after_its_old_path_was_reused', 0)
    $required.Add('releasing_with_the_wrong_workspace_is_wrong_scope_and_releases_nothing', 0)
    $required.Add('probe_nested_independent_repository_wins_over_the_enclosing_checkout', 0)
    $required.Add('probe_inside_dot_git_directory_resolves_to_the_owning_checkout', 0)

    # The C# worker ships beside the daemon (ADR 0005 §9): published where the debug daemon runs,
    # before the tests and the harness that start it.
    if (-not (Get-Command dotnet -ErrorAction SilentlyContinue)) {
        throw 'The .NET SDK (dotnet) is required to build and test the C# worker.'
    }
    $target = (cargo metadata --format-version 1 --no-deps --locked | ConvertFrom-Json).target_directory
    dotnet publish plugins/csharp/worker/src/Crosscut.CSharp.Worker.csproj -c Release --nologo -o (Join-Path $target 'debug/csharp-worker')
    if ($LASTEXITCODE -ne 0) { throw 'The C# worker does not publish.' }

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

    # Acceptance gates: slow tests that proved a feature when it was built, run on request.
    # Each is ignored in the ordinary run and required by name here.
    if ($Acceptance) {
        $gates = @(
            'freshness_tests::every_search_finds_the_name_written_just_before_it_although_the_watch_delivers_late',
            'structural_tests::the_tree_cache_keeps_within_its_budget_and_an_evicted_tree_means_a_fresh_parse')
        $ran = @{}
        cargo test -p crosscutd --bin crosscutd --locked -- --ignored --exact @gates --format pretty --color never | ForEach-Object {
            Write-Output $_
            if ($_ -cmatch '^test (\S+) \.\.\. ok$') { $ran[$Matches[1]] = $true }
        }
        if ($LASTEXITCODE -ne 0) { throw 'Acceptance gates failed.' }
        foreach ($gate in $gates) {
            if (-not $ran.ContainsKey($gate)) { throw "Acceptance gate '$gate' did not pass." }
        }
    }

    # --- The C# worker (plugins/csharp/worker, ADR 0005): needs the .NET SDK. ---
    # Built as it ships (Release), then its tests over the real LSP wire against the worker
    # process, each required to pass exactly once.
    if (-not (Get-Command dotnet -ErrorAction SilentlyContinue)) {
        throw 'The .NET SDK (dotnet) is required to build and test the C# worker.'
    }
    dotnet build plugins/csharp/worker/CSharpWorker.slnx -c Release --nologo
    if ($LASTEXITCODE -ne 0) { throw 'The C# worker does not build.' }
    $report = Join-Path ([IO.Path]::GetTempPath()) ("crosscut-csharp-worker-" + [Guid]::NewGuid() + ".xml")
    try {
        dotnet exec plugins/csharp/worker/tests/bin/Release/net10.0/Crosscut.CSharp.Worker.Tests.dll -noColor -reporter verbose -result-xml $report
        if ($LASTEXITCODE -ne 0) { throw 'C# worker tests failed.' }
        [xml]$suite = Get-Content -LiteralPath $report -Raw
        $passed = @($suite.SelectNodes("//test[@result='Pass']") | ForEach-Object { $_.GetAttribute('method') })
        foreach ($case in @(
                'Two_sessions_on_one_process_answer_definition_from_their_own_forks',
                'An_added_file_joins_its_project_and_one_under_obj_or_outside_every_project_does_not',
                'A_deleted_file_leaves_its_project_and_its_revert_restores_it',
                'An_editorconfig_edit_creation_or_deletion_changes_that_sessions_diagnostics_only',
                'Diagnostics_apply_a_suppressor_and_the_host_analyzers',
                'Each_coverage_notification_names_its_request_and_precedes_its_response',
                'An_edit_during_a_slow_references_request_neither_waits_for_it_nor_cancels_it',
                'A_generated_location_names_its_generator_and_hint_and_its_text_is_readable',
                'References_include_declarations_as_asked_and_follow_the_sessions_fork',
                'References_name_a_project_using_the_searched_one_as_a_built_file_outside_the_checkout_as_not_searched',
                'A_loaded_projects_analyzer_and_built_file_outside_the_checkout_can_be_rebuilt',
                'An_edited_generator_project_changes_what_its_consumers_generate_in_that_session_only',
                'A_project_or_analyzer_that_fails_to_load_is_a_gap_and_fails_nothing',
                'A_failed_load_sends_crosscut_failed_and_the_worker_exits',
                'Messages_before_the_load_apply_in_order_and_requests_wait_for_it',
                'A_request_is_answered_while_three_slow_requests_are_in_flight',
                'A_change_that_cannot_be_applied_is_a_gap_in_every_later_answer',
                'A_position_past_the_end_of_its_line_is_clamped',
                'Positions_and_ranges_count_utf16_code_units_after_a_non_bmp_character',
                'Warming_covers_every_project_four_at_most_at_once_and_waits_for_requests_in_flight',
                'A_linked_file_is_read_in_the_project_whose_directory_holds_it',
                'Calls_are_direct_and_callees_outside_the_source_are_a_gap')) {
            if (@($passed -ceq $case).Count -ne 1) { throw "Missing passing C# worker case: $case" }
        }
    }
    finally {
        if (Test-Path -LiteralPath $report) { Remove-Item -LiteralPath $report }
    }
    # --- End of the C# worker. ---

    if ($Harness) {
        $report = Join-Path ([IO.Path]::GetTempPath()) ("crosscut-harness-" + [Guid]::NewGuid() + ".xml")
        try {
            bun test tests/fake-model --reporter=junit --reporter-outfile $report
            if ($LASTEXITCODE -ne 0) { throw 'Scripted harness tests failed.' }
            [xml]$suite = Get-Content -LiteralPath $report -Raw
            $passed = @($suite.SelectNodes('//testcase[not(skipped or failure or error)]') | ForEach-Object { $_.GetAttribute('name') })
            foreach ($cli in @('claude', 'codex')) {
                # The fixture-only probe separates a CLI protocol regression from a Crosscut one.
                foreach ($case in @(
                        "$cli CLI returns the stdio MCP receipt to the scripted model",
                        "$cli CLI receives the workspace, a symbol search, a definition and the typed error from the real Crosscut bridge",
                        "$cli CLI's session carries on when its daemon is stopped and replaced between calls",
                        "$cli CLI receives a symbol's candidate and resolved edges and a traced path from the real Crosscut bridge",
                        "$cli CLI registers, searches and asks a definition in two divergent worktrees at once on one connection, and a reviewer of B shares its worker",
                        "$cli CLI registers, searches and asks a definition in a C# and a Go repository on one connection, each answered from its own workspace",
                        "$cli CLI previews and applies a C# and a Go rename through the real Crosscut bridge, and its next search sees each new name")) {
                    if (@($passed -ceq $case).Count -ne 1) { throw "Missing passing harness case: $case" }
                }
            }
            foreach ($case in @(
                    'hook denies a whole read of a long code file with its outline, in its own worktree',
                    'hook says how many definitions a cut outline leaves out',
                    'hook lets through what is not an unchanged code file of a checkout',
                    'hook denies a search for a known symbol with its definitions',
                    'hook lets other searches through',
                    'hook denies a command printing a whole code file, not a part of it',
                    'hook lets every call through when no daemon runs, and starts none',
                    'hook codex reads a shell call as PowerShell and points to no Read tool',
                    'claude CLI''s Read is denied with the outline by the plugin''s hook',
                    'codex CLI''s shell read is denied with the outline by the plugin''s hook')) {
                if (@($passed -ceq $case).Count -ne 1) { throw "Missing passing harness case: $case" }
            }
        }
        finally {
            if (Test-Path -LiteralPath $report) { Remove-Item -LiteralPath $report }
        }

        # The direct TypeScript client: its types, then its tests against the real daemon.
        $report = Join-Path ([IO.Path]::GetTempPath()) ("crosscut-client-" + [Guid]::NewGuid() + ".xml")
        Push-Location clients/typescript
        try {
            bun install --frozen-lockfile
            if ($LASTEXITCODE -ne 0) { throw 'Installing the TypeScript client dependencies failed.' }
            bun run typecheck
            if ($LASTEXITCODE -ne 0) { throw 'The TypeScript client does not type-check.' }
            bun test --reporter=junit --reporter-outfile $report
            if ($LASTEXITCODE -ne 0) { throw 'TypeScript client tests failed.' }
            [xml]$suite = Get-Content -LiteralPath $report -Raw
            $passed = @($suite.SelectNodes('//testcase[not(skipped or failure or error)]') | ForEach-Object { $_.GetAttribute('name') })
            foreach ($case in @(
                    "state directories match the protocol's fixture",
                    "pipe names match the protocol's fixture",
                    "the generated wire types match the protocol's schema",
                    "starts the daemon on demand and serves open, status and release",
                    "concurrent first clients start one daemon and each is served",
                    "a pipe served by another account is refused before anything is sent",
                    "a failure rejects with the typed error the protocol's fixtures define",
                    "an aborted call is cancelled by the daemon while the connection's other calls carry on",
                    "closing fails pending calls and the daemon releases the connection's attachments",
                    "a client checks, measures, starts and stops the daemon of its state directory",
                    "a helper's usage is counted under the daemon while it runs",
                    "starting needs the crosscut executable",
                    "stop waits for the stopped process and not for a successor on the pipe",
                    "requests and results are the protocol's serialized fixtures",
                    "an error with a null id fails every call and closes the connection",
                    "a preamble answer that is not JSON is a plain unavailable error",
                    "a crosscut executable that cannot run is a plain unavailable error",
                    "without a daemon and without crosscut, connecting fails at once",
                    "a refused preamble rejects with the daemon's sentence",
                    "a daemon that closes without answering is tried again",
                    "a user sees each workspace's attachments by connection and client and releases another session's",
                    "a subscriber is told of connections, workspaces and index passes once each is visible",
                    "the daemon reports the configuration its environment set, its memory budget and its log's tail",
                    "maintenance runs on demand and reports a retired workspace awaiting draining",
                    "an application anchors a symbol and a range, and resolves them after the code moves",
                    "a daemon asked by a client of another version to replace itself refuses with its process and exits",
                    "a client asked to replace a daemon of another version waits for it to exit and starts its own",
                    "a client replaces a daemon of another install once its crosscut changes, and leaves its own build's alone")) {
                if (@($passed -ceq $case).Count -ne 1) { throw "Missing passing client case: $case" }
            }
        }
        finally {
            Pop-Location
            if (Test-Path -LiteralPath $report) { Remove-Item -LiteralPath $report }
        }
    }
}
finally {
    Pop-Location
}
