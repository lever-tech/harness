# Stage A cut: behavior gaps

The CLI now uses the daemon spine only. These are retained regression assertions,
not passing replacements. Run an ignored test by its full name with `--ignored`.
No session, view or terminal implementation was changed to satisfy these cases.

The order below prioritizes safety/durability, policy and cancellation before
provider fidelity and terminal presentation. Some rows are missing test orchestration,
not demonstrated runtime defects; those distinctions remain explicit.

| Priority | Group | Retained tests | Gap / next action |
| --- | --- | ---: | --- |
| 1 | G06 | 1 | per-call policy dispatch differs from whole-batch-before-any-effect; port or restore the retained assertions below. |
| 2 | G05 | 5 | live external log/header edits are not reloaded or repaired as old authority did; port or restore the retained assertions below. |
| 3 | G03 | 1 | log-failure injection must target the owning daemon, not the run process; port or restore the retained assertions below. |
| 4 | G19 | 7 | scripted cancellation/detach/busy/preflight scenarios depend on old authority/PTY coupling; port or restore the retained assertions below. |
| 5 | G14 | 4 | cross-process child cancellation and detach scenario needs new attach orchestration; port or restore the retained assertions below. |
| 6 | G08 | 2 | child approval outcome and headless lifetime differ; port or restore the retained assertions below. |
| 7 | G04 | 7 | live owner retains its config, policy and environment across submissions; port or restore the retained assertions below. |
| 8 | G13 | 2 | credential failure occurs after session creation, without old local config hints; port or restore the retained assertions below. |
| 9 | G12 | 2 | 401 refresh/key rejection diagnostics differ; port or restore the retained assertions below. |
| 10 | G20 | 3 | durable provider Diagnostic records and legacy retry/duplicate-call behavior differ; port or restore the retained assertions below. |
| 11 | G01 | 4 | media view/preflight and opaque media replay differ; port or restore the retained assertions below. |
| 12 | G02 | 8 | compaction trigger/tail/failure semantics differ; port or restore the retained assertions below. |
| 13 | G07 | 3 | agent final-answer/wait/stop and running-cap semantics differ; port or restore the retained assertions below. |
| 14 | G09 | 5 | MCP visibility, listing deadlines and partial-output limits differ; port or restore the retained assertions below. |
| 15 | G10 | 4 | Trace records and retry/child provenance are not emitted; port or restore the retained assertions below. |
| 16 | G11 | 1 | completion timing excludes the old preflight ledger span; port or restore the retained assertions below. |
| 17 | G18 | 4 | concurrent terminal input and MCP lifetime need daemon-backed PTY orchestration; port or restore the retained assertions below. |
| 18 | G17 | 4 | terminal approval/cancel/stream scenarios use old screen facts; not mechanical PTY ports; port or restore the retained assertions below. |
| 19 | G15 | 1 | terminal loss exits on the next key rather than retaining a reconnectable old view; port or restore the retained assertions below. |
| 20 | G16 | 7 | terminal row-layout/repaint budget and session-list integration need new PTY assertions; port or restore the retained assertions below. |

## Triage by original process-test file

“Active” counts current enabled tests, not a passing verdict. The original single
scenario test is replaced by nine individually selectable tables; queued-input
used removed status/send commands and was deleted. Its fixtures are local to lh,
leaving the shared engine tables unchanged.

| Original file | Original tests | Deleted tests | Active now | Ignored now |
| --- | ---: | ---: | ---: | ---: |
| agent.rs | 97 | 8 | 45 | 44 |
| attach.rs | 6 | 0 | 6 | 0 |
| control.rs | 10 | 10 | 0 | 0 |
| daemon.rs | 7 | 0 | 8 | 0 |
| faults.rs | 1 | 0 | 0 | 1 |
| local.rs | 1 | 1 | 0 | 0 |
| phone.rs | 4 | 4 | 0 | 0 |
| scenario.rs | 2 | 1 driver / 1 table | 6 | 4 |
| scripted.rs | 5 | 0 | 0 | 5 |
| setup.rs | 6 | 0 | 4 | 2 |
| shared.rs | 11 | 1 | 1 | 9 |
| spine.rs | 1 | 0 | 1 | 0 |
| tui.rs | 25 | 13 | 2 | 10 |

