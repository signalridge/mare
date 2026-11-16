//! The configuration: evaluating its six layers, re-running it for a reload, and the runtime
//! surface installed after startup.

pub(crate) mod eval;
mod reevaluate;
mod runtime;
mod txn;
