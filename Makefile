# chan public build surface.
#
# Keep this file as the command contract. Platform and package details belong
# in subdirectories such as desktop/, packaging/linux/, and packaging/freebsd/.

.DEFAULT_GOAL := help

PREFIX ?= $(if $(XDG_BIN_HOME),$(XDG_BIN_HOME:/bin=),$(HOME)/.local)
CARGO ?= cargo
NIX ?= nix
NIX_FLAKE ?= .
NPM ?= npm
PYTHON ?= python3
# The AUR recipes populate web/node_modules with `npm ci` in prepare() and then
# build offline, so WEB_SKIP_INSTALL=1 drops the install step from `web` and
# `web-launcher`. Every other consumer keeps the default install command.
WEB_SKIP_INSTALL ?= 0
NPM_INSTALL = $(if $(filter 1,$(WEB_SKIP_INSTALL)),true,$(NPM) install)
# Internal orchestration knob for compound targets that have just completed
# `make web` or `make web-check`. Standalone entry points leave this at 0.
WEB_ALREADY_BUILT ?= 0
WEB_PREREQ = $(if $(filter 1,$(WEB_ALREADY_BUILT)),,web)
# Internal orchestration knobs for compound targets (`pre-push`) that have just
# completed `make web-deps` or `make gateway-spa`. Standalone entry points leave
# these at 0 so each target still prepares its own inputs.
WEB_DEPS_READY ?= 0
WEB_DEPS_PREREQ = $(if $(filter 1,$(WEB_DEPS_READY)),,web-deps)
GATEWAY_SPA_ALREADY_BUILT ?= 0
GATEWAY_SPA_PREREQ = $(if $(filter 1,$(GATEWAY_SPA_ALREADY_BUILT)),,gateway-spa)
# Only pull web-deps into gateway-spa on Linux so unsupported hosts hit
# $(LINUX_ONLY) immediately with zero npm side effects.
GATEWAY_SPA_WEB_DEPS_PREREQ = $(if $(filter Linux,$(UNAME_S)),$(WEB_DEPS_PREREQ),)
AUR_ROOTFS ?= archlinux
AUR_REV ?= HEAD
WINDOWS_CROSS_ROOTFS ?= ubuntu
NIX_PACKAGE ?= all
NIX_SDME_ROOTFS ?= ubuntu
# The harvested cargoHash that nix-hash-pin writes into both Nix derivations.
CARGO_HASH ?=
LINUX_TARGET ?= x86_64-unknown-linux-gnu
FREEBSD_TARGET ?= x86_64-unknown-freebsd
FREEBSD_SYSROOT ?=
FREEBSD_CARGO_FLAGS ?=
FREEBSD_ARM64_TOOLCHAIN ?= nightly-2026-08-23
DEB_TARGET ?= $(LINUX_TARGET)
RPM_TARGET ?= $(LINUX_TARGET)
ARCHPKG_TARGET ?= $(LINUX_TARGET)
CHAN_TARGET ?=
# Crates whose test targets the native Windows arm compiles.
CHAN_WINDOWS_TEST_CRATES := chan-workspace chan-server chan-library chan-shell chan-winpipe chan-desktop
CHAN_SERVER_WINDOWS_TESTS := \
	tenant_builder_tests::tenant_builders_preserve_routes_and_state \
	routes::terminal::pty_tests::session_pty_native_windows_frame_reports_the_host_build \
	routes::terminal::pty_tests::session_pty_serializes_conpty_and_numeric_windows_build \
	routes::terminal::pty_tests::session_pty_omits_both_fields_for_other_ptys \
	routes::terminal::pty_tests::session_pty_keeps_conpty_when_windows_build_is_unknown \
	routes::terminal::pty_tests::session_pty_metadata_survives_restart_and_reattach \
	routes::terminal::pty_tests::session_pty_omits_windows_host_metadata_for_tmux_panes \
	routes::terminal::pty_tests::session_pty_parses_the_observed_windows_build \
	routes::terminal::pty_tests::session_pty_does_not_invent_a_build_for_invalid_or_missing_values \
	handoff::tests::foreground_permission_is_only_for_window_requests \
	handoff::tests::foreground_grant_precedes_send_even_when_refused \
	handoff::tests::the_windows_request_grants_only_after_authentication_and_before_exchange \
	handoff::tests::well_known_path_is_named_pipe_on_windows \
	handoff::tests::windows_claim_filenames_follow_endpoint_identity \
	handoff::tests::listener_round_trip_upgrade_checked_pipe \
	handoff::tests::listener_round_trip_activated_pipe \
	handoff::tests::unserved_pipe_is_no_desktop \
	handoff::tests::a_request_sent_during_the_boot_is_never_served_late \
	handoff::tests::a_probe_during_the_boot_turns_no_client_away \
	handoff::tests::a_listener_whose_rearm_fails_keeps_the_claim \
	handoff::tests::a_claim_without_its_listener_reads_as_booting \
	handoff::tests::a_pipe_owned_by_another_account_is_never_written_to \
	handoff::tests::the_claim_and_the_endpoint_grant_this_account_alone \
	handoff::tests::an_endpoint_pipe_without_a_claim_pipe_holds_no_claim \
	handoff::tests::a_claim_pipe_this_account_cannot_open_is_no_holder \
	handoff::tests::a_busy_claim_pipe_cannot_hold_the_file_claim \
	handoff::tests::a_claim_pipe_alone_is_only_a_boot_marker \
	handoff::tests::a_claim_retries_the_boot_marker_until_its_holder_releases \
	handoff::tests::a_claim_directory_with_inherited_grants_is_unavailable \
	handoff::tests::a_claim_lock_with_an_extra_grant_is_unavailable \
	handoff::tests::a_claim_lock_that_is_a_directory_is_unavailable \
	handoff::tests::a_claim_lock_that_is_a_symlink_is_unavailable \
	handoff::tests::a_claim_directory_that_is_a_junction_is_unavailable \
	devserver_handoff::tests::instance_socket_names_are_stable_short_and_scoped \
	devserver_handoff::tests::listener_round_trip_registered_pipe \
	atomic_file::tests::write_replaces_a_file_open_by_another_handle \
	atomic_file::tests::write_onto_a_directory_preserves_its_entries_and_cleans_up \
	mcp_bridge::hosted_tests::bridge_serves_no_session_until_ready \
	mcp_bridge::hosted_tests::tenant_bridge_waits_for_the_recovery_load \
	mcp_bridge::hosted_tests::hosted_bridge_reads_the_live_head \
	mcp_bridge::hosted_tests::hosted_inside_character_offsets_answer_as_standalone \
	path_gate::doc_sessions::tests::vouched_bytes::a_write_in_the_same_tick_is_not_replaced_by_a_session_built_from_the_file \
	path_gate::doc_sessions::tests::vouched_bytes::a_write_in_the_same_tick_is_not_replaced_by_a_session_loaded_over_its_baseline \
	path_gate::doc_sessions::tests::vouched_bytes::a_crlf_files_write_in_the_same_tick_is_replaced_by_the_time_alone \
	path_gate::doc_sessions::tests::vouched_bytes::the_first_flush_over_an_untouched_file_writes \
	path_gate::doc_sessions::tests::vouched_bytes::an_emptying_in_the_same_tick_is_written_over_within_a_bounded_number_of_passes \
	path_gate::doc_sessions::tests::vouched_bytes::a_change_of_line_ends_in_the_same_tick_is_written_over_at_the_next_flush \
	path_gate::doc_sessions::tests::vouched_bytes::a_read_of_the_untouched_file_keeps_the_vouch \
	path_gate::http::files::text_safety_tests::a_moved_source_keeps_its_identity_across_its_rename \
	pty_shim::tests::dsr_fallback_tracker_handles_grace_frontend_cancel_stale_reply_and_split_reads \
	pty_shim::tests::neutral_shim_cwd_resolves_to_system_root \
	pty_shim::tests::windows_locator_enumeration_conpty_dsr_and_blocked_write_supersede \
	pty_shim::tests::windows_accept_loop_recovers_after_failed_connect \
	pty_shim::tests::windows_non_inheritable_listener_is_not_held_by_spawned_child \
	pty_shim::tests::windows_clean_terminal_frame_waits_for_delayed_reader_before_close \
	pty_shim::tests::bidirectional_flood_output_and_rapid_input_never_corrupts_frames \
	pty_shim::tests::echoing_large_paste_and_detach_disconnect_never_deadlock_or_false_ack \
	devserver::sidecar::tests::live_sidecar_shim_pids_reports_live_manifest_shims_and_skips_dead_or_foreign \
	devserver::sidecar::tests::scan_live_sidecar_shims_reports_incomplete_on_delayed_manifest_free_endpoint \
	devserver::sidecar::tests::owner_lock_refuses_second_holder_and_corrupt_or_overflow_state_fails_closed \
	devserver::sidecar::tests::stop_sweep_refuses_when_owner_epoch_advanced