Control/local/phone commands and unsupported terminal editor, rewind, settings,
completion and mouse cases were removed, not silently skipped. Agent deletions
exercise removed path/name/model/effort/config-apply CLI surfaces. All remaining
old process fixtures use a per-root test-owned daemon, new/returned session IDs,
and canonical `sessions/ID/log.jsonl` records. Explicit daemon/attach cases keep
their own ownership. The adapter changes addresses/envelopes and advances the test clock by durable retry deadlines; it does not synthesize records.

## Evidence and uncertainty

- The cancelled unread-stdout regression exposed a CLI bug: continuous events
  starved signal handling; a cancelled write detached without stopping work.
  `cli/run.rs` now stops/withdraws before following completion without writing
  to cancelled stdout. The regression checks exit 130, one provider request,
  provider closure and one durable cancelled turn.
- G04 cases include provider reconfiguration and profile overrides on resume;
  the current run grammar deliberately restricts profile/auto to creation.
- G19 retains the old busy-refusal assertion: the daemon now queues a second
  prompt. This is not mechanically equivalent cancellation orchestration.
- G20 includes the seeded provider fault test. The current spine has no durable
  Diagnostic record; duplicate calls can retry where the old table stopped.
  Retry/credential equivalence is not claimed.
- G14–G18 mostly need new attach PTY orchestration, not changed expected screens.
  Their old assertions remain untouched rather than inventing a passing UI.

## Checks and ownership

- Unscaled pre-gate measurements: binary 5.77 s (72 passed, one startup-race
  failure, 74 ignored); bin 8 passed in <0.01 s; spawn 18 passed, one mechanical
  invocation failure in 1.31 s. These are development measurements, not the gate.
- The startup failure was reproduced without racing retries: stop the owned
  daemon, connect/close a probe, resume it, then query an existing connection.
  macOS rejects SO_SNDTIMEO on that accepted, disconnected socket with EINVAL
  (`crates/daemon/src/socket.rs:174`). That peer-local failure used to terminate
  the daemon. It now rejects only that peer; bad-identity peers are also rejected
  without ending the listener. Both the deterministic regression and original
  simultaneous-start test pass.
- The inherited-descriptor spawn fixture intentionally still autostarts through
  the bootstrap/exec boundary; prestarting an owner would evade that boundary.
  It uses an explicit state directory and `--session new`, reaps its own owner
  by the verified socket, and verifies both stdout and stderr content-addressed
  objects rather than the removed merged artifact filename.
- Only the lh binary-test window changes (13 to 8 seconds); other crates' and
  bin/spawn windows stay unchanged. The final scaled gate is reported separately.

## Retained cases by group

### G06: per-call policy dispatch differs from whole-batch-before-any-effect

- `agent/mcp.rs::policy_decides_the_whole_batch_before_any_effect`

### G05: live external log/header edits are not reloaded or repaired as old authority did

- `agent/shell.rs::invalid_saved_shells_refuse_without_changing_session_bytes`
- `agent/history.rs::damaged_history_is_never_repaired_or_executed`
- `agent/history.rs::opaque_replay_must_agree_with_normalized_history_before_appending`
- `agent/history.rs::duplicate_call_ids_and_artifact_collisions_never_repeat_or_overwrite`
- `agent/reasoning.rs::interrupted_calls_are_closed_and_the_session_continues`

### G03: log-failure injection must target the owning daemon, not the run process

- `agent/compaction.rs::a_late_summary_log_failure_stops_without_repeating_effects`

### G19: scripted cancellation/detach/busy/preflight scenarios depend on old authority/PTY coupling

