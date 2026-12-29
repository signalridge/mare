//! What an ACP client can configure on a session: the permission presets, projected as ACP session
//! modes and as the `mode` option, and the `model` and `reasoning_effort` selectors. The
//! `permissions` and `llm` services own the values; this file only reads and applies them.

use std::collections::BTreeMap;

use agent_client_protocol::v1::schema::{
    SessionConfigOption, SessionConfigOptionCategory, SessionConfigOptionValue, SessionConfigSelectGroup,
    SessionConfigSelectOption, SessionConfigSelectOptions, SessionMode, SessionModeState,
};
use mare_host::Host;
use serde_json::{Value as J, json};

use crate::rpc::call_service;

/// The config option id under which the permission modes are also offered.
pub(super) const MODE_OPTION: &str = "mode";

/// One reading of a session's configurable state. `modes` and the `mode` option come from the same
/// read, so they never disagree.
pub(super) struct SessionConfig {
    pub(super) options: Vec<SessionConfigOption>,
    /// `None` when no plugin provides the `permissions` service.
    pub(super) modes: Option<SessionModeState>,
}

/// Read the session's current [`SessionConfig`].
pub(super) async fn snapshot(host: &Host) -> SessionConfig {
    let modes = permission_modes(host).await.map(|modes| modes.state);
    let mut options: Vec<SessionConfigOption> = modes.iter().map(mode_option).collect();
    options.extend(llm_options(host).await);
    SessionConfig { options, modes }
}

struct PermissionModes {
    state: SessionModeState,
    /// Presets left out because the folder is untrusted.
    above_trust: Vec<String>,
}

/// The permission presets as session modes: those the folder's trust allows, plus the current one.
async fn permission_modes(host: &Host) -> Option<PermissionModes> {
    let current = call_service(host, "permissions", "preset", vec![]).await.ok()?.as_str()?.to_string();
    let presets = call_service(host, "permissions", "list", vec![]).await.ok()?;
    let mut offered = Vec::new();
    let mut above_trust = Vec::new();
    for preset in presets["data"].as_array()? {
        let Some(name) = preset["name"].as_str() else { continue };
        if preset["above_trust"] == true && name != current {
            above_trust.push(name.to_string());
            continue;
        }
        let desc = preset["desc"].as_str().map(str::to_string);
        offered.push(SessionMode::new(name.to_string(), name).description(desc));
    }
    if !offered.iter().any(|mode| mode.id.0.as_ref() == current) {
        // `custom` (the enforced sandbox matches no preset) or `off` (it could not be applied)
        let desc = (current == "custom").then(|| "not a preset".to_string());
        offered.push(SessionMode::new(current.clone(), current.clone()).description(desc));
    }
    Some(PermissionModes { state: SessionModeState::new(current, offered), above_trust })
}

fn mode_option(modes: &SessionModeState) -> SessionConfigOption {
    let entries: Vec<SessionConfigSelectOption> = modes
        .available_modes
        .iter()
        .map(|mode| {
            SessionConfigSelectOption::new(mode.id.to_string(), mode.name.clone()).description(mode.description.clone())
        })
        .collect();
    SessionConfigOption::select(
        MODE_OPTION,
        "Permissions",
        modes.current_mode_id.to_string(),
        SessionConfigSelectOptions::Ungrouped(entries),
    )
    .category(SessionConfigOptionCategory::Mode)
}

/// Switch the permission preset. The client's pick is the user's explicit choice, so there is no
/// second confirmation; what an untrusted folder may not use is not offered and is refused here.
async fn set_mode(host: &Host, mode: String) -> Result<(), String> {
    let Some(PermissionModes { state, above_trust }) = permission_modes(host).await else {
        return Err(format!("unknown session config option: {MODE_OPTION}"));
    };
    if state.current_mode_id.0.as_ref() == mode {
        // applying a preset again would drop the session's grants
        return Ok(());
    }
    if above_trust.contains(&mode) {
        return Err(format!("`{mode}` is not available in an untrusted folder; run `mare trust` to allow it"));
    }
    if !state.available_modes.iter().any(|offered| offered.id.0.as_ref() == mode) {
        return Err(format!("unknown permission mode `{mode}`"));
    }
    call_service(host, "permissions", "set", vec![J::String(mode)]).await.map(|_| ()).map_err(|e| e.to_string())
}

