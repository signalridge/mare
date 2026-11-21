//! Shared building blocks for mare crates: paths, styled text, the UI protocol, Lua helpers.

pub mod ansi;
pub mod artifact;
pub mod authority;

pub use artifact::ARTIFACTS;
pub mod bindings;
pub mod cancel;
pub mod carry;
pub mod config_schema;
pub mod errors;
pub mod exec_ctx;
pub mod flags;
pub mod git;
pub mod keymap_contexts;
pub mod logfile;
pub mod lua;
pub mod lua_error;
pub mod markdown;
pub mod once;
pub mod paths;
pub mod private;
pub mod profile;
pub mod project;
pub mod redact;
pub mod schema;
pub mod schema_redaction;
pub mod session_barrier;
pub mod style;
pub mod trusted_callers;
pub mod txn_scope;
pub mod ui;
pub mod wire_projection;

pub mod image_resource;
pub mod layout;

/// Plugin definition table field for declarative static web assets (`SPEC §5.13.1`).
pub const WEB_ASSETS_DEF_FIELD: &str = "web";