# The chan-workspace tests that drive native rename races, file identity
# and the judged replace, a promotion's rollback, model cache publication
# and recovery, the open-reader replacement and published attributes,
# model download TLS and proxy handling, and the sidecar store's durable
# operations (creation, append, removal, the verified copy and its names,
# a record's publication and the wipe guard), and the change time a look
# and a chunked read query.
CHAN_WORKSPACE_WINDOWS_TESTS := \
	no_replace::tests::the_native_arm_refuses_an_existing_file_or_empty_directory \
	no_replace::tests::the_native_arm_keeps_a_file_that_lands_at_the_destination_first \
	no_replace::tests::a_published_stage_takes_a_free_name_and_a_refused_stage_stays_whole \
	no_replace::tests::a_file_moved_aside_comes_back_by_publish_inode_and_never_onto_a_taken_name \
	file_identity::tests::a_file_is_itself_until_it_is_written_replaced_or_relinked \
	file_identity::tests::a_strict_judgment_refuses_a_rewrite_in_place_with_its_time_put_back \
	rooted_fs::create_and_judged_tests::a_judged_replace_of_the_judged_file_lands \
	rooted_fs::create_and_judged_tests::a_judged_replace_keeps_a_file_swapped_in_while_its_body_streams \
	drafts::tests::a_merge_rollback_keeps_a_file_another_writer_added_inside_a_placed_directory \
	drafts::tests::a_merge_rollback_keeps_a_placed_file_appended_to_and_withdraws_its_untouched_siblings \
	drafts::tests::a_merge_rollback_keeps_a_file_that_replaced_a_placed_file \
	drafts::tests::a_merge_rollback_removes_a_placed_directory_nobody_touched \
	drafts::tests::a_merge_that_succeeds_leaves_no_stage_beside_its_target_and_retires_the_draft \
	drafts::tests::a_merge_refused_midway_leaves_no_stage_beside_its_target_and_keeps_the_draft \
	drafts::tests::a_new_directory_promotion_that_fails_at_its_publication_leaves_no_stage_and_keeps_the_draft \
	workspace::recovered_original_tests::a_staged_original_publishes_whole_at_a_free_name_by_the_native_rename \
	mini_workspace::tests::move_plain_refuses_a_file_created_inside_the_race_window \
	mini_workspace::tests::move_plain_refuses_an_empty_directory_created_inside_the_race_window \
	mini_workspace::tests::copy_plain_refuses_a_file_created_inside_the_race_window \
	mini_workspace::tests::cross_device_move_refuses_a_file_created_inside_the_race_window \
	index::embeddings::tests::empty_weights_are_classified_before_mapping \
	index::embeddings::download::tests::partial_file_supports_resume_and_restart_writes \
	index::embeddings::download::tests::a_download_fetches_its_pinned_commit_and_publishes_it \
	index::embeddings::download::tests::publishing_a_file_removes_the_part_an_earlier_layout_left_for_it \
	index::embeddings::download::tests::partial_download_resumes_and_publishes_exact_bytes \
	index::embeddings::download::tests::bytes_that_miss_their_pin_are_not_published \
	index::embeddings::download::tests::a_completed_part_that_hashes_wrong_is_fetched_again_in_the_same_call \
	index::embeddings::download::tests::a_resume_whose_kept_prefix_is_wrong_restarts_once_from_zero \
	index::embeddings::download::tests::a_fresh_download_that_hashes_wrong_after_a_restart_fails \
	index::embeddings::download::tests::a_whole_file_answer_to_a_resume_that_hashes_wrong_is_not_fetched_again \
	index::embeddings::download::tests::a_whole_file_answer_to_a_resume_restarts_from_it \
	index::embeddings::download::tests::a_foreign_resume_range_empties_the_part_for_the_next_attempt \
	index::embeddings::download::tests::a_waiting_download_reuses_the_winners_file \
	index::embeddings::download::tests::a_stalled_server_ends_the_download_at_the_read_timeout \
	index::embeddings::download::tests::the_tests_client_ignores_the_environments_proxy \
	index::embeddings::download::tests::an_unusable_proxy_is_not_blamed_for_a_failure_without_a_request \
	index::embeddings::download::tests::a_cached_model_opens_and_embeds_with_its_existing_files \
	index::embeddings::download::tests::a_download_uses_the_supplied_tls_configuration \
	index::embeddings::download::tests::a_pinned_file_is_read_without_a_request \
	index::embeddings::download::tests::an_incomplete_snapshot_at_another_commit_is_not_mixed_with_the_pinned_one \
	index::embeddings::download::tests::a_complete_snapshot_at_another_commit_supplies_every_file_over_a_partial_pinned_one \
	index::embeddings::download::tests::a_pinned_snapshot_without_its_ref_counts_as_downloaded_and_gets_its_ref \
	index::embeddings::download::tests::a_model_that_pins_no_weights_is_never_downloaded \
	index::embeddings::download::tests::a_model_opens_from_one_snapshot_when_the_cache_changes_between_its_files \
	index::embeddings::download::tests::cache_reference_cannot_escape_the_snapshot_directory \
	index::embeddings::download::tests::an_unpinned_model_or_file_is_refused_before_any_request_or_write \
	index::embeddings::download::tests::a_model_that_publishes_no_weights_is_refused_before_any_request \
	index::embeddings::download::tests::completed_part_publishes_without_an_invalid_end_range_request \
	index::embeddings::download::tests::oversized_part_restarts_and_publishes_exact_bytes \
	index::embeddings::download::tests::a_short_transfer_stays_partial_and_resumes_on_the_next_attempt \
	index::embeddings::download::tests::excess_after_written_chunks_empties_the_part_for_the_next_attempt \
	index::embeddings::download::tests::embedder_transport_failure_preserves_another_downloaders_cache \
	index::embeddings::download::tests::embedder_interrupted_payload_keeps_the_resumable_part \
	index::embeddings::download::tests::each_resume_guard_refuses_on_its_own \
	index::embeddings::download::tests::embedder_retries_a_corrupt_cached_file \
	index::embeddings::download::tests::embedder_retries_a_cached_model_that_only_fails_its_probe \
	index::embeddings::download::tests::embedder_refuses_a_retry_model_that_only_fails_its_probe \
	index::embeddings::download::tests::a_failed_probe_with_every_file_as_pinned_keeps_the_cache \
	index::embeddings::download::publication_tests::reference_replacement_preserves_open_readers \
	index::embeddings::download::publication_tests::reference_publication_failure_preserves_destination_and_cleans_temporary \
	index::embeddings::download::publication_tests::published_reference_has_regular_file_attributes \
	index::embeddings::download::publication_tests::file_publication_failure_preserves_the_current_reference \
	index::embeddings::download::tls_tests::trusted_tls_configuration_downloads_the_redirected_payload \
	index::embeddings::download::tls_tests::untrusted_payload_certificate_preserves_the_transport_error \
	index::embeddings::download::tls_tests::same_host_relative_redirects_keep_bearer \
	index::embeddings::download::tls_tests::cross_host_redirects_strip_bearer \
	index::embeddings::download::tls_tests::https_payload_redirect_refuses_http_before_connecting \
	index::embeddings::download::tls_tests::http_proxy_environment_routes_the_download \
	index::embeddings::download::tls_tests::unusable_proxy_takes_precedence_over_certificate_error \
	fs_ops::tests::atomic_write_replaces_a_file_open_by_another_handle \
	fs_ops::tests::atomic_write_failure_leaves_no_temporaries \
	workspace::tests::write_bytes_replaces_a_file_open_by_another_handle \
	sidecar_store::tests::a_strict_read_answers_absent_bytes_or_over_the_bound \
	sidecar_store::tests::a_first_creation_syncs_each_directory_it_made_then_the_file_then_its_directory \
	sidecar_store::tests::a_creation_under_anchored_directories_syncs_only_its_files_directory \
	sidecar_store::tests::a_creation_that_fails_before_its_create_is_not_done_and_leaves_nothing \
	sidecar_store::tests::a_creation_that_fails_after_its_create_is_unknown \
	sidecar_store::tests::an_append_is_not_done_before_its_write_and_unknown_after_it \
	sidecar_store::tests::an_append_after_an_unknown_one_writes_nothing \
	sidecar_store::tests::the_handle_counts_every_byte_it_wrote \
	sidecar_store::tests::removing_an_absent_name_syncs_its_directory_and_is_done \
	sidecar_store::tests::a_removal_under_an_absent_parent_syncs_the_deepest_directory_that_exists \
	sidecar_store::tests::a_removal_is_not_done_when_its_unlink_fails_and_unknown_when_its_sync_does \
	sidecar_store::tests::a_copy_aside_anchors_its_directories_then_creates_syncs_and_reads_back \
	sidecar_store::tests::a_copy_of_a_record_written_during_it_is_not_done \
	sidecar_store::tests::a_copy_skips_a_found_file_of_its_bytes_and_answers_its_own \
	sidecar_store::tests::a_copy_that_fails_after_its_create_removes_the_file_it_made \
	sidecar_store::tests::a_copy_aside_answers_only_a_copy_this_store_made_that_is_still_there \
	sidecar_store::tests::a_first_record_publication_anchors_every_directory_before_its_temporary_exists \
	sidecar_store::tests::a_record_publication_that_fails_before_its_rename_is_not_done_and_keeps_the_old_record \
	sidecar_store::tests::the_guard_holds_back_a_damaged_journal_alone_and_names_it_once \
	sidecar_store::tests::a_directory_left_at_a_journals_name_holds_nothing_back \
	sidecar_store::tests::records_named_with_the_writers_prefix_are_listed_and_hold_a_wipe_back \
	fs_ops::atomic_write_temp::tests::made_names_have_the_writers_shape_and_no_record_name_does \
	workspace::reported_create_tests::a_reported_create_refused_as_taken_published_nothing \
	workspace::look_tests::a_look_at_a_missing_file_or_folder_is_absent \
	workspace::look_tests::a_look_at_a_file_reads_it_whole \
	workspace::look_tests::a_look_whose_file_is_written_between_its_stats_is_no_look \
	workspace::look_tests::a_look_whose_file_is_rewritten_with_its_time_put_back_is_no_look \
	workspace::look_tests::a_file_written_once_the_clock_wait_returns_is_stamped_later_than_its_target \
	workspace::look_tests::a_look_reads_a_text_over_the_transfer_ceiling \
	sidecar_store::tests::a_name_too_long_for_the_file_system_holds_no_file \
	sidecar_store::tests::a_copy_whose_numbered_leaf_is_too_long_takes_the_numbered_kind_directory \
	sidecar_store::tests::a_copy_whose_numbered_leaf_fits_takes_it \
	sidecar_store::tests::a_copys_numbered_kind_directory_already_taken_goes_on_to_the_next_number \
	sidecar_store::tests::copies_in_a_numbered_kind_directory_hold_a_wipe_back_and_name_their_document_once \
	sidecar_store::tests::a_numbered_kind_directory_is_read_only_as_a_copy_spells_it \
	rooted_fs::change_time_query_tests::a_look_whose_change_time_query_fails_cannot_be_read \
	rooted_fs::change_time_query_tests::a_look_whose_change_time_moved_between_queries_that_succeed_is_no_look \
	rooted_fs::change_time_query_tests::a_chunked_read_whose_change_time_query_fails_fails \
	rooted_fs::change_time_query_tests::a_chunked_read_whose_change_time_moved_between_queries_that_succeed_fails \
	home_writer_guard::tests::shared_locks_coexist_and_exclusive_ownership_blocks \
	home_writer_guard::tests::lock_does_not_survive_exec \
	home_writer_guard::tests::marker_is_bounded_strict_and_never_rewritten \
	home_writer_guard::tests::special_files_are_refused_at_both_names \
	daemon_lock::tests::spawn_without_inheriting_stdio_does_not_leak_caller_pipe_and_restores_flags \
	daemon_lock::tests::process_exit_confirmed_distinguishes_live_exited_and_reused \
	daemon_lock::tests::spawn_detached_piped_stdio_only_blocks_inheritable_non_stdio_handle

# Linux chan-desktop build (AppImage/.deb) runs inside an sdme container so a
# macOS workstation can produce Linux bundles. DISTRO selects the rootfs +
# .sdme template; SDME is how sdme is reached, which differs per workstation:
# a lima VM on macOS, sdme itself on a Linux host. See
# packaging/sdme/build-chan-desktop.sh.
DISTRO ?= ubuntu
UNAME_S := $(shell uname -s)
SDME ?= $(if $(filter Darwin,$(UNAME_S)),limactl shell default sudo sdme,sudo sdme)

