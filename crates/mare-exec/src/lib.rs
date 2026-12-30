//! The mare exec protocol: how one mare drives file and command operations on another machine.
//!
//! The controller starts a launcher (`ssh`, `docker exec`, a plain command) whose stdin and
//! stdout reach a `mare exec-server --stdio` process, the executor. [`protocol`] holds the wire
//! types, [`codec`] the newline-delimited JSON-RPC 2.0 framing both sides share, and [`client`]
//! the controller's side: one connection, its file and process calls, and the process-wide
//! registry that shares one executor between every Lua VM. The executor's side lives in
//! `mare-binding` (`exec_server`), next to the file and process code it serves.
//!
//! No Lua here, and no dependency on the crates that have it. The protocol is documented in
//! `docs/subsystems/remote-exec.md`.

pub mod client;
pub mod codec;
pub mod protocol;
