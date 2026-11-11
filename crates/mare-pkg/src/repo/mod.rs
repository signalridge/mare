//! One package checkout: git operations (`checkout`), the content hash (`hash`), the manifest
//! (`manifest`) and the move out of the old name-only layout (`legacy`).

pub(crate) mod checkout;
pub(crate) mod hash;
pub(crate) mod legacy;
pub(super) mod manifest;
