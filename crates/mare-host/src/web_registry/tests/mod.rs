//! Unit tests for the web registry, grouped by concern; shared fixtures live here.

use super::*;

// Names the tests used through the single-file module's imports before the split.
use std::path::Path;

use mlua::Lua;
use sha2::{Digest, Sha256};

use mare_kernel::Kernel;
use mare_shared::web_panel::MAX_PANELS_PER_PLUGIN;

use crate::web_assets::index_dist_dir_unmanifested;

mod assets;
mod declarative;
mod panel_access;
mod registry;
mod runtime_panels;

fn panel_spec(
    panel_id: &str,
    title: &str,
    slot: &str,
    entry: &str,
    order: i32,
    requires_services: Vec<mare_shared::web_panel::PanelServiceRequirement>,
) -> PanelSpecV1 {
    PanelSpecV1 {
        panel_id: panel_id.to_string(),
        title: title.to_string(),
        icon: Some("puzzle".to_string()),
        slot: slot.to_string(),
        entry: entry.to_string(),
        scope: mare_shared::web_panel::PanelScope::Session,
        requires_services,
        order,
    }
}
