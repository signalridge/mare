//! JSON exports live on the existing service entry, never on a parallel RPC registry.
//!
//! This file only wires the submodules together and keeps the `service_rpc::*` paths:
//! `registration` (registration slots and their lifecycle), `export_call` (the JSON export call
//! path and caller access), `exports` (contract-derived adapters and Lua guards) and `callbacks`
//! (JSON-implemented contract callbacks).

// Named here so the submodules' `super::contracts` / `super::service_error` paths resolve.
use super::{contracts, service_error};

mod callbacks;
mod export_call;
mod exports;
mod registration;
#[cfg(test)]
mod tests;

pub use super::contracts::SERVICE_SCHEMA_MAX_BYTES;
pub use super::service_error::{ErrorValue, ServiceCallError, internal as internal_error};
pub use callbacks::CallbackChannel;
pub use export_call::{
    CallerAccess, CallerAuthorizer, CallerPathAuthorizer, ProviderReloadGuard, allow_provider_reload,
    current_export_caller, is_direct_host_export_call, mark_host_service_call_committed, mark_service_call_committed,
};
pub(crate) use exports::{ServiceExports, parse_options};
pub(crate) use registration::RegistrationSlot;
pub use registration::{PendingRegistration, next_registration_id, release_disposer};