# chan-gateway and the Nix packaging build are Linux-only. The gateway is
# built and tested inside an sdme container, and the Nix driver calls GNU
# coreutils under a PATH that deliberately excludes a Homebrew prefix, so
# neither means anything on a macOS or Windows host. Their targets refuse
# there rather than half-run and report a failure that says nothing about
# the tree: `realpath: illegal option -- m` and a wall of timed-out
# devserver-proxy control tests read like a broken branch, and cost a
# reviewer real time before they read like the wrong host.
LINUX_ONLY = @if [ "$(UNAME_S)" != "Linux" ]; then \
		echo "error: $@ is Linux-only; this host is $(UNAME_S)." >&2; \
		echo "  chan-gateway and the Nix build run on Linux, in an sdme container." >&2; \
		echo "  On this host run 'make ci-macos' (macOS) or 'make ci-windows' (Windows)." >&2; \
		exit 1; \
	fi
WINDOWS_CROSS_TARGET_DIR ?= $(REPO_ROOT)/target/windows-cross-check
NIX_SDME_OUT ?= /var/tmp/chan-nix-sdme-check

# make copr-check knobs: the container command for the SRPM stage, the matrix
# slice, the sdme rootfs names (imported names vary per host), and whether a
# finished container survives for diagnosis. The 0/1 knobs reject any other
# value. copr-check itself is Linux-only; it needs a writable host bind to get
# the guest's results back, which the macOS lima path cannot provide.
DOCKER ?= docker
COPR_RELEASE ?= all
COPR_EL9_ROOTFS ?= centos-stream-9
COPR_EL10_ROOTFS ?= centos-stream-10
KEEP_CONTAINER ?= 0
REUSE_SRPM ?= 0

BIN := target/release/chan
WEB_BUILD_STAMP := web/.chan-build-stamp
LAUNCHER_BUILD_STAMP := web-launcher/.chan-build-stamp
REPO_ROOT := $(abspath .)

# Gateway release crate set. Single source for the pre-push gateway
# build (gateway-build) and the release.yml deb-packaging matrix, which
# both read it instead of repeating the names, so a crate rename breaks
# the local gate rather than only the published release.
GATEWAY_RELEASE_CRATES := profile identity devserver-proxy devserver-control admin wireguard-agent

.PHONY: help
help: ## Show this help.
	@printf "chan build and release targets\n\n"
	@awk 'BEGIN {FS = ":.*##"} /^[a-zA-Z0-9_.-]+:.*##/ {printf "  %-28s %s\n", $$1, $$2}' $(MAKEFILE_LIST)

.PHONY: chan
chan: $(WEB_PREREQ) ## Build the release CLI binary.
	@if [ -n "$(CHAN_TARGET)" ]; then \
		$(CARGO) build --release --target "$(CHAN_TARGET)" -p chan; \
	else \
		$(CARGO) build --release -p chan; \
	fi

.PHONY: chan-desktop
chan-desktop: ## Build the desktop app through desktop/Makefile.
	$(MAKE) -C desktop build

.PHONY: desktop-dev
desktop-dev: ## Launch the desktop app in dev mode.
	$(MAKE) -C desktop dev

# ---------------------------------------------------------------------------
# iOS app (mobile/ios, crate chan-ios). Mirrors desktop/Makefile's
# dev/build/check/test/lint/fmt/clean over the iOS crate, plus simulator
# and physical-device install targets.
# ---------------------------------------------------------------------------

IOS_DIR := mobile/ios
# Simulator name or UDID for ios-install-sim.
IOS_SIM ?= iPhone 17
# Physical device id for ios-install-device (`xcrun devicectl list devices`).
IOS_DEVICE ?=
IOS_TAURI_CLI_BIN := $(REPO_ROOT)/.build-tools/tauri-cli/bin/cargo-tauri
IOS_TAURI_CLI_EXE = $(firstword $(wildcard $(IOS_TAURI_CLI_BIN) $(IOS_TAURI_CLI_BIN).exe))
# Cargo respects PATH ordering for subcommands only when its home bin is
# already present. Include it after the pin for the nested Xcode/Gradle calls.
IOS_TAURI = PATH="$(REPO_ROOT)/.build-tools/tauri-cli/bin:$${CARGO_HOME:-$$HOME/.cargo}/bin:$$PATH" $(if $(IOS_TAURI_CLI_EXE),"$(IOS_TAURI_CLI_EXE)" tauri,$(CARGO) tauri)

.PHONY: ios-tauri-cli
ios-tauri-cli:
	$(MAKE) -C desktop tauri-cli CHAN_REPO="$(REPO_ROOT)" CARGO="$(CARGO)"

.PHONY: ios-dev
ios-dev: ios-tauri-cli $(WEB_PREREQ) ## Launch the iOS app in dev mode (Tauri picks the target).
	cd $(IOS_DIR) && $(IOS_TAURI) ios dev

.PHONY: ios-build
ios-build: ios-tauri-cli $(WEB_PREREQ) ## Build the iOS app for the simulator (debug).
	cd $(IOS_DIR) && rm -rf gen/apple/build && $(IOS_TAURI) ios build --debug -t aarch64-sim --ci

.PHONY: ios-check
ios-check: ## Type-check the iOS crate for the device target.
	$(CARGO) check -p chan-ios --target aarch64-apple-ios

.PHONY: ios-test
ios-test: ## Run the shared mobile and iOS host tests.
	$(CARGO) test -p chan-mobile -p chan-ios --all-targets

.PHONY: ios-lint
ios-lint: ## Clippy the shared mobile and iOS crates with warnings denied.
	$(CARGO) clippy -p chan-mobile -p chan-ios --all-targets -- -D warnings

.PHONY: ios-fmt
ios-fmt: ## Format the shared mobile and iOS crates.
	$(CARGO) fmt -p chan-mobile -p chan-ios

.PHONY: ios-clean
ios-clean: ## Clean the shared mobile and iOS crates' build artifacts.
	$(CARGO) clean -p chan-mobile -p chan-ios
	rm -rf $(IOS_DIR)/gen/apple/build

.PHONY: ios-install-sim
ios-install-sim: ios-build ## Build, install, and launch the iOS app on IOS_SIM.
	@xcrun simctl boot "$(IOS_SIM)" 2>/dev/null || true
	@products_dir="$$(xcodebuild -project $(IOS_DIR)/gen/apple/chan-ios.xcodeproj -scheme chan-ios_iOS -configuration debug -sdk iphonesimulator -showBuildSettings 2>/dev/null | sed -n 's/^[[:space:]]*BUILT_PRODUCTS_DIR = //p' | head -n 1)"; \
	    [ -n "$$products_dir" ] && [ -d "$$products_dir/Chan.app" ] || { echo "error: no simulator Chan.app under $${products_dir:-DerivedData}"; exit 1; }; \
	    xcrun simctl install "$(IOS_SIM)" "$$products_dir/Chan.app" && \
	    xcrun simctl launch "$(IOS_SIM)" app.chan.ios

# Release is required on physical devices: rust-embed reads web-launcher/dist
# from the Mac filesystem in debug builds, so only release bakes the bundle in.
.PHONY: ios-install-device
ios-install-device: ios-tauri-cli $(WEB_PREREQ) ## Build for device (release) and install on IOS_DEVICE via devicectl.
	@if [ -z "$(IOS_DEVICE)" ]; then \
	    echo "error: IOS_DEVICE not set (see: xcrun devicectl list devices)"; exit 1; \
	fi
	cd $(IOS_DIR) && rm -rf gen/apple/build && $(IOS_TAURI) ios build -t aarch64 --ci
	@products_dir="$$(xcodebuild -project $(IOS_DIR)/gen/apple/chan-ios.xcodeproj -scheme chan-ios_iOS -configuration release -sdk iphoneos -showBuildSettings 2>/dev/null | sed -n 's/^[[:space:]]*BUILT_PRODUCTS_DIR = //p' | head -n 1)"; \
	    [ -n "$$products_dir" ] && [ -d "$$products_dir/Chan.app" ] || { echo "error: no device Chan.app under $${products_dir:-DerivedData}"; exit 1; }; \
	    xcrun devicectl device install app --device "$(IOS_DEVICE)" "$$products_dir/Chan.app" && \
	    xcrun devicectl device process launch --device "$(IOS_DEVICE)" app.chan.ios

# Android app (mobile/android, crate chan-android). The Gradle Rust task
# invokes cargo tauri too, so both layers must resolve the pinned CLI.
ANDROID_DIR := mobile/android
ANDROID_TAURI_CLI_BIN := $(REPO_ROOT)/.build-tools/tauri-cli/bin/cargo-tauri
ANDROID_TAURI_CLI_EXE = $(firstword $(wildcard $(ANDROID_TAURI_CLI_BIN) $(ANDROID_TAURI_CLI_BIN).exe))
ANDROID_TAURI = PATH="$(REPO_ROOT)/.build-tools/tauri-cli/bin:$${CARGO_HOME:-$$HOME/.cargo}/bin:$$PATH" $(if $(ANDROID_TAURI_CLI_EXE),"$(ANDROID_TAURI_CLI_EXE)" tauri,$(CARGO) tauri)
ANDROID_TARGETS ?= aarch64 x86_64
ANDROID_PROFILE ?= debug
ANDROID_EMULATOR ?= emulator-5554
ANDROID_DEVICE ?=
ANDROID_ADB ?= adb
ANDROID_DEBUG_APK := $(ANDROID_DIR)/gen/android/app/build/outputs/apk/universal/debug/app-universal-debug.apk

.PHONY: android-tauri-cli
android-tauri-cli:
	$(MAKE) -C desktop tauri-cli CHAN_REPO="$(REPO_ROOT)" CARGO="$(CARGO)"

.PHONY: android-init
android-init: android-tauri-cli ## Initialize Android tooling using the configured SDK and NDK.
	cd $(ANDROID_DIR) && $(ANDROID_TAURI) android init --ci

.PHONY: android-dev
android-dev: android-tauri-cli $(WEB_PREREQ) ## Launch the Android app in development mode.
	cd $(ANDROID_DIR) && $(ANDROID_TAURI) android dev

.PHONY: android-build
android-build: android-tauri-cli $(WEB_PREREQ) ## Build APK and AAB for ANDROID_TARGETS (ANDROID_PROFILE=debug or release).
	@case "$(ANDROID_PROFILE)" in debug|release) ;; *) echo 'error: ANDROID_PROFILE must be debug or release' >&2; exit 1 ;; esac
	cd $(ANDROID_DIR) && $(ANDROID_TAURI) android build $(if $(filter debug,$(ANDROID_PROFILE)),--debug,) --target $(ANDROID_TARGETS) --apk --aab --ci

.PHONY: android-check
android-check: ## Type-check the Android crate on the host without an Android SDK.
	$(CARGO) check -p chan-android --all-targets

.PHONY: android-test
android-test: ## Run Android build-recipe contracts and the crate's host tests.
	python3 $(ANDROID_DIR)/test_make_targets.py
	$(CARGO) test -p chan-android --all-targets

