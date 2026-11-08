//! Primitives exposed to Lua as `mare.*` (Yazi `yazi-binding` style). Each module installs
//! itself into the `mare` table; `mare-plugin` assembles the runtime.

pub mod codec;
pub mod fs;
pub mod http;
pub mod image;
pub mod proc;
pub mod pty;
pub mod sandbox;
pub mod store;
pub mod task;
pub mod text;
pub mod ui;
pub mod workspace;
