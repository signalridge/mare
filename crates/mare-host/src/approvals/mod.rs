//! Approvals that cross a boundary: a sub-agent's approvals answered by the parent, network
//! approvals for sandboxed processes, and the rules shared with or proposed by sub-agents.

mod approval_queue;
mod child;
pub(crate) mod child_events;
mod net;
pub(crate) mod permission_grants;
pub(crate) mod proposed_rule;
pub(crate) mod shared_rule;
