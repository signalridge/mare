//! Primitives exposed to Lua as `mare.*` (Yazi `yazi-binding` style). Each module installs
//! itself into the `mare` table; `mare-plugin` assembles the runtime.

pub mod activity;
pub mod approval;
pub mod artifacts;
pub mod blocking;
pub mod cacerts;
pub mod clipboard;
pub mod codec;
pub mod danger;
pub mod exec_ctx;
pub mod exec_gate;
pub mod exec_lifetime;
pub mod exec_server;
pub mod fileindex;
pub mod filelock;
pub mod fs;
mod hash;
pub mod headtail;
pub mod http;
mod http_record;
pub mod http_serve;
mod human_wait;
pub mod image;
pub mod job;
pub mod mcp;
pub mod net_unix;
pub mod netauth;
pub mod netproxy;
pub mod os_languages;
pub mod ossandbox;
pub mod outdecode;
pub mod peer_client;
pub mod peers;
pub mod pgroups;
pub mod platform;
pub mod proc;
pub mod projection;
pub mod proxyenv;
pub mod pty;
pub mod ptybridge;
mod realpath;
mod relpath;
pub mod sandbox;
mod session_filters;
mod session_lineage;
mod session_query;
mod session_surface;
pub mod shell;
pub mod shell_background;
pub mod shellparse;
pub mod snapshot;
pub mod spill;
pub mod sse;
pub mod state_namespace;
pub mod statefile;
pub mod stopping;
pub mod store;
pub mod streaming;
pub mod subenv;
pub mod target;
pub mod task;
pub mod text;
pub mod time;
pub mod trees;
pub mod ui;
mod ui_node;
mod ui_questions;
mod ui_select;
pub mod ui_wire;
pub mod update;
pub mod winsandbox;
pub mod workspace;
pub mod ws;
mod ws_dial;
pub mod yaml;

pub use artifacts::ARTIFACTS;
pub use ossandbox::{deny_read, read_mask};
pub use winsandbox::enhanced as winsandbox_user;

mod ui_image_resource;

/// Eagerly triggers `UserData::register` for public `mare-binding` `UserData` types so
/// parity tests can inspect the runtime registration manifest without creating live handles.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn register_public_userdata(lua: &mlua::Lua) -> mlua::Result<()> {
    use mare_shared::lua::reg::register_userdata;
    codec::register_userdata(lua)?;
    filelock::register_userdata(lua)?;
    fs::register_userdata(lua)?;
    http_serve::register_userdata(lua)?;
    mcp::register_userdata(lua)?;
    proc::register_userdata(lua)?;
    projection::register_userdata(lua)?;
    sandbox::register_userdata(lua)?;
    store::register_userdata(lua)?;
    streaming::register_userdata(lua)?;
    register_userdata::<approval::SnapshotLease>(lua)?;
    register_userdata::<fileindex::LuaIndex>(lua)?;
    register_userdata::<http::Response>(lua)?;
    register_userdata::<job::Job>(lua)?;
    register_userdata::<net_unix::UnixConn>(lua)?;
    register_userdata::<net_unix::UnixServer>(lua)?;
    register_userdata::<peer_client::PeerClient>(lua)?;
    register_userdata::<pty::Pty>(lua)?;
    register_userdata::<target::Target>(lua)?;
    target::register_public_remote_api(lua)?;
    register_userdata::<task::Sender>(lua)?;
    register_userdata::<task::Receiver>(lua)?;
    register_userdata::<task::BoundedSender>(lua)?;
    register_userdata::<text::Regex>(lua)?;
    register_userdata::<ui_select::SelectHandle>(lua)?;
    register_userdata::<ws::Ws>(lua)?;
    Ok(())
}

#[cfg(test)]
mod test_home {
    pub(crate) fn assert_xdg(root: &std::path::Path) {
        for (name, directory) in [
            ("XDG_STATE_HOME", "xdg-state"),
            ("XDG_CONFIG_HOME", "xdg-config"),
            ("XDG_DATA_HOME", "xdg-data"),
            ("XDG_CACHE_HOME", "xdg-cache"),
        ] {
            assert_eq!(std::env::var_os(name).map(std::path::PathBuf::from), Some(root.join(directory)), "{name}");
        }
    }
}
