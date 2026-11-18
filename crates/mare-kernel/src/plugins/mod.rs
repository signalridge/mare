//! Plugin definitions and their life: evaluation, the same-name override rule, dependency
//! order, apply / dispose, hot reload, and the `ctx` userdata a plugin works through.

pub(crate) mod ctx_api;
mod definitions;
mod lifecycle;
pub(crate) mod overrides;
pub(crate) mod prims;
pub(crate) mod provide_check;
pub(crate) mod reload;
pub(crate) mod rows;
mod startup;
pub use startup::ESSENTIAL_SERVICES;
pub(crate) mod tree;
