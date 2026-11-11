//! Feature suites. Unix-only suites gate themselves with `#![cfg(unix)]`; the Windows sandbox
//! suite with `#![cfg(windows)]`.

mod agent;
mod cli;
mod commands;
mod compaction;
mod config;
mod context;
mod copy;
mod deny_read;
mod firstrun;
mod frontends;
mod kernel;
mod live;
mod login;
mod mcp;
mod net;
mod operability;
mod packages;
mod peers;
mod permissions;
mod plugins;
mod policy;
mod process;
mod providers;
mod readiness;
mod render;
mod sandbox;
mod session;
mod status;
mod subagents;
mod tools;
mod trust;
mod tui;
mod tui_pty;
mod win_process;
mod win_sandbox;
