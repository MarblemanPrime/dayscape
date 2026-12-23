#![forbid(unsafe_code)]

pub mod api;
pub mod config;
pub mod daemon;
pub mod storage;
pub mod tray;
#[cfg(feature = "gui")]
pub mod ui;
pub mod wallpaper;
