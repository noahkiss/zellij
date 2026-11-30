pub mod agent_relaunch;
pub mod attention;
pub mod config_span;
pub mod consts;
pub mod data;
pub mod desktop_integration;
pub mod distribution;
pub mod envs;
pub mod errors;
pub mod focus_wait;
pub mod graphemes;
pub mod shared;
pub mod structured_render;

// golden JSON key sets from a released build, for the tests
#[cfg(test)]
mod golden_json_keys;

pub mod ipc; // Requires interprocess
#[cfg(not(target_family = "wasm"))]
pub mod logging; // Requires log4rs
#[cfg(not(target_family = "wasm"))]
pub mod nested_session;
#[cfg(not(target_family = "wasm"))]
pub mod pane_mirror;
#[cfg(windows)]
pub mod pipe_access;
#[cfg(windows)]
pub mod pipe_pairs;
#[cfg(not(target_family = "wasm"))]
pub mod relaunch_request;
#[cfg(all(not(target_family = "wasm"), feature = "web_server_capability"))]
#[cfg(not(target_family = "wasm"))]
pub mod sessions;
#[cfg(all(not(target_family = "wasm"), feature = "web_server_capability"))]
pub mod web_authentication_tokens;
#[cfg(all(not(target_family = "wasm"), feature = "web_server_capability"))]
pub mod web_server_commands;
#[cfg(all(not(target_family = "wasm"), feature = "web_server_capability"))]
pub mod web_server_contract;

// TODO(hartan): Remove this re-export for the next minor release.
pub use ::prost;

// Vendored libraries
pub mod vendored;
