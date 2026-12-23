#[cfg(not(unix))]
compile_error!("tui-rex supports Linux and macOS only");

pub mod clipboard;
pub mod commands;
pub mod config;
pub mod input;
pub mod rex;
pub mod settings;
pub mod state_store;
pub mod ui;