/// The `model` and `reasoning_effort` options from the host's `llm` service.
async fn llm_options(host: &Host) -> Vec<SessionConfigOption> {
    let models = call_service(host, "llm", "models", vec![]).await.unwrap_or(J::Null);
    let current = call_service(host, "llm", "current", vec![]).await.unwrap_or(J::Null);
    let current_ref = current.get("ref").and_then(|v| v.as_str()).unwrap_or("").to_string();

    let mut by_provider: BTreeMap<String, Vec<SessionConfigSelectOption>> = BTreeMap::new();
    for m in models.as_array().into_iter().flatten() {
        let Some(r) = m.get("ref").and_then(|v| v.as_str()) else { continue };
        let provider = m.get("provider").and_then(|v| v.as_str()).unwrap_or("default").to_string();
        let name = m.get("name").and_then(|v| v.as_str()).unwrap_or(r).to_string();
        let mut opt = SessionConfigSelectOption::new(r.to_string(), name);
        if let Some(desc) = m.get("description").and_then(|v| v.as_str()) {
            opt = opt.description(desc.to_string());
        }
        by_provider.entry(provider).or_default().push(opt);
    }
    if !current_ref.is_empty()
        && !by_provider.values().any(|opts| opts.iter().any(|o| o.value.0.as_ref() == current_ref))
    {
        let provider = current.get("provider").and_then(|v| v.as_str()).unwrap_or("default").to_string();
        let name = current.get("id").and_then(|v| v.as_str()).unwrap_or(&current_ref).to_string();
        by_provider.entry(provider).or_default().insert(0, SessionConfigSelectOption::new(current_ref.clone(), name));
    }

    let mut out = Vec::new();
    if !by_provider.is_empty() {
        let groups: Vec<SessionConfigSelectGroup> = by_provider
            .into_iter()
            .filter(|(_, opts)| !opts.is_empty())
            .map(|(provider, opts)| SessionConfigSelectGroup::new(provider.clone(), provider, opts))
            .collect();
        if !groups.is_empty() {
            out.push(
                SessionConfigOption::select("model", "Model", current_ref, SessionConfigSelectOptions::Grouped(groups))
                    .category(SessionConfigOptionCategory::Model),
            );
        }
    }

    if let Ok(J::Array(efforts)) = call_service(host, "llm", "effort_options", vec![]).await
        && !efforts.is_empty()
    {
        let current_effort = call_service(host, "llm", "effort", vec![])
            .await
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_default();
        let opts: Vec<SessionConfigSelectOption> = efforts
            .into_iter()
            .filter_map(|v| v.as_str().map(|s| SessionConfigSelectOption::new(s.to_string(), s.to_string())))
            .collect();
        if !opts.is_empty() {
            out.push(
                SessionConfigOption::select(
                    "reasoning_effort",
                    "Reasoning effort",
                    current_effort,
                    SessionConfigSelectOptions::Ungrouped(opts),
                )
                .category(SessionConfigOptionCategory::ThoughtLevel),
            );
        }
    }
    out
}

/// Apply a `session/set_config_option` mutation and return the updated `configOptions`.
pub(super) async fn set(
    host: &Host,
    config_id: &str,
    value: &SessionConfigOptionValue,
) -> Result<Vec<SessionConfigOption>, String> {
    let val = match value {
        SessionConfigOptionValue::ValueId { value } => value.0.as_ref().to_string(),
        SessionConfigOptionValue::Boolean { .. } => {
            return Err(format!("{config_id} requires a select value"));
        }
        _ => return Err(format!("{config_id} requires a select value")),
    };
    match config_id {
        MODE_OPTION => set_mode(host, val).await?,
        "model" => {
            call_service(host, "llm", "set_model", vec![J::String(val), json!({ "target": "session" })])
                .await
                .map_err(|e| e.to_string())?;
        }
        "reasoning_effort" => {
            call_service(host, "llm", "set_effort", vec![J::String(val), json!({ "target": "session" })])
                .await
                .map_err(|e| e.to_string())?;
        }
        _ => return Err(format!("unknown session config option: {config_id}")),
    }
    Ok(snapshot(host).await.options)
}