.PHONY: android-test-jvm
android-test-jvm: android-build ## Run Android JVM tests after generating the native bindings.
	cd $(ANDROID_DIR)/gen/android && ./gradlew --no-daemon :app:testUniversalDebugUnitTest

.PHONY: android-lint
android-lint: ## Clippy the Android crate's host targets with warnings denied.
	$(CARGO) clippy -p chan-android --all-targets -- -D warnings

.PHONY: android-fmt
android-fmt: ## Format the Android crate.
	$(CARGO) fmt -p chan-android

.PHONY: android-clean
android-clean: ## Clean Android Rust and Gradle build artifacts.
	$(CARGO) clean -p chan-android
	rm -rf $(ANDROID_DIR)/gen/android/app/build $(ANDROID_DIR)/gen/android/build $(ANDROID_DIR)/gen/android/buildSrc/build

.PHONY: android-install-emu
android-install-emu: ## Build, install, and launch a debug APK on ANDROID_EMULATOR.
	$(MAKE) android-build ANDROID_PROFILE=debug ANDROID_TARGETS=x86_64
	$(ANDROID_ADB) -s "$(ANDROID_EMULATOR)" install -r "$(ANDROID_DEBUG_APK)"
	$(ANDROID_ADB) -s "$(ANDROID_EMULATOR)" shell am start -n app.chan.android/.MainActivity

.PHONY: android-install-device
android-install-device: ## Build, install, and launch a debug APK on ANDROID_DEVICE.
	@test -n "$(ANDROID_DEVICE)" || { echo 'error: set ANDROID_DEVICE to an adb serial' >&2; exit 1; }
	$(MAKE) android-build ANDROID_PROFILE=debug ANDROID_TARGETS=aarch64
	$(ANDROID_ADB) -s "$(ANDROID_DEVICE)" install -r "$(ANDROID_DEBUG_APK)"
	$(ANDROID_ADB) -s "$(ANDROID_DEVICE)" shell am start -n app.chan.android/.MainActivity

.PHONY: linux-chan-tarball
linux-chan-tarball: ## Build the Linux CLI tarball for LINUX_TARGET.
	$(MAKE) -C packaging/linux \
		CHAN_REPO="$(REPO_ROOT)" CARGO="$(CARGO)" NPM="$(NPM)" \
		LINUX_TARGET="$(LINUX_TARGET)" chan-tarball

.PHONY: freebsd-chan-tarball
freebsd-chan-tarball: ## Cross-build the static FreeBSD CLI tarball.
	$(MAKE) -C packaging/freebsd \
		CHAN_REPO="$(REPO_ROOT)" CARGO="$(CARGO)" NPM="$(NPM)" \
		FREEBSD_TARGET="$(FREEBSD_TARGET)" \
		FREEBSD_SYSROOT="$(FREEBSD_SYSROOT)" \
		FREEBSD_CARGO_FLAGS="$(FREEBSD_CARGO_FLAGS)" chan-tarball

.PHONY: freebsd-arm64-chan-tarball
freebsd-arm64-chan-tarball: ## Cross-build the static FreeBSD arm64 CLI tarball.
	$(MAKE) freebsd-chan-tarball \
		FREEBSD_TARGET=aarch64-unknown-freebsd \
		CARGO="$(CARGO) +$(FREEBSD_ARM64_TOOLCHAIN)" \
		FREEBSD_CARGO_FLAGS="-Z build-std=std,panic_abort"

.PHONY: linux-deb
linux-deb: ## Build a .deb for DEB_TARGET, defaulting to LINUX_TARGET.
	$(MAKE) -C packaging/linux \
		CHAN_REPO="$(REPO_ROOT)" CARGO="$(CARGO)" NPM="$(NPM)" \
		DEB_TARGET="$(DEB_TARGET)" deb

.PHONY: linux-rpm
linux-rpm: ## Build an .rpm for RPM_TARGET, defaulting to LINUX_TARGET.
	$(MAKE) -C packaging/linux \
		CHAN_REPO="$(REPO_ROOT)" CARGO="$(CARGO)" NPM="$(NPM)" \
		RPM_TARGET="$(RPM_TARGET)" rpm

.PHONY: linux-archpkg
linux-archpkg: ## Build an Arch package for ARCHPKG_TARGET.
	$(MAKE) -C packaging/linux \
		CHAN_REPO="$(REPO_ROOT)" CARGO="$(CARGO)" NPM="$(NPM)" \
		ARCHPKG_TARGET="$(ARCHPKG_TARGET)" archpkg

.PHONY: linux-packages
linux-packages: ## Build all Linux packages for the current target set.
	$(MAKE) -C packaging/linux \
		CHAN_REPO="$(REPO_ROOT)" CARGO="$(CARGO)" NPM="$(NPM)" \
		DEB_TARGET="$(DEB_TARGET)" RPM_TARGET="$(RPM_TARGET)" \
		ARCHPKG_TARGET="$(ARCHPKG_TARGET)" packages

.PHONY: linux-chan-desktop
linux-chan-desktop: ## Build the chan-desktop AppImage/.deb for DISTRO via sdme.
	$(MAKE) -C packaging/linux \
		CHAN_REPO="$(REPO_ROOT)" SDME="$(SDME)" DISTRO="$(DISTRO)" \
		chan-desktop

.PHONY: linux-gateway
linux-gateway: ## Build the gateway .deb packages via sdme (the gateway-linux-packages mirror).
	# The gateway is a separate nested workspace, so its sdme build infra
	# lives under packaging/gateway/scripts/dev/sdme/ (next to chan-psql.sdme) rather
	# than packaging/linux. SDME selects how sdme is reached (lima on macOS).
	CHAN_REPO="$(REPO_ROOT)" SDME="$(SDME)" \
		packaging/gateway/scripts/dev/sdme/build-gateway.sh

.PHONY: distros-tarball
distros-tarball: ## Build the vendored source tarball (COPR/PPA input) under target/distros.
	packaging/distros/mkdist --repo "$(REPO_ROOT)"

.PHONY: copr-srpm
copr-srpm: ## Build the chan + chan-desktop SRPMs locally (fedora container).
	packaging/distros/copr/build-srpm.sh $(PKG)

.PHONY: copr-build
copr-build: ## Build the SRPMs and submit them to COPR (needs copr-cli auth).
	packaging/distros/copr/build-srpm.sh $(PKG) --submit

.PHONY: copr-check
copr-check: ## Build and smoke the supported CentOS COPR matrix via sdme (Linux hosts).
	SDME="$(SDME)" DOCKER="$(DOCKER)" PKG="$(or $(PKG),all)" \
		COPR_RELEASE="$(COPR_RELEASE)" REUSE_SRPM="$(REUSE_SRPM)" \
		KEEP_CONTAINER="$(KEEP_CONTAINER)" \
		COPR_EL9_ROOTFS="$(COPR_EL9_ROOTFS)" \
		COPR_EL10_ROOTFS="$(COPR_EL10_ROOTFS)" \
		packaging/distros/copr/build-with-sdme.sh

.PHONY: ppa-source
ppa-source: ## Build signed per-series Launchpad source packages from the tarball.
	packaging/distros/debian/build-source.sh $(PKG)

.PHONY: ppa-upload
ppa-upload: ## dput the built source packages to the Launchpad PPA.
	packaging/distros/debian/upload.sh

.PHONY: aur-check
aur-check: ## Build and smoke both AUR packages in a disposable sdme Arch container.
	AUR_ROOTFS="$(AUR_ROOTFS)" REV="$(AUR_REV)" SDME="$(SDME)" \
		packaging/distros/arch/build-with-sdme.sh

.PHONY: windows-cross-check
windows-cross-check: ## Check the release CLI for Windows GNU in a disposable sdme container.
	CARGO_TARGET_DIR="$(WINDOWS_CROSS_TARGET_DIR)" \
		WINDOWS_CROSS_ROOTFS="$(WINDOWS_CROSS_ROOTFS)" SDME="$(SDME)" \
		scripts/windows-cross-check.sh

.PHONY: browser-smoke-deps
browser-smoke-deps: ## Install headless Chrome and its libraries for scripts/e2e/browser-smoke.
	scripts/e2e/browser-smoke/provision.sh

