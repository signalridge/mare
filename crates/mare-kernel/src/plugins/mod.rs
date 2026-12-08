//! Plugin definitions and their life: evaluation, the same-name override rule, dependency
//! order, apply / dispose and hot reload.

mod definitions;
pub(crate) mod inject_cycle;
mod lifecycle;
pub(crate) mod overrides;
pub(crate) mod prims;
pub(crate) mod reload;
pub(crate) mod rows;
pub(crate) mod stalls;
pub(crate) mod tree;

#[cfg(test)]
mod acceptance_tests;
