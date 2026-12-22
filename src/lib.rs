//! netwatcher: keeps a computer on the Wi-Fi access point ("radio") that actually works best,
//! works out whether the radio, the network or the card is at fault when the Wi-Fi breaks, and
//! acts on that.
//!
//! The crate is split into an OS-free core and one module per operating system:
//! - `engine`: every decision, written against the traits in `platform`;
//! - `config`, `logger`, `clock`, `db`, `state`, `command`, `types`: shared foundations;
//! - `linux`, `macos`, `windows`: the real implementations of the platform traits;
//! - `service`: installing and removing the boot service;
//! - `cli`: the `netwatcher` command.

pub mod cli;
pub mod clock;
pub mod command;
pub mod config;
pub mod db;
pub mod engine;
#[cfg(target_os = "linux")]
pub mod linux;
pub mod logger;
#[cfg(target_os = "macos")]
pub mod macos;
pub mod macos_util;
pub mod platform;
pub mod service;
pub mod speedtest;
pub mod state;
pub mod types;
#[cfg(unix)]
pub mod unix_icmp;
#[cfg(windows)]
pub mod windows;
pub mod windows_util;
