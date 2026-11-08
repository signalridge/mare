//! Feature suites. Unix-only suites gate themselves with `#![cfg(unix)]`; the Windows sandbox
//! suite with `#![cfg(windows)]`.

mod agent;
mod compaction;
mod config;
mod copy;
mod firstrun;
mod frontends;
mod kernel;
mod live;
mod net;
mod packages;
mod peers;
mod permissions;
mod plugins;
mod policy;
mod process;
mod providers;
mod render;
mod sandbox;
mod session;
mod status;
mod tools;
mod trust;
mod tui;
mod tui_pty;
mod win_sandbox;
