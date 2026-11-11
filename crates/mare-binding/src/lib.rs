//! Primitives exposed to Lua as `mare.*` (Yazi `yazi-binding` style). Each module installs
//! itself into the `mare` table; `mare-plugin` assembles the runtime.

pub mod clipboard;
pub mod codec;
pub mod crashguard;
pub mod danger;
pub mod exec_ctx;
pub mod fileindex;
pub mod filelock;
pub mod fs;
pub mod headtail;
pub mod http;
pub mod image;
pub mod job;
pub mod mcp;
pub mod net_unix;
pub mod netauth;
pub mod netproxy;
pub mod ossandbox;
pub mod outdecode;
pub mod peers;
pub mod pgroups;
pub mod platform;
pub mod proc;
pub mod proxyenv;
pub mod pty;
pub mod ptybridge;
mod realpath;
pub mod sandbox;
pub mod shell;
pub mod shellparse;
pub mod snapshot;
pub mod sse;
pub mod statefile;
pub mod stopping;
pub mod store;
pub mod subenv;
pub mod task;
pub mod text;
pub mod ui;
mod ui_select;
pub mod winsandbox;
pub mod workspace;
pub mod ws;
pub mod yaml;

pub use ossandbox::{deny_read, read_mask};
pub use winsandbox::enhanced as winsandbox_user;
