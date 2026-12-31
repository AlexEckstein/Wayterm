//! The GTK4 user interface: the main window, tabs, dialogs, panels and the
//! Settings window (doc 01).

pub mod appearance;
pub mod dialogs;
pub mod format;
pub mod icons;
pub mod main_window;
pub mod panels;
pub mod settings;
pub mod status_bar;
pub mod tabs;
pub mod translucency;
pub mod tray;
pub mod widgets;
pub use main_window::MainWindow;

/// Widget tests: they need an X display (`env -u WAYLAND_DISPLAY
/// GDK_BACKEND=x11 xvfb-run -a cargo test -- --ignored gtk_tests`). GTK
/// binds to the first thread that initializes it, so every widget check in
/// the library runs from this one test.
#[cfg(test)]
mod gtk_tests {
    use gtk4::glib;

    /// Makes GLib warnings and criticals abort until dropped, then puts
    /// the previous mask back. The mask is process-wide and every widget
    /// check shares the process, so a check must not leave it set for
    /// the ones after it.
    pub(super) struct FatalWarnings(glib::ffi::GLogLevelFlags);

    impl FatalWarnings {
        pub(super) fn new() -> Self {
            // SAFETY: plain flag change on the process-wide GLib log mask.
            Self(unsafe {
                glib::ffi::g_log_set_always_fatal(
                    glib::ffi::G_LOG_LEVEL_CRITICAL | glib::ffi::G_LOG_LEVEL_WARNING,
                )
            })
        }
    }

    impl Drop for FatalWarnings {
        fn drop(&mut self) {
            // SAFETY: as in `new`, restoring the mask it replaced.
            unsafe {
                glib::ffi::g_log_set_always_fatal(self.0);
            }
        }
    }

