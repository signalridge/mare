//! The effective package set: enabled specs in load order (`specs`), what keeps them from
//! loading (`health`), what they ship besides plugins (`contents`) and which `plugins/`
//! entries are plugins (`entries`).

pub(super) mod contents;
pub(super) mod entries;
pub(crate) mod health;
pub(crate) mod specs;