- `scripted.rs::a_scripted_run_from_another_directory_runs_its_commands_there`
- `scripted.rs::a_terminal_cancels_the_actual_scripted_root_and_busy_scripts_never_queue_or_rename`
- `scripted.rs::scripted_interrupt_and_terminate_cancel_the_accepted_root_not_just_its_view`
- `scripted.rs::scripted_stdout_loss_or_hangup_detaches_while_accepted_work_finishes_without_views`
- `scripted.rs::definite_scripted_preflight_failure_releases_its_own_input_and_runtime_then_can_retry`
- `scenario.rs::cancel_mid_stream`
- `agent/cancellation.rs::observed_cancellation_stops_batch_and_records_remaining_calls`

### G14: cross-process child cancellation and detach scenario needs new attach orchestration

- `agent/children.rs::a_hangup_detaches_until_a_terminal_cancels_and_an_interrupt_stops_the_tree`
- `shared/part1.rs::a_running_delegated_child_shares_approval_with_its_parent_and_another_cli`
- `shared/part2.rs::direct_multiline_child_input_is_delivered_once_before_the_parent_wait_finishes`
- `shared/part2.rs::parent_cancellation_stops_linked_but_not_later_independent_child_work`

### G08: child approval outcome and headless lifetime differ

- `agent/children.rs::a_run_exits_4_when_a_child_needs_an_approval`
- `agent/children.rs::a_run_that_needs_an_approval_lets_its_children_finish`

### G04: live owner retains its config, policy and environment across submissions

- `agent/shell.rs::a_bare_saved_shell_program_is_looked_up_on_path_each_turn`
- `agent/children.rs::new_children_inherit_the_parent_shell_and_existing_children_keep_their_own`
- `agent/streams.rs::persisted_thought_only_chat_work_continues_with_a_native_tool_loop`
- `agent/calls.rs::a_program_rule_decides_each_call_and_its_reason_reaches_the_model`
- `agent/history.rs::closed_stops_continue_with_fresh_policy_and_credentials_not_old_authority`
- `agent/history.rs::a_run_never_guesses_a_profile_for_a_session`
- `agent/reasoning.rs::signed_thinking_goes_back_only_while_what_came_before_is_unchanged`

### G13: credential failure occurs after session creation, without old local config hints

- `setup.rs::only_the_login_key_command_asks_for_a_new_login`
- `agent/timing.rs::a_run_without_config_uses_the_default_one_or_says_how_to_make_it`

### G12: 401 refresh/key rejection diagnostics differ

- `scenario.rs::credential_renewal`
- `setup.rs::the_same_key_after_a_401_fails_at_once`

### G20: durable provider Diagnostic records and legacy retry/duplicate-call behavior differ

- `faults.rs::random_provider_faults_end_as_the_retry_rules_say`
- `scenario.rs::error_after_decode_keeps_usage`
- `scenario.rs::retry_then_success`

### G01: media view/preflight and opaque media replay differ

- `agent/wires.rs::a_view_call_sends_its_file_and_a_later_turn_needs_it_unchanged`
- `agent/wires.rs::persisted_chat_calls_and_viewed_media_project_only_on_the_native_request`
- `agent/wires.rs::explicit_profile_media_preflight_refuses_before_any_log_write_or_request`
- `agent/wires.rs::a_view_call_without_a_file_says_why`

### G02: compaction trigger/tail/failure semantics differ

- `agent/children.rs::automatic_compaction_keeps_a_live_child_outside_the_summary`
- `agent/reasoning.rs::a_compacted_summary_does_not_send_its_thinking_back`
- `agent/compaction.rs::a_threshold_compaction_extends_the_cached_request_and_keeps_only_the_summary`
- `agent/compaction.rs::a_failed_compaction_changes_nothing_and_pauses_the_turn`
- `agent/compaction.rs::an_unusable_summary_preserves_history_and_pauses_automatic_work`
- `agent/compaction.rs::a_compaction_never_executes_a_summary_tool_call`
- `agent/compaction.rs::a_failed_automatic_compaction_is_not_retried_in_the_same_turn`
- `agent/compaction.rs::a_chat_only_turn_compacts_at_the_next_prompt_without_losing_it`

