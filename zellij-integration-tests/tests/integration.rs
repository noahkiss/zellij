//! The whole-app integration tests, linked as one test binary.
//!
//! Each file in this directory is a module here, not its own binary: one binary links once
//! instead of once per file. `desktop_app.rs` stays a separate binary; it needs an X server.
//! A new test file must get a `mod` line below; `every_test_file_is_a_module` fails until it does.

mod about_pane;
mod app;
mod app_notifications;
mod app_panel;
mod app_wiring;
mod attach_parity;
mod attention;
mod attention_sessions;
mod bar_mouse;
mod basic;
mod cli;
mod clients;
mod close_confirmation;
mod cold_attach;
mod config_editors;
mod config_saving;
mod context_menu;
mod copy_key;
mod distribution;
mod draw_floating_pane;
mod events;
mod focus_last_pane;
mod grapheme_clusters;
mod hidden_bars;
mod horizontal_stack_list;
mod inbox_keys;
mod inbox_live_view;
mod initial_command;
mod input_fragmentation;
mod keybind_presets;
mod kitty_graphics;
mod launch_or_focus_plugin;
mod misc;
mod modes;
mod mouse;
mod mouse_bindings;
mod nested_fullscreen;
mod nested_guest_modal;
mod nested_hardening;
mod nested_hint_reporting;
mod nested_session_handling_config;
mod nested_sessions;
mod nested_status_hints;
mod no_focus;
mod no_ui_fullscreen;
mod origin_pane_id;
mod osc133_navigation;
mod osc133_selection;
mod osc7_forwarding;
mod pane_mirror;
mod panes;
mod paste_read;
mod plugin_permissions;
mod plugin_prompt;
mod plugins;
mod prompt;
mod render_cadence;
mod rendering_width;
mod resize;
mod resurrection;
mod run_in_background;
mod scroll;
mod search;
mod session;
mod session_manager_layout;
mod session_manager_windows;
mod session_rename;
mod session_suggestions;
mod sessions_live_view;
mod set_pane_frame_style;
mod settings;
mod setup_screen;
mod single_pane_tab_title;
mod stacked_pane_list;
mod startup_host_query;
mod tab_switch_after_background_stack;
mod tabs;
mod theme_actions;
mod title_frame_hints;
mod title_frame_mouse;
mod title_frame_scroll;
mod web_structured_client;
mod window_client;
mod window_layout;

#[test]
fn every_test_file_is_a_module() {
    let listed: Vec<&str> = include_str!("integration.rs")
        .lines()
        .filter_map(|line| line.strip_prefix("mod ")?.strip_suffix(';'))
        .collect();
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/tests");
    let mut missing: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|entry| {
            let name = entry.unwrap().file_name().into_string().unwrap();
            let module = name.strip_suffix(".rs")?.to_owned();
            (module != "integration" && module != "desktop_app").then_some(module)
        })
        .filter(|module| !listed.contains(&module.as_str()))
        .collect();
    missing.sort();
    assert!(
        missing.is_empty(),
        "add these test files to tests/integration.rs: {missing:?}"
    );
}
