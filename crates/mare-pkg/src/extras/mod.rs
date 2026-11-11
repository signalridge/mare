//! Extras (SPEC §3.3 part 3.5, after LazyVim): `extras.json` (`state`), the catalog
//! repositories (`catalog`) and which extras are enabled or recommended (`enabled`).

pub(crate) mod catalog;
pub(crate) mod enabled;
pub(super) mod state;
