//! The controller's side: start a launcher, talk to its executor, share it process-wide.

mod conn;
mod error;
mod fs;
mod launch;
mod launcher;
mod process;
mod registry;

pub use conn::Connection;
pub use error::{EnvCode, ExecError};
pub use fs::WriteTargetOptions;
pub use launch::{Launch, SandboxMode};
pub use process::{ProcessEvent, ProcessSpec, RemoteProcess};
pub use registry::{Handle, Status, StatusKind, connect};