.PHONY: browser-smoke-lib-test
browser-smoke-lib-test: ## Run the browser suite's Node tests on Linux after syncing locked dependencies.
	$(LINUX_ONLY)
	node scripts/e2e/browser-smoke/run.mjs --deps-only
	node --test scripts/e2e/browser-smoke/lib/*.test.mjs

.PHONY: homebrew-check
homebrew-check: ## Render and syntax-check both Homebrew tap definitions from released assets.
	packaging/distros/homebrew/make-homebrew-package.sh chan-desktop $(HOMEBREW_VERSION)
	packaging/distros/homebrew/make-homebrew-package.sh chan $(HOMEBREW_VERSION)

.PHONY: macos-chan-app
macos-chan-app: ## Build and sign the macOS .app bundle.
	$(MAKE) -C desktop app-signed

.PHONY: macos-chan-dmg
macos-chan-dmg: ## Build the macOS .dmg bundle.
	$(MAKE) -C desktop dmg-layout-proof

.PHONY: macos-chan-dmg-notarised
macos-chan-dmg-notarised: ## Build, notarise, and staple the macOS .dmg.
	$(MAKE) -C desktop app-notarized

.PHONY: macos-chan-dmg-notarized
macos-chan-dmg-notarized: macos-chan-dmg-notarised

.PHONY: windows-chan-installer
windows-chan-installer: ## Build the Windows NSIS desktop installer.
	$(MAKE) -C desktop windows-installer

.PHONY: shell-check
shell-check: ## Run shellcheck over the tracked shell scripts.
	scripts/lint-static.sh shell
	bash scripts/test-windows-crt.sh

.PHONY: workflow-check
workflow-check: ## Run actionlint (and shellcheck on run: blocks) over the workflows.
	scripts/lint-static.sh workflows

.PHONY: build-matrix-check
build-matrix-check: ## Verify every shipped build surface remains gated.
	$(PYTHON) scripts/check-build-matrix.py
	$(PYTHON) scripts/test-check-build-matrix.py
	$(PYTHON) scripts/test-desktop-package-version.py
	bash scripts/test-check-release-build-id.sh

.PHONY: desktop-entries-check
desktop-entries-check: ## Check the chan-files, chan-edit and chan-term desktop entries (Linux: desktop-file-validate).
	$(LINUX_ONLY)
	$(PYTHON) scripts/test-check-desktop-entries.py
	$(PYTHON) scripts/check-desktop-entries.py

.PHONY: rust-floor-check
rust-floor-check: ## Check Linux package dependencies against the PPA builders' Rust.
	$(PYTHON) scripts/test-check-rust-floor.py
	$(PYTHON) scripts/check-rust-floor.py

.PHONY: path-gate-walk-check
path-gate-walk-check: ## Check the path gate's source walk and its tables.
	$(PYTHON) scripts/test-check-path-gate-walk.py
	$(PYTHON) scripts/check-path-gate-walk.py

.PHONY: path-gate-probe-check
path-gate-probe-check: ## Compile the path gate's visibility probes.
	$(PYTHON) scripts/test-check-path-gate-probes.py
	RUSTFLAGS="-D warnings" $(PYTHON) scripts/check-path-gate-probes.py

.PHONY: nix-check
nix-check: ## Evaluate, build, and smoke both Nix packages.
	$(LINUX_ONLY)
	$(NIX) flake check --all-systems --no-build "$(NIX_FLAKE)"
	@set -e; \
	for package in chan chan-desktop; do \
		out="$$($(NIX) build --no-link --print-out-paths "$(NIX_FLAKE)#$$package")"; \
		[ -n "$$out" ] && [ "$$(printf '%s\n' "$$out" | wc -l)" -eq 1 ] || { \
			echo "error: expected one Nix output path for $$package, got: $$out" >&2; \
			exit 1; \
		}; \
		scripts/smoke-nix-package.sh "$$out" "$$package"; \
	done

.PHONY: nix-sdme-check
nix-sdme-check: ## Run Nix checks in a disposable Ubuntu sdme guest.
	$(LINUX_ONLY)
	NIX_PACKAGE="$(NIX_PACKAGE)" NIX_SDME_ROOTFS="$(NIX_SDME_ROOTFS)" \
		OUT="$(NIX_SDME_OUT)" SDME="$(SDME)" \
		packaging/nix/build-with-sdme.sh

.PHONY: nix-sdme-contract-check
nix-sdme-contract-check: ## Check the sdme Nix driver without starting a guest.
	$(LINUX_ONLY)
	TMPDIR=/var/tmp packaging/nix/test-build-with-sdme.sh

.PHONY: sdme-storage-contract-check
sdme-storage-contract-check: ## Check tracked sdme creating calls and their build-limit flags.
	python3 scripts/check-sdme-storage.py

.PHONY: sdme-parser-contract-check
sdme-parser-contract-check: ## Check the sdme stand-in against measured parser behavior and documented grammar.
	$(LINUX_ONLY)
	packaging/sdme/test-sdme-parser-contract.sh

.PHONY: sdme-policy-contract-check
sdme-policy-contract-check: ## Check build-limit validation and fallback behavior.
	$(LINUX_ONLY)
	packaging/sdme/test-sdme-build-policy.sh

.PHONY: aur-sdme-contract-check
aur-sdme-contract-check: ## Check the AUR sdme driver against a stand-in.
	$(LINUX_ONLY)
	packaging/distros/arch/test-build-with-sdme.sh

.PHONY: aur-contract-check
aur-contract-check: ## Check the AUR CI wrapper and the Arch snapshot downgrade against stand-ins (as a non-root user).
	$(LINUX_ONLY)
	packaging/distros/arch/test-build-in-ci.sh
	packaging/distros/arch/test-downgrade-to-snapshot.sh

.PHONY: copr-sdme-contract-check
copr-sdme-contract-check: ## Check the COPR sdme driver against a stand-in.
	$(LINUX_ONLY)
	packaging/distros/copr/test-build-with-sdme.sh

.PHONY: desktop-sdme-contract-check
desktop-sdme-contract-check: ## Check the desktop sdme driver against a stand-in.
	$(LINUX_ONLY)
	packaging/sdme/test-build-chan-desktop.sh

.PHONY: gateway-sdme-contract-check
gateway-sdme-contract-check: ## Check the gateway package sdme driver against a stand-in.
	$(LINUX_ONLY)
	packaging/gateway/scripts/dev/sdme/test-build-gateway.sh

.PHONY: gateway-roles-sdme-contract-check
gateway-roles-sdme-contract-check: ## Check the gateway database roles sdme driver against a stand-in.
	$(LINUX_ONLY)
	packaging/gateway/scripts/dev/sdme/test-database-roles-test.sh

.PHONY: e2e-bins-sdme-contract-check
e2e-bins-sdme-contract-check: ## Check the gateway end-to-end binaries sdme driver against a stand-in.
	$(LINUX_ONLY)
	packaging/gateway/scripts/dev/sdme/devserver-tunnel-e2e/test-build-bins.sh

.PHONY: sdme-contract-check
sdme-contract-check: sdme-storage-contract-check sdme-parser-contract-check sdme-policy-contract-check aur-sdme-contract-check copr-sdme-contract-check desktop-sdme-contract-check gateway-sdme-contract-check gateway-roles-sdme-contract-check e2e-bins-sdme-contract-check nix-sdme-contract-check ## Check all sdme driver contracts without starting guests.

.PHONY: nix-hash-check
nix-hash-check: ## Fail when Cargo.lock is not the lock the Nix cargoHash pins were harvested for.
	scripts/check-nix-cargo-hash.sh

.PHONY: nix-hash-contract-check
nix-hash-contract-check: ## Check the Nix cargoHash checker and pin helper, and the Cachix pin helper, against throwaway trees.
	scripts/test-check-nix-cargo-hash.sh
	scripts/test-cachix-pin.sh

.PHONY: nix-hash-pin
nix-hash-pin: ## Pin CARGO_HASH in both Nix derivations and record the Cargo.lock digest it was harvested for.
	scripts/check-nix-cargo-hash.sh pin "$(CARGO_HASH)"

.PHONY: test-socket-sentinel-contract-check
# A plain file plays the stray socket: the sentinel's mtime moves the same way
# for any entry. The wrapper is handed a scratch XDG_RUNTIME_DIR, so a wrapper
# that stops replacing it leaves the stand-ins' entries there, where the case
# fails on them, and never in the caller's own runtime directory. A listing
# of it that fails fails the case: its empty output would read as clean.
test-socket-sentinel-contract-check: ## Check the Rust tests' socket sentinel against stand-in commands.
	@set -eu; \
		scratch="$$(mktemp -d /tmp/chan-sentinel-contract-XXXXXX)"; \
		trap 'rm -rf "$$scratch"' EXIT; \
		trap 'exit 1' HUP INT TERM; \
		inherited="$$scratch/inherited"; mkdir -m 0700 "$$inherited"; failed=0; \
		check() { \
			name=$$1; want=$$2; needle=$$3; shift 3; got=0; problem=; \
			XDG_RUNTIME_DIR="$$inherited" scripts/test-socket-sentinel.sh "$$@" 2> "$$scratch/stderr" || got=$$?; \
			if [ "$$got" -ne "$$want" ]; then \
				problem="wanted exit $$want, got exit $$got"; \
			elif [ -n "$$needle" ] && ! grep -q "$$needle" "$$scratch/stderr"; then \
				problem="exit $$got, but no stderr line matches $$needle"; \
			fi; \
			if ! entries="$$(find "$$inherited" -mindepth 1)"; then \
				problem="$${problem:+$$problem; }cannot list the inherited XDG_RUNTIME_DIR"; \
			elif [ -n "$$entries" ]; then \
				problem="$${problem:+$$problem; }the stand-in wrote to the inherited XDG_RUNTIME_DIR"; \
				rm -rf "$$inherited"; mkdir -m 0700 "$$inherited"; \
			fi; \
			if [ -n "$$problem" ]; then \
				printf 'FAIL: test-socket-sentinel: %s: %s\n' "$$name" "$$problem" >&2; \
				sed 's/^/    /' "$$scratch/stderr" >&2; \
				failed=1; \
			else \
				printf 'ok - test-socket-sentinel: %s\n' "$$name"; \
			fi; \
		}; \
		check 'an entry created and removed during the run' 1 '' \
			sh -c ': > "$$XDG_RUNTIME_DIR/transient.sock" && rm "$$XDG_RUNTIME_DIR/transient.sock"'; \
		check 'an entry left behind' 1 '/left\.sock$$' \
			sh -c ': > "$$XDG_RUNTIME_DIR/left.sock"'; \
		check 'a clean run' 0 '' true; \
		check 'a failing run' 3 '' sh -c 'exit 3'; \
		check 'a failing run that leaves an entry' 3 '' \
			sh -c ': > "$$XDG_RUNTIME_DIR/left.sock"; exit 3'; \
		if [ "$$failed" -ne 0 ]; then \
			echo 'test-socket-sentinel contract: FAIL' >&2; \
			exit 1; \
		fi; \
		echo 'test-socket-sentinel contract: PASS'

.PHONY: pre-push
pre-push: ## Run the local pre-push gate.
	# The static checks run first: they are seconds-long, they cover the
	# packaging and CI surface no cargo/npm target reads, and a finding there
	# is not worth a full compile to discover.
	$(MAKE) shell-check
	$(MAKE) workflow-check
	$(MAKE) build-matrix-check
	$(MAKE) rust-floor-check
	$(MAKE) path-gate-walk-check
ifeq ($(UNAME_S),Linux)
	# Linux-only (see LINUX_ONLY), but kept HERE with the other static checks
	# rather than beside the gateway block below: it is seconds long and needs
	# no compile, so a finding in it should not cost a full clippy + test +
	# build first. The browser suite's Node pins are likewise quick once
	# their locked dependencies are installed, and the desktop entries' check
	# needs only desktop-file-validate, which the desktop package step below
	# needs too. The gateway steps stay below because they ARE compiles.
	$(MAKE) sdme-contract-check
	$(MAKE) aur-contract-check
	$(MAKE) browser-smoke-lib-test
	$(MAKE) desktop-entries-check
endif
	# The Nix cargoHash pins are the one gate input a Cargo.lock change
	# invalidates that no cargo step reads. The contract check proves the
	# checker and the pin helper against a throwaway tree, then the check
	# compares the live Cargo.lock with the digest recorded when the pins
	# were harvested; on every host, since files are all it reads.
	$(MAKE) nix-hash-contract-check
	$(MAKE) nix-hash-check
	# The Rust test step below trusts the socket sentinel's verdict, so the
	# sentinel proves it sees an entry before any compile, on every host.
	$(MAKE) test-socket-sentinel-contract-check
	$(MAKE) web-lock-check
	$(CARGO) fmt --check
	RUSTFLAGS="-D warnings" $(CARGO) clippy --all-targets -- -D warnings
	# The only step that runs rustdoc: an intra-doc link that does not resolve,
	# prose rustdoc parses as HTML, and a redundant link target are invisible to
	# clippy, which reads doc comments but does not render them. RUSTFLAGS
	# matches the lines around it because cargo keys dependency artifacts on
	# RUSTFLAGS: without it the step builds a second set of its own.
	RUSTFLAGS="-D warnings" RUSTDOCFLAGS="-D warnings" $(CARGO) doc --locked --no-deps --workspace
	$(MAKE) path-gate-probe-check
	# The tests run with XDG_RUNTIME_DIR naming an empty sentinel directory,
	# never the developer's own: a test, or a child it spawns, that misses its
	# private socket directory binds in the sentinel, and the step fails. The
	# script's header says how it sees a socket its server already removed.
	RUSTFLAGS="-D warnings" scripts/test-socket-sentinel.sh $(CARGO) test --all-targets
	RUSTFLAGS="-D warnings" scripts/test-socket-sentinel.sh $(CARGO) test --locked -p chan-server --no-default-features --all-targets
	$(MAKE) casefold-test-verdict
	# Build the standalone CLI without default features (embeddings/Candle off;
	# also builds chan-server and chan-workspace without embeddings and
	# chan-revtunnel without client), then check the two remaining distinct
	# feature-off crate surfaces (chan-shell without client, chan-llm without
	# mcp/tokio). A workspace-wide `cargo build --no-default-features` keeps
	# embeddings enabled through chan-desktop and fetch-models.
	RUSTFLAGS="-D warnings" $(CARGO) build --locked -p chan --no-default-features
	RUSTFLAGS="-D warnings" $(CARGO) check --locked -p chan-shell --no-default-features
	RUSTFLAGS="-D warnings" $(CARGO) check --locked -p chan-llm --no-default-features
ifeq ($(UNAME_S),Linux)
	# chan-gateway and the Nix packaging driver are Linux-only (see
	# LINUX_ONLY), so this block is the Linux arm's alone. A macOS or
	# Windows host runs the rest and the git hook stays usable there;
	# ci-linux is what covers these, and it is the gate CI runs for them.
	#
	# gateway-lint compiles every gateway test target without executing it;
	# gateway-doc renders the gateway docs the root rustdoc step never
	# reaches; gateway-test verifies the metadata-derived integration-test
	# classification, executes the database-free subset (workspace lib/bins
	# excluding devserver-proxy, standalone devserver-proxy, identity's
	# wireguard target and admin's help_hides_tokens target) and reports
	# every skipped Postgres-backed integration target; gateway-build only
	# compiles the release crates.
	$(MAKE) gateway-fmt
	$(MAKE) gateway-version-pin-check
	$(MAKE) web-deps
	$(MAKE) gateway-spa WEB_DEPS_READY=1
	$(MAKE) gateway-lint GATEWAY_SPA_ALREADY_BUILT=1
	$(MAKE) gateway-doc GATEWAY_SPA_ALREADY_BUILT=1
	RUSTFLAGS="-D warnings" $(MAKE) gateway-test GATEWAY_SPA_ALREADY_BUILT=1
	RUSTFLAGS="-D warnings" $(MAKE) gateway-build GATEWAY_SPA_ALREADY_BUILT=1
else
	$(MAKE) web-deps
endif
	$(MAKE) web-check WEB_DEPS_READY=1
	$(MAKE) web-marketing-check WEB_DEPS_READY=1
	$(MAKE) e2e-check
	$(MAKE) shortcuts-check WEB_DEPS_READY=1
	$(MAKE) file-classes-check WEB_DEPS_READY=1
	$(MAKE) host-build-check WEB_ALREADY_BUILT=1

.PHONY: host-devserver-build-check
host-devserver-build-check: chan ## Build and boot-smoke the host release CLI.
	scripts/smoke-built-devserver.sh "$(BIN)"

.PHONY: ci-linux-build
ci-linux-build: host-devserver-build-check ## Build Linux release surfaces.
	$(MAKE) -C desktop ci-linux WEB_ALREADY_BUILT=1

.PHONY: ci-macos-build
ci-macos-build: host-devserver-build-check ## Build macOS release surfaces.
	$(MAKE) -C desktop ci-macos WEB_ALREADY_BUILT=1

.PHONY: host-build-check
host-build-check: ## Build the native host's release CLI and desktop package.
ifeq ($(UNAME_S),Linux)
	$(MAKE) ci-linux-build
else ifeq ($(UNAME_S),Darwin)
	$(MAKE) ci-macos-build
else
	@echo "error: make pre-push needs a native Linux or macOS host"; exit 1
endif

.PHONY: ci-linux
ci-linux: pre-push ## Run the Linux CI validation target.
	$(MAKE) test-symlink-tmpdir
	$(MAKE) check-windows-test-target

.PHONY: test-symlink-tmpdir
SYMLINK_TMPDIR_MAKE = $(MAKE)
# A test can leave a directory without write permission, which stops a user who
# is not root from removing what is inside it. The cleanup restores owner
# permissions first, reports anything it still cannot remove, and exits with
# the suites' status either way.
test-symlink-tmpdir: ## Run build-matrix contracts and Rust tests with a noncanonical temp path.
	@set -eu; \
		real="$$(mktemp -d /tmp/chan-tmp-XXXXXX)"; link="$$real-l"; \
		cleanup() { \
			status=$$?; set +e; \
			rm -f "$$link"; chmod -R u+rwX "$$real"; rm -rf "$$real"; \
			for path in "$$link" "$$real"; do \
				if [ -e "$$path" ] || [ -L "$$path" ]; then \
					echo "warning: test-symlink-tmpdir could not remove $$path" >&2; \
				fi; \
			done; \
			exit "$$status"; \
		}; \
		trap cleanup EXIT; \
		trap 'exit 1' HUP INT TERM; \
		if ! ln -s "$$real" "$$link" || [ ! -L "$$link" ] || \
			! resolved="$$(cd "$$link" && pwd -P)" || \
			[ "$$resolved" != "$$real" ] || [ "$$resolved" = "$$link" ]; then \
			echo "error: symlinked TMPDIR must resolve to another directory" >&2; \
			exit 1; \
		fi; \
		nested_make='$(SYMLINK_TMPDIR_MAKE)'; contract_status=0; rust_status=0; \
		TMPDIR="$$link" $$nested_make build-matrix-check || contract_status=$$?; \
		TMPDIR="$$link" RUSTFLAGS="-D warnings" scripts/test-socket-sentinel.sh $(CARGO) test -p chan -p chan-library -p chan-server -p chan-workspace --no-fail-fast || rust_status=$$?; \
		if [ "$$contract_status" -ne 0 ]; then exit "$$contract_status"; fi; \
		exit "$$rust_status"

.PHONY: check-windows-test-target
# The desktop also lints production targets: test-only references can hide
# dead platform-gated code. Its dependencies include the CLI's own code.
# Tauri validates the bundled CLI without linking it.
check-windows-test-target: ## Lint Windows tests and the desktop dependency graph for Windows GNU.
	@set -eu; \
		if ! command -v rustup >/dev/null 2>&1 || \
			! installed="$$(rustup target list --installed)" || \
			! printf '%s\n' "$$installed" | grep -Fqx x86_64-pc-windows-gnu; then \
			echo "error: install the Windows Rust target with rustup target add x86_64-pc-windows-gnu" >&2; \
			exit 1; \
		fi; \
		if ! command -v x86_64-w64-mingw32-gcc >/dev/null 2>&1; then \
			echo "error: install the MinGW compiler with apt-get install gcc-mingw-w64-x86-64" >&2; \
			exit 1; \
		fi; \
		placeholder=target/release/chan.exe; created=0; \
		trap 'if [ "$$created" -eq 1 ]; then rm -f "$$placeholder"; fi' EXIT; \
		trap 'exit 1' HUP INT TERM; \
		if [ ! -e "$$placeholder" ] && [ ! -L "$$placeholder" ]; then \
			mkdir -p target/release; \
			(set -C; : > "$$placeholder"); \
			created=1; \
		fi; \
		RUSTFLAGS="-D warnings" $(CARGO) clippy --tests --target x86_64-pc-windows-gnu \
			$(foreach crate,$(filter-out chan-desktop,$(CHAN_WINDOWS_TEST_CRATES)),-p $(crate)) --no-deps -- -D warnings; \
		RUSTFLAGS="-D warnings" $(CARGO) clippy --all-targets --target x86_64-pc-windows-gnu \
			-p chan-desktop -- -D warnings

.PHONY: ci-macos
ci-macos: ## Run the focused macOS CI validation target.
	$(MAKE) build-matrix-check
	$(MAKE) e2e-check
	RUSTFLAGS="-D warnings" $(CARGO) clippy --all-targets -- -D warnings
	RUSTFLAGS="-D warnings" scripts/test-socket-sentinel.sh $(CARGO) test --all-targets
	$(MAKE) casefold-test-verdict
	$(MAKE) ci-macos-build

.PHONY: casefold-test-verdict
casefold-test-verdict: ## Report whether the casefold tests asserted or skipped.
	@if [ -n "$${CHAN_CASEFOLD_TEST_DIR:-}" ]; then \
		printf 'casefold pins: asserted on %s\n' "$$CHAN_CASEFOLD_TEST_DIR"; \
	else \
		printf '%s\n' 'casefold pins: skipped, CHAN_CASEFOLD_TEST_DIR names no case-folding directory'; \
	fi

.PHONY: ci-windows
ci-windows: ## Test the Windows-meaningful crates, build and smoke the NSIS package.
	$(MAKE) build-matrix-check
	$(MAKE) e2e-check
	# The Rust test run covers chan-library, chan-shell, chan-winpipe and
	# chan-desktop, plus the named chan-server tests that exercise Windows
	# named-pipe paths and the ConPTY session metadata, including the native
	# build number. chan-shell runs with its AppImage and Unix-socket cases
	# gated off Windows. The chan-library tests include the Windows ConPTY
	# child-reaping paths, chan-desktop includes
	# the registry-backed user-PATH assertion when CHAN_TEST_REAL_USER_PATH arms
	# it, and chan-server covers the tenant builder's named-pipe control socket,
	# the handoff named-pipe path and upgrade cases, the devserver named-pipe
	# path and registration round trip, and the atomic file replacement of an
	# open file. chan-workspace runs its named selection, which covers the
	# native no-replace rename races, model cache publication and recovery,
	# the open-reader replacement and published attributes, and model
	# download TLS and proxy handling. The resolve-and-not-ignored gate
	# holds for the server target; the workspace target resolves names
	# only. Tests outside the two named selections stay
	# outside this Windows-specific subset: they are Unix-only, exercise Unix
	# facilities such as POSIX shells, Unix-domain sockets, `/tmp` path semantics,
	# or real PTYs, or have no Windows transport arm to exercise.
	#
	# The release CLI is built first because `desktop/src-tauri` is a
	# workspace member, so compiling chan-desktop's tests pulls in its
	# Windows Tauri config, which declares `target/release/chan.exe` as a
	# bundled resource. Only the Windows config declares it, which is why the
	# Linux and macOS arms run their sweeps without this step. The web bundles
	# are built before it on purpose: chan-server embeds web/dist and
	# web-launcher/dist via rust-embed, so a CLI built before they exist is
	# rebuilt from the embed crates up once the bundles appear, and so is one
	# built before a second `make web` rewrites them (vite emits the same
	# files with new mtimes, which is a rebuild to cargo). Either costs about
	# nine minutes on the Windows runner. So: build the bundles once, here,
	# and tell `desktop ci-windows` they exist (WEB_ALREADY_BUILT=1, as
	# ci-linux-build and ci-macos-build do), which makes its own
	# `cargo build --release -p chan` a no-op.
	$(MAKE) web
	$(CARGO) build --release -p chan
	# Most of the `chan` crate is platform-neutral logic covered on the Unix
	# arms through its injectable pure cores, while the standalone chan.exe is
	# a published release artifact. The smoke script exercises the release
	# binary's Windows syscall wrappers (`DETACHED_PROCESS` start/restart
	# without leaking stdio pipes, and `\\.\pipe\` control-socket connect),
	# and `devserver_restart` + `devserver_sidecar` pin graceful restart,
	# env scrubbing, ConPTY-hosted restart survival, warm/crash sidecar
	# recovery, and clean drain/stop reaping on Windows CI.
	scripts/smoke-windows-cli.sh target/release/chan.exe
	$(MAKE) check-chan-server-windows-tests
	$(MAKE) check-chan-workspace-windows-tests
	RUSTFLAGS="-D warnings" $(CARGO) test -p chan --test devserver_restart
	RUSTFLAGS="-D warnings" $(CARGO) test -p chan --test devserver_sidecar
	RUSTFLAGS="-D warnings" $(CARGO) test \
		$(foreach crate,$(filter-out chan-server chan-workspace,$(CHAN_WINDOWS_TEST_CRATES)),-p $(crate)) --all-targets
	$(MAKE) -C desktop ci-windows WEB_ALREADY_BUILT=1
	scripts/smoke-built-devserver.sh target/release/chan-desktop.exe
	# Compile a debug-only CLI with a loopback metadata origin after every
	# production/package build is complete, then prove install.ps1 and Windows
	# self-replacement end to end on the stock Windows Server runner.
	CARGO="$(CARGO)" scripts/smoke-windows-installer.sh target/release/chan.exe

.PHONY: check-chan-workspace-windows-tests
check-chan-workspace-windows-tests:
	@set -eu; \
		set -- $(CHAN_WORKSPACE_WINDOWS_TESTS); \
		listed="$$(RUSTFLAGS="-D warnings" $(CARGO) test -p chan-workspace --lib -- --color never --list --exact "$$@")"; \
		missing=0; \
		for test_name in "$$@"; do \
			if ! printf '%s\n' "$$listed" | grep -Fqx "$$test_name: test"; then \
				printf 'error: chan-workspace Windows test did not resolve: %s\n' "$$test_name" >&2; \
				missing=1; \
			fi; \
		done; \
		[ "$$missing" -eq 0 ]; \
		RUSTFLAGS="-D warnings" $(CARGO) test -p chan-workspace --lib -- --color never --exact "$$@"

.PHONY: check-chan-server-windows-tests
check-chan-server-windows-tests:
	@set -eu; \
		set -- $(CHAN_SERVER_WINDOWS_TESTS); \
		if [ "$$#" -eq 0 ]; then \
			echo "error: no chan-server Windows tests were selected" >&2; \
			exit 1; \
		fi; \
		selected=' '; \
		for test_name in "$$@"; do \
			case "$$selected" in \
				*" $$test_name "*) \
					printf 'error: duplicate chan-server Windows test: %s\n' "$$test_name" >&2; \
					exit 1 ;; \
			esac; \
			selected="$$selected$$test_name "; \
		done; \
		listed="$$(RUSTFLAGS="-D warnings" $(CARGO) test -p chan-server --lib -- --color never --list --exact "$$@")"; \
		missing=0; \
		for test_name in "$$@"; do \
			if ! printf '%s\n' "$$listed" | grep -Fqx "$$test_name: test"; then \
				printf 'error: chan-server Windows test did not resolve: %s\n' "$$test_name" >&2; \
				missing=1; \
			fi; \
		done; \
		[ "$$missing" -eq 0 ]; \
		ignored="$$(RUSTFLAGS="-D warnings" $(CARGO) test -p chan-server --lib -- --color never --list --ignored --exact "$$@")"; \
		ignored_selected=0; \
		for test_name in "$$@"; do \
			if printf '%s\n' "$$ignored" | grep -Fqx "$$test_name: test"; then \
				printf 'error: chan-server Windows test is ignored: %s\n' "$$test_name" >&2; \
				ignored_selected=1; \
			fi; \
		done; \
		[ "$$ignored_selected" -eq 0 ]; \
		RUSTFLAGS="-D warnings" $(CARGO) test -p chan-server --lib -- --color never --exact "$$@"

.PHONY: ci-linux-packages
ci-linux-packages: ## Build the direct-download Linux deb and rpm packages.
	$(MAKE) web
	$(MAKE) linux-deb WEB_ALREADY_BUILT=1
	$(MAKE) linux-rpm WEB_ALREADY_BUILT=1

.PHONY: ci-distro-sources
ci-distro-sources: ## Assemble COPR and unsigned noble PPA source packages.
	# copr-srpm creates the shared vendored tarball that ppa-source consumes,
	# so running distros-tarball separately would repeat npm + cargo vendor.
	$(MAKE) copr-srpm
	PPA_NOSIGN=1 PPA_SERIES=noble $(MAKE) ppa-source

.PHONY: docker-build
docker-build: ## Build all chan and gateway OCI images.
	packaging/docker/build.sh

.PHONY: docker-chan-build
docker-chan-build: ## Build the chan CLI/devserver OCI image.
	packaging/docker/build.sh --chan-only

.PHONY: docker-gateway-build
docker-gateway-build: ## Build all five chan-gateway OCI images.
	packaging/docker/build.sh --gateway-only

.PHONY: ci-release
ci-release: pre-push ## Run the local release validation target.

.PHONY: web-deps
web-deps: ## Install frontend workspace dependencies once (runs postinstall patches).
	cd web && $(NPM_INSTALL)

.PHONY: gateway-spa
gateway-spa: $(GATEWAY_SPA_WEB_DEPS_PREREQ) ## Build the gateway identity SPA bundle (rust-embed input).
	$(LINUX_ONLY)
	cd web && $(NPM) run build -w @chan/profile
	test -f gateway/crates/identity/web/dist/index.html

.PHONY: gateway-fmt
gateway-fmt: ## Check formatting in the separate gateway workspace.
	$(LINUX_ONLY)
	cd gateway && $(CARGO) fmt --check

.PHONY: gateway-build
gateway-build: $(GATEWAY_SPA_PREREQ) ## Build, but do not test, the gateway release crates (GATEWAY_CARGO_FLAGS adds cross/release).
	$(LINUX_ONLY)
	# Depends on gateway-spa: identity embeds web/dist via rust-embed at
	# compile time, so the bundle must exist or the derive fails to build.
	# --locked because release.yml builds the gateway through this recipe
	# alone, so without it a stale gateway/Cargo.lock re-resolves silently
	# inside a release build instead of failing with cargo's own message;
	# the doc recipe's --locked never runs there.
	cd gateway && $(CARGO) build --locked $(GATEWAY_CARGO_FLAGS) \
		$(foreach crate,$(GATEWAY_RELEASE_CRATES),-p $(crate))

.PHONY: gateway-version-pin-check
gateway-version-pin-check: ## Check the gateway deb dependency pins and the static packaging isolation contracts.
	packaging/gateway/scripts/check-package-version-pins.sh
	packaging/gateway/scripts/check-packaging-isolation.sh

.PHONY: gateway-packaging-isolation-test
gateway-packaging-isolation-test: gateway-version-pin-check ## Opt-in, not in pre-push: run the gateway postinsts in all 120 orders of the account-plane packages, the WireGuard agent's at every position, and the sdme provisioner refusals.
	$(LINUX_ONLY)
	# The behavioural half of the packaging isolation checks. It executes
	# the real postinst scripts against a scratch root and the provisioner
	# against stubbed id/getent, which takes about half a minute, so it stays
	# out of pre-push. Run it when a change touches a gateway postinst or
	# packaging env file, configure.sh, check-database-ready.sh,
	# generate-admission-keypair.py or packaging/sdme/chan-devserver-provision.sh,
	# and before cutting a release that carries such a change.
	packaging/gateway/scripts/test-packaging-isolation.sh

.PHONY: gateway-database-roles-test
gateway-database-roles-test: ## Opt-in, not in pre-push: run the gateway database roles suite in a disposable sdme PostgreSQL guest, never against a host PostgreSQL.
	# The only local route for packaging/gateway/scripts/test-database-roles.sh.
	# The suite rewrites the cluster-wide gateway application roles, so the
	# driver boots the chan-psql rootfs with a private network, runs the suite
	# inside it against the working tree's scripts and migrations, and removes
	# the guest. Gateway CI runs the same suite against a postgres:16 service.
	SDME="$(SDME)" packaging/gateway/scripts/dev/sdme/database-roles-test.sh

.PHONY: gateway-lint
gateway-lint: gateway-version-pin-check $(GATEWAY_SPA_PREREQ) ## Clippy all gateway targets without executing tests.
	$(LINUX_ONLY)
	# The gateway is a separate Cargo workspace, so the root clippy run does
	# not reach it. Depends on gateway-spa for the same rust-embed reason as
	# gateway-build, and on gateway-version-pin-check first: the deb pins and
	# the static packaging isolation contracts are sub-second checks, so a
	# stale pin or a broken packaging contract should not cost an SPA build
	# and a full clippy pass to discover. --locked for the reason gateway-build
	# gives: the same stale lock would re-resolve here.
	cd gateway && RUSTFLAGS="-D warnings" $(CARGO) clippy --locked --all-targets -- -D warnings

.PHONY: gateway-doc
gateway-doc: $(GATEWAY_SPA_PREREQ) ## Rustdoc the separate gateway workspace with warnings denied.
	$(LINUX_ONLY)
	# The root rustdoc step never reaches this workspace, for the reason
	# gateway-lint gives about clippy, and clippy sees none of what rustdoc
	# catches: an intra-doc link that does not resolve, a public doc that
	# links a private item, prose parsed as HTML. Depends on gateway-spa
	# because cargo doc compiles identity, which embeds web/dist. RUSTFLAGS
	# matches gateway-lint so the step reuses its dependency artifacts
	# rather than rebuilding every one (tokio's test-util dev feature still
	# splits a few units).
	cd gateway && RUSTFLAGS="-D warnings" RUSTDOCFLAGS="-D warnings" $(CARGO) doc --locked --no-deps --workspace

.PHONY: gateway-test
gateway-test: $(GATEWAY_SPA_PREREQ) ## Execute gateway tests that do not require Postgres.
	$(LINUX_ONLY)
	# Derive and verify the integration-test inventory from gateway/Cargo.toml
	# before running tests: fails loudly on any new unclassified integration
	# target or vanished DB-free/DB-backed target, and prints the exact count
	# and names skipped locally for Postgres.
	$(PYTHON) scripts/check-gateway-test-inventory.py --cargo "$(CARGO)"
	# --locked for the reason gateway-build gives: a stale gateway/Cargo.lock
	# must fail instead of silently re-resolving. Exclude devserver-proxy from
	# the workspace lib/bins pass because the standalone `-p devserver-proxy`
	# invocation below exercises its tighter production feature set along with
	# its `api` integration suite and doctests, avoiding 111 duplicate runs.
	cd gateway && RUSTFLAGS="-D warnings" $(CARGO) test --locked --workspace --exclude devserver-proxy --lib --bins
	cd gateway && RUSTFLAGS="-D warnings" $(CARGO) test --locked -p devserver-proxy
	cd gateway && RUSTFLAGS="-D warnings" $(CARGO) test --locked -p identity --test wireguard
	cd gateway && RUSTFLAGS="-D warnings" $(CARGO) test --locked -p admin --test help_hides_tokens

.PHONY: gateway-release-crates
gateway-release-crates: ## Print the gateway release crate names on one line.
	@echo $(GATEWAY_RELEASE_CRATES)

.PHONY: web-launcher
web-launcher: $(WEB_DEPS_PREREQ) ## Build the embedded launcher bundle (web-launcher/dist).
	# chan-server bakes BOTH frontend bundles via rust-embed: web/dist
	# (WebAssets) and web-launcher/dist (LauncherAssets, the devserver/library
	# root SPA). web-launcher/dist is a gitignored build artifact, so every
	# path that builds web/dist before the cargo/rust-embed step must build
	# this too -- wired as a prerequisite of `web`/`web-check` so the single
	# `make web` funnel (root `chan`, desktop/Makefile, packaging/linux,
	# packaging/freebsd, release.yml) builds both with no per-consumer edit.
	cd web && $(NPM) run build -w @chan/launcher
	test -f web-launcher/dist/index.html
	@date -u '+%Y-%m-%dT%H:%M:%SZ' > "$(LAUNCHER_BUILD_STAMP)"

.PHONY: web
web: web-launcher ## Build the embedded web bundle.
	cd web && $(NPM) run build -w @chan/workspace-app
	test -f web/dist/index.html
	@date -u '+%Y-%m-%dT%H:%M:%SZ' > "$(WEB_BUILD_STAMP)"

.PHONY: web-lock-check
web-lock-check: ## Verify web/package-lock.json is in sync with every package.json.
	# Every other web target runs `npm install`, which silently REPAIRS a
	# desynced lockfile in the working tree, so the committed file can be
	# broken while the whole gate stays green. Only a strict `npm ci` rejects
	# it. The only other strict npm ci in the system runs in the Nix sandbox,
	# which executes after the tag is pushed and checks out the tag: by then
	# the release cannot be repaired.
	#
	# This runs among the static checks, before anything can rewrite the file,
	# and costs about two seconds. npm 10+ skips the node_modules removal phase
	# under --dry-run; the recipe enforces that floor before relying on it.
	# --ignore-scripts is required, not cosmetic: npm still runs lifecycle
	# scripts under --dry-run. This tree's `postinstall` calls patch-package, so
	# on a fresh checkout (every CI runner) the check would exit 127 on a binary
	# that is not installed yet. The lockfile sync
	# validation happens before any script runs, so skipping scripts costs the
	# check nothing.
	@set -eu; \
		npm_version="$$( $(NPM) --version )"; \
		npm_major="$${npm_version%%.*}"; \
		case "$$npm_major" in \
			''|*[!0-9]*) \
				printf 'error: web-lock-check could not parse npm version %s\n' \
					"$$npm_version" >&2; \
				exit 1 ;; \
		esac; \
		if [ "$$npm_major" -lt 10 ]; then \
			printf '%s\n' \
				"error: web-lock-check requires npm >= 10; resolved npm version $$npm_version may remove node_modules under --dry-run" >&2; \
			exit 1; \
		fi
	cd web && $(NPM) ci --dry-run --ignore-scripts

.PHONY: web-check
web-check: web-launcher ## Run frontend check, vitest, and production build.
	# vitest (npm test == `vitest run`) gates here so the pre-push / ci-linux
	# path covers the frontend unit tests: CI runs the make ci-* targets, so
	# anything absent here is ungated. The `web-launcher` prerequisite builds
	# the launcher bundle so the pre-push / release cargo build embeds a real
	# launcher.
	#
	# The web-launcher prerequisite only BUILDS the launcher (vite build), which
	# misses type errors + unit regressions, so gate its svelte-check + vitest
	# here too (it already ran `npm install`). @chan/profile builds in
	# gateway-spa, which runs vite build alone, so its check + test belong here
	# for the same reason. Gate web-shared directly too: package-level tests can
	# cover command-deck behavior without relying on an importing SPA to do so.
	# @chan/ghostty-web-ng's check type-checks chan's libghostty-vt binding in
	# its vt/ and the widget sources lib/index.ts reaches, under the app's
	# rules. Its tests cover the binding, input handler and viewport behavior;
	# the workspace app's suite tests the app's adapters over the binding.
	cd web && $(NPM) run check -w @chan/web-shared && $(NPM) run test -w @chan/web-shared \
		&& $(NPM) run check -w @chan/ghostty-web-ng && $(NPM) run test -w @chan/ghostty-web-ng \
		&& $(NPM) run check -w @chan/launcher && $(NPM) run test -w @chan/launcher \
		&& $(NPM) run check -w @chan/workspace-app && $(NPM) run test -w @chan/workspace-app \
		&& $(NPM) run check -w @chan/profile && $(NPM) run test -w @chan/profile \
		&& $(NPM) run build -w @chan/workspace-app
	test -f web/dist/index.html
	@date -u '+%Y-%m-%dT%H:%M:%SZ' > "$(WEB_BUILD_STAMP)"

.PHONY: shortcuts-check
shortcuts-check: $(WEB_DEPS_PREREQ) ## Verify chan serve's keybinding table matches shortcuts.ts.
	# KEYBINDINGS_TABLE is generated from shortcuts.ts and pasted into the
	# Rust const by hand, so a chord change in the TS silently leaves `chan serve
	# --help` lying. Diff the generator's output against the const. Lives on
	# the web side because the generator needs node, which the Rust jobs do
	# not guarantee.
	python3 scripts/check-shortcuts-help.py

.PHONY: file-classes-check
file-classes-check: $(WEB_DEPS_PREREQ) ## Verify the frontend path classifier mirrors chan-workspace's.
	# chan-workspace's classify_ext and classify_basename decide a file's wire
	# kind; the workspace app classifies a bare path with the sets in
	# state/fileTypes.ts, which every file-kind surface reads. Neither side
	# sees the other, so compile the frontend module and diff its sets against
	# the Rust match arms. Lives on the web side for the same reason as
	# shortcuts-check: the generator needs node.
	python3 scripts/check-file-classes.py

.PHONY: web-marketing-check
web-marketing-check: $(WEB_DEPS_PREREQ) ## Run marketing site checks.
	cd web && $(NPM) run check -w @chan/marketing

.PHONY: wireguard-enrollment-test
wireguard-enrollment-test: ## Run the Linux desktop WireGuard enrollment helper tests.
	$(LINUX_ONLY)
	node --test scripts/e2e/stub-identity.test.mjs \
		scripts/e2e/wireguard-enrollment-oracle.test.mjs \
		scripts/e2e/desktop-wireguard-enrollment.test.mjs

.PHONY: e2e-check
e2e-check: ## Check e2e syntax and, on Linux, the WireGuard enrollment helpers.
	# scripts/e2e produces nothing but a verdict and desktop/src ships in
	# every desktop release, yet no cargo or npm target reads either, so a
	# syntax error in them surfaces as a broken run instead of a failed
	# gate. Same `node --check` web-marketing-check runs over the marketing
	# scripts. The driver is Python because this target runs on the Windows
	# runner too, and it fails when a pattern matches nothing.
	$(PYTHON) scripts/check-e2e-syntax.py
ifeq ($(UNAME_S),Linux)
	node --test scripts/e2e/is-main.test.mjs
	$(MAKE) wireguard-enrollment-test
endif

.PHONY: models
models: ## Pre-fetch the optional embedded search model.
	$(CARGO) run --release -p fetch-models

.PHONY: build-release
build-release: models web ## Build chan with the embedded search model.
	$(CARGO) build --release --features embed-model -p chan

.PHONY: test
test: ## Run Rust tests.
	$(CARGO) test --workspace

.PHONY: lint
lint: ## Run Rust formatting and clippy checks.
	$(CARGO) fmt --check
	$(CARGO) clippy --all-targets -- -D warnings

.PHONY: hooks
hooks: ## Install the git pre-push hook.
	./scripts/install-hooks

.PHONY: install
install: chan ## Install chan under PREFIX/bin.
	install -d $(PREFIX)/bin
	install -m 755 $(BIN) $(PREFIX)/bin/chan
	@echo "installed to $(PREFIX)/bin/chan"
	@case ":$$PATH:" in *":$(PREFIX)/bin:"*) ;; \
		*) echo "note: $(PREFIX)/bin is not in PATH; add it to your shell rc";; \
	esac

.PHONY: uninstall
uninstall: ## Remove chan from PREFIX/bin.
	rm -f $(PREFIX)/bin/chan
	@echo "removed $(PREFIX)/bin/chan"

.PHONY: clean
clean: ## Remove local build outputs, node_modules and .build-tools (root, web, gateway, desktop).
	$(CARGO) clean
	rm -rf web/dist web/node_modules web/pkg
	rm -rf web-launcher/dist web-launcher/node_modules
	rm -f $(WEB_BUILD_STAMP) $(LAUNCHER_BUILD_STAMP)
	# gateway/ is its own cargo workspace: root `cargo clean` never
	# touches gateway/target. The gateway frontend lives in the ./web
	# npm workspace; its rust-embed SPA dist is written under gateway/.
	cd gateway && $(CARGO) clean
	rm -rf gateway/crates/identity/web/dist
	# These node_modules trees are leftovers of the gateway's former npm root.
	rm -rf gateway/node_modules gateway/crates/*/web/node_modules
	# Desktop owns its extras (downloaded sidecar binaries); same
	# delegation as the chan-desktop / desktop-dev build targets.
	$(MAKE) -C desktop clean
	# Build tools stay outside target/ for CI's cache; clean is a local reset.
	rm -rf .build-tools

.PHONY: dev
dev: chan ## Run chan serve against /tmp/chan-dev with no token.
	$(BIN) serve /tmp/chan-dev --no-token

.PHONY: all build rpm
all: chan
build: chan
rpm: linux-rpm
