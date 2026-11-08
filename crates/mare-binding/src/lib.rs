//! Primitives exposed to Lua as `mare.*` (Yazi `yazi-binding` style). Each module installs
//! itself into the `mare` table; `mare-plugin` assembles the runtime.

pub mod codec;
pub mod exec_ctx;
pub mod fs;
pub mod headtail;
pub mod http;
pub mod image;
pub mod job;
pub mod net_unix;
pub mod netauth;
pub mod netproxy;
pub mod ossandbox;
pub mod peers;
pub mod platform;
pub mod proc;
pub mod pty;
pub mod ptybridge;
pub mod sandbox;
pub mod shell;
pub mod shellparse;
pub mod store;
pub mod task;
pub mod text;
pub mod ui;
pub mod winsandbox;
pub mod winsandbox_user;
pub mod workspace;