### G07: agent final-answer/wait/stop and running-cap semantics differ

- `agent/children.rs::a_wait_returns_when_one_child_is_done_and_leaves_the_rest_running`
- `agent/children.rs::a_final_answer_while_children_run_becomes_a_recorded_wait`
- `agent/children.rs::a_running_child_shows_status_stops_and_counts_toward_the_cap`

### G09: MCP visibility, listing deadlines and partial-output limits differ

- Rebase onto `ec9f7c6` exposes catalog reuse when describing a tool:
  `workers/mcp.rs` uses `tools(false)`, and host `mcp/rpc.rs` reuses that catalog.
  The retained list-changed test expects a second listing, so remains ignored
  rather than changing its assertion (actual exit 0 description, expected exit 1).
- `agent/mcp.rs::a_tool_the_server_stopped_naming_is_reported_as_gone`

- `agent/mcp.rs::mcp_lists_and_describes_freely_and_every_call_asks`
- `agent/mcp.rs::mcp_shows_only_the_profiles_tools_and_runs_what_the_server_allows`
- `agent/mcp.rs::an_answer_past_the_limit_is_saved_short_and_says_the_server_survives`
- `agent/mcp.rs::a_call_without_a_timeout_runs_for_the_servers_deadline`

### G10: Trace records and retry/child provenance are not emitted

- `agent/tracing.rs::tracing_is_local_and_leaves_every_wire_request_unchanged`
- `agent/tracing.rs::tracing_can_toggle_on_resume_and_records_only_rates_for_the_logged_model`
- `agent/tracing.rs::tracing_groups_retries_and_marks_compaction_requests`
- `agent/tracing.rs::child_tracing_is_independent_and_correlates_the_dispatch`

### G11: completion timing excludes the old preflight ledger span

- `agent/tracing.rs::completion_ledger_includes_preflight_and_always_records_the_wall_end`

### G18: concurrent terminal input and MCP lifetime need daemon-backed PTY orchestration

- `shared/part1.rs::another_view_queues_input_and_accepted_work_finishes_with_no_views`
- `shared/part1.rs::another_view_explicitly_cancels_the_same_provider_request`
- `shared/part1.rs::an_idle_turn_uses_the_submitting_views_path_marker_and_environment`
- `shared/part2.rs::linked_child_keeps_one_actual_mcp_process_across_turns_and_views_then_reaps_it`

### G17: terminal approval/cancel/stream scenarios use old screen facts; not mechanical PTY ports

- `tui/part2.rs::approval_is_explicit_once_only_and_deny_continues_without_changing_config`
- `tui/part2.rs::explicit_cancel_closes_approval_batch_but_view_loss_requires_reattach_and_cancel`
- `tui/part2.rs::reply_text_arrives_while_the_turn_runs_not_after_it`
- `tui/part2.rs::failures_before_the_screen_is_taken_leave_the_terminal_alone`

### G15: terminal loss exits on the next key rather than retaining a reconnectable old view

- `tui/part2.rs::a_lost_runtime_keeps_the_draft_and_a_new_one_follows`

### G16: terminal row-layout/repaint budget and session-list integration need new PTY assertions

- `tui/part2.rs::no_color_leaves_every_row_in_the_terminal_colors`
- `tui/part2.rs::the_banner_the_title_and_the_badge_show_the_session`
- `tui/part2.rs::synchronized_frames_batch_keys_and_keep_terminal_modes_balanced`
- `tui/part2.rs::a_complete_spinner_tick_writes_at_most_three_cell_rows`
- `tui/part2.rs::paging_up_shows_older_rows_and_keeps_the_input_live`
- `shared/part1.rs::switching_sessions_keeps_both_turns_running_and_other_views_selected`
- `shared/part1.rs::a_running_session_is_marked_in_the_session_list`