    #[test]
    #[ignore = "needs a display; run under xvfb-run"]
    fn widgets() {
        let _guard = super::tabs::resilience::tests::take_turn();
        gtk4::init().expect("gtk init");
        super::dialogs::auth::gtk_tests::server_text_is_plain_wrapped_and_scrolls();
        super::dialogs::auth::gtk_tests::only_a_servers_dialog_carries_the_note();
        super::dialogs::auth::gtk_tests::answers_are_read_as_typed();
        super::dialogs::session::gtk_tests::tmux_group_entry_follows_name_until_user_edits();
        super::dialogs::session::gtk_tests::jump_picker_and_forward_editor();
        super::dialogs::session::gtk_tests::ok_waits_for_a_usable_jump_host();
        super::dialogs::session::gtk_tests::ok_keeps_a_jump_host_ssh();
        super::dialogs::session::gtk_tests::a_refusal_scrolls_into_view();
        super::dialogs::session::gtk_tests::ok_waits_for_a_readable_resolution();
        super::dialogs::session::gtk_tests::hidden_forward_rows_do_not_hold_ok();
        super::dialogs::session::gtk_tests::a_failed_save_keeps_the_dialog_open();
        super::dialogs::session::gtk_tests::a_fixed_field_drops_its_error();
        super::dialogs::session::gtk_tests::the_port_box_takes_zero();
        super::dialogs::session::gtk_tests::the_auth_method_is_in_the_ssh_group();
        super::dialogs::session::gtk_tests::terminal_overrides_prefill_and_follow_the_type();
        super::dialogs::session::gtk_tests::vnc_says_it_is_not_encrypted();
        super::dialogs::session::gtk_tests::fields_scroll_and_spins_leave_the_wheel();
        super::dialogs::session::gtk_tests::a_saved_secret_shows_and_is_forgotten_on_ok_only();
        super::dialogs::session::gtk_tests::a_refused_passphrase_store_keeps_the_dialog_open();
        super::dialogs::session::gtk_tests::the_keyring_check_may_never_answer();
        super::dialogs::session::key_file_gtk_tests::the_line_follows_the_path();
        super::dialogs::session::key_file_gtk_tests::a_stale_answer_is_dropped();
        super::dialogs::session::key_file_gtk_tests::the_dialog_shows_and_keeps_the_key_file();
        super::dialogs::auth::gtk_tests::a_prompt_belongs_to_the_open_dialog_and_goes_with_it();
        super::dialogs::hostkey::gtk_tests::the_prompts_open_with_no_text_selected();
        super::dialogs::key_setup::gtk_tests::a_session_is_switched_and_its_password_forgotten();
        super::dialogs::key_setup::gtk_tests::without_a_keyring_the_choices_say_so();
        super::dialogs::key_setup::gtk_tests::a_key_to_add_by_hand_is_shown_until_it_signs_in();
        super::dialogs::key_setup::gtk_tests::a_failed_try_can_be_repeated();
        super::dialogs::key_setup::gtk_tests::a_key_may_be_taken_on_trust_and_keys_work_the_pages();
        super::dialogs::key_setup::gtk_tests::the_window_fits_its_page();
        super::dialogs::key_setup::gtk_tests::cancelling_goes_back_and_closing_ends_the_setup();
        super::dialogs::key_setup::gtk_tests::the_action_explains_a_refusal();
        super::dialogs::tunnels::gtk_tests::rows_status_and_toggle();
        super::dialogs::tunnels::gtk_tests::a_gone_dialog_lets_its_status_source_go();
        super::dialogs::tunnels::gtk_tests::a_row_controls_only_the_forward_it_describes();
        super::dialogs::tunnels::gtk_tests::the_box_shows_the_running_forward();
        super::dialogs::tunnels::gtk_tests::untouched_rules_are_saved_as_they_were();
        super::dialogs::tunnels::gtk_tests::a_failed_save_keeps_the_dialog_open();
        super::dialogs::tunnels::gtk_tests::the_action_is_on_only_for_a_stored_ssh_tab();
        super::panels::session_tree::gtk_tests::the_menu_offers_key_login_where_it_can_be_set_up();
        super::panels::session_tree::gtk_tests::context_menu_is_reused_and_parented_cleanly();
        super::panels::session_tree::gtk_tests::rows_nest_expand_and_select();
        super::panels::session_tree::gtk_tests::moving_a_session_keeps_folders_open();
        super::panels::session_tree::gtk_tests::moving_a_folder_refuses_cycles();
        super::panels::session_tree::gtk_tests::a_failed_change_is_shown();
        super::panels::session_tree::gtk_tests::a_failed_load_is_shown();
        super::panels::session_tree::gtk_tests::only_a_drop_below_the_rows_moves_to_the_root();
        super::panels::session_tree::gtk_tests::a_long_name_ellipsizes();
        super::panels::sftp_sidebar::gtk_tests::listing_renders_and_selection_drives_toolbar();
        super::panels::sftp_sidebar::gtk_tests::the_header_menu_picks_the_columns();
        super::panels::sftp_sidebar::gtk_tests::an_opened_file_uploads_each_save();
        super::panels::sftp_sidebar::gtk_tests::opening_again_keeps_an_unsent_save();
        super::panels::sftp_sidebar::gtk_tests::opened_files_survive_a_reconnect();
        super::panels::sftp_sidebar::gtk_tests::a_failed_open_leaves_no_copy();
        super::panels::sftp_sidebar::gtk_tests::follow_checkbox_toggles_following();
        super::panels::sftp_sidebar::gtk_tests::a_local_sidebar_browses_this_machines_files();
        super::panels::sftp_sidebar::gtk_tests::detaching_mid_transfer_ends_the_task();
        super::panels::sftp_sidebar::gtk_tests::the_progress_row_shows_only_while_transferring();
        super::panels::sftp_sidebar::gtk_tests::an_operation_stays_in_the_directory_it_was_started_in();
        super::panels::sftp_sidebar::gtk_tests::one_transfer_at_a_time_writes_a_file();
        super::panels::sftp_sidebar::gtk_tests::a_listing_leaves_a_typed_path_alone();
        super::panels::sftp_sidebar::gtk_tests::an_unedited_name_is_not_renamed();
        super::panels::sftp_sidebar::gtk_tests::a_jumped_tab_keeps_its_notice();
        super::panels::sftp_sidebar::gtk_tests::one_file_has_one_copy_however_it_is_spelled();
        super::panels::sftp_sidebar::gtk_tests::the_server_says_where_relative_paths_start();
        super::panels::sftp_sidebar::gtk_tests::a_copy_that_cannot_be_watched_is_kept();
        super::panels::sftp_sidebar::gtk_tests::finished_transfers_share_a_listing();
        super::panels::sftp_sidebar::gtk_tests::cancel_stops_the_transfer_the_bar_names();
        super::panels::sftp_sidebar::gtk_tests::a_dropped_sidebar_is_freed();
        super::status_bar::gtk_tests::segments_follow_the_state_with_tooltips();
        super::status_bar::gtk_tests::hidden_items_are_not_shown();
        super::status_bar::gtk_tests::no_setting_hides_the_unencrypted_mark();
        super::panels::side_dock::gtk_tests::icon_tabs_switch_the_panel();
        super::panels::side_dock::gtk_tests::the_panel_is_as_wide_as_its_page();
        super::panels::side_dock::gtk_tests::sftp_panel_follows_the_current_tab();
        super::panels::side_dock::gtk_tests::hiding_the_panel_focuses_the_current_tab();
        super::dialogs::host_picker::gtk_tests::picker_opens_the_selected_host();
        super::panels::macro_editor::gtk_tests::editor_rows_follow_the_draft();
        super::panels::macro_editor::gtk_tests::pauses_ignore_the_wheel();
        super::panels::macros_panel::gtk_tests::panel_lists_macros_and_needs_a_terminal();
        super::panels::macros_panel::gtk_tests::panel_records_and_plays_through_the_terminal();
        super::panels::macros_panel::gtk_tests::recording_leaves_out_terminal_replies();
        super::panels::macros_panel::gtk_tests::playing_moves_the_focus_to_the_terminal();
        super::panels::macros_panel::gtk_tests::a_macro_that_cannot_be_saved_stays_in_the_editor();
        super::icons::gtk_tests::custom_svg_resolves_and_picker_round_trips();
        super::icons::gtk_tests::an_icon_imported_during_the_run_is_found();
        super::dialogs::folder::gtk_tests::edit_folder_prefills_name_and_icon();
        super::settings::gtk_tests::pages_and_general_switches();
        super::settings::gtk_tests::settings_opens_once();
        super::settings::general::gtk_tests::clear_reminders_follows_the_rows();
        super::settings::general::gtk_tests::closing_the_window_frees_the_page();
        super::settings::customize::gtk_tests::closing_the_window_frees_the_page();
        super::settings::about::gtk_tests::closing_the_window_frees_the_page();
        super::settings::backup::gtk_tests::a_long_warning_list_keeps_the_dialog_small();
        super::settings::backup::gtk_tests::closing_the_window_frees_the_page();
        super::settings::credentials::gtk_tests::only_the_newest_bitwarden_check_is_shown();
        super::settings::credentials::gtk_tests::closing_the_window_frees_the_page();
        super::settings::credentials::saved::gtk_tests::the_table_changes_and_forgets();
        super::settings::credentials::saved::gtk_tests::a_change_needs_the_secret_typed_twice();
        super::settings::credentials::saved::gtk_tests::a_pending_scroll_goes_with_the_window();
        super::settings::hotkeys::gtk_tests::override_moves_the_chord_to_the_captured_action();
        super::settings::hotkeys::gtk_tests::reset_asks_before_taking_a_default_back();
        super::settings::hotkeys::gtk_tests::capture_waits_past_a_modifier_of_the_layout();
        super::settings::hotkeys::gtk_tests::capture_says_why_a_key_cannot_be_used();
        super::settings::hotkeys::gtk_tests::a_failed_save_is_reported();
        super::settings::hotkeys::gtk_tests::closing_the_window_frees_the_page();
        crate::terminal::vte::gtk_tests::a_flood_of_queries_does_not_pile_up_replies();
        super::tabs::gtk_tests::terminal_notifications_reach_the_desktop_hook();
        super::tabs::gtk_tests::focusing_a_tab_moves_focus_to_its_terminal();
        super::tabs::gtk_tests::reconnect_does_not_steal_focus();
        super::tabs::gtk_tests::closing_a_tab_focuses_the_next_terminal();
        super::tabs::gtk_tests::the_tab_actions_focus_the_terminal();
        super::tabs::terminal_actions::gtk_tests::the_search_box_goes_with_its_terminal();
        super::tabs::gtk_tests::sftp_sidebar_follows_the_shell_directory();
        super::tabs::gtk_tests::a_terminal_tab_keeps_the_shell_directory();
        super::tabs::gtk_tests::a_replaced_terminal_no_longer_reports_to_the_tab();
        super::tabs::gtk_tests::the_connection_ends_with_the_shell();
        super::tabs::gtk_tests::disconnect_ends_the_connection();
        super::tabs::gtk_tests::a_lost_connection_ends_it_without_auto_reconnect();
        super::tabs::gtk_tests::a_dropped_connection_asks_before_reconnecting();
        super::tabs::gtk_tests::a_user_connect_ends_the_reconnect_run();
        super::tabs::gtk_tests::a_failed_or_cancelled_retry_leaves_nothing_to_warn_about();
        super::tabs::gtk_tests::a_refused_redial_reaches_its_run_as_a_refusal();
        super::tabs::gtk_tests::a_reconnect_attempt_reads_as_reconnecting();
        super::tabs::gtk_tests::retry_dials_the_session_as_saved_now();
        super::tabs::gtk_tests::a_reconnect_leaves_tmux_to_one_tab();
        super::tabs::gtk_tests::a_changed_session_type_is_not_connected();
        super::tabs::gtk_tests::a_reconnect_run_connects_the_session_as_saved_now();
        super::tabs::gtk_tests::the_reconnect_question_names_the_saved_session();
        super::tabs::gtk_tests::a_recording_follows_its_tab_across_a_reconnect();
        super::tabs::gtk_tests::a_superseded_attempt_is_cancelled();
        super::tabs::gtk_tests::a_failed_transport_ends_the_connection();
        super::tabs::gtk_tests::a_status_view_leaves_no_terminal_to_act_on();
        super::tabs::gtk_tests::record_and_play_need_a_live_connection();
        super::tabs::gtk_tests::a_playback_ends_with_its_tabs_connection();
        super::tabs::gtk_tests::a_narrow_notice_stacks_its_buttons();
        super::tabs::gtk_tests::closing_a_tab_ends_its_forwards_and_sftp();
        super::tabs::gtk_tests::a_local_shell_tab_connects_and_closes();
        super::tabs::gtk_tests::a_local_shell_tabs_sidebar_follows_its_shell();
        super::tabs::gtk_tests::terminals_follow_the_color_scheme_and_system_theme();
        super::tabs::gtk_tests::terminals_follow_the_font_opacity_and_scrollback_rows();
        super::tabs::gtk_tests::a_scheme_change_keeps_the_selection_color();
        super::tabs::gtk_tests::custom_colors_replace_the_schemes();
        super::appearance::gtk_tests::user_css_reloads_when_its_files_change();
        super::appearance::gtk_tests::the_chrome_follows_the_desktop_preference();
        super::translucency::gtk_tests::a_translucent_terminal_clears_the_window_under_it();
        super::tabs::vnc::gtk_tests::vnc_view_draws_and_routes_input();
        super::tabs::vnc::gtk_tests::a_background_connect_leaves_the_keyboard_alone();
        super::tabs::vnc::gtk_tests::losing_focus_releases_what_is_held();
        super::tabs::vnc::gtk_tests::a_release_carries_the_keysym_of_its_press();
        super::tabs::vnc::gtk_tests::small_scroll_steps_add_up_to_wheel_notches();
        super::tabs::vnc::gtk_tests::a_connected_tab_names_the_host_as_dialed();
        super::tabs::rdp::gtk_tests::the_certificate_dialogs_open_with_no_text_selected();
        super::tabs::rdp::gtk_tests::rdp_embed_builds_and_tracks();
        super::tabs::rdp::gtk_tests::rdp_tabs_track_only_their_own_windows();
        super::tabs::rdp::gtk_tests::rdp_finds_the_desktop_whenever_it_opens();
        super::tabs::rdp::gtk_tests::rdp_desktop_covers_the_area_on_a_scaled_display();
        super::tabs::rdp::gtk_tests::rdp_child_follows_the_area_and_dies_with_the_page();
        super::tabs::rdp::gtk_tests::closing_or_cancelling_an_rdp_tab_cancels_its_attempt();
        super::tabs::rdp::gtk_tests::a_failed_relaunch_says_why_and_keeps_the_choice();
        super::tabs::key_offer::gtk_tests::the_bar_offers_and_leaves_the_keyboard_alone();
        super::tabs::key_offer::gtk_tests::each_answer_is_kept();
        super::tabs::key_offer::gtk_tests::only_a_newly_opened_tab_offers_and_only_once();
        super::tabs::key_offer::gtk_tests::the_bar_ends_with_the_connection();
        super::tabs::key_offer::gtk_tests::a_long_name_leaves_the_buttons_in_a_narrow_tab();
        super::tabs::key_offer::gtk_tests::switching_to_the_tab_never_focuses_the_bar();
        super::tabs::bar::gtk_tests::plus_follows_the_tabs_then_pins_when_they_scroll();
        super::tabs::duplicate::gtk_tests::a_new_tab_takes_tmux_when_no_tab_holds_it();
        super::tabs::restore::gtk_tests::a_restored_tab_keeps_its_name();
        super::tabs::restore::gtk_tests::a_tab_outlasts_an_unreadable_session_row();
        super::tabs::restore::gtk_tests::only_a_given_name_outlives_a_restart();
        super::main_window::gtk_tests::items_reach_the_bar_before_any_switch();
        super::main_window::gtk_tests::the_unencrypted_mark_follows_the_tab();
        super::main_window::gtk_tests::every_shortcut_has_an_action();
        super::main_window::gtk_tests::the_tabs_are_saved_however_the_app_ends();
        crate::app::gtk_tests::a_second_activation_brings_back_the_window();
    }
}
