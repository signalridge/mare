//! Event dispatch: listeners and emit / bail / waterfall, fail-closed policy votes, services,
//! frontend taps and slow-callback timing.

pub(crate) mod bus;
pub(crate) mod contract_prims;
pub mod contracts;
pub(crate) mod events;
pub(crate) mod luals;
pub(crate) mod policy;
pub(crate) mod policy_prims;
pub(crate) mod remote;
pub(crate) mod runtime_fields;
pub(crate) mod service_error;
pub(crate) mod service_rpc;
pub(crate) mod services;
pub(crate) mod tap;
pub(crate) mod timing;
