//! ACP session config options: the `model` and `reasoning_effort` selectors, read from and applied
//! through the `llm` service.

use std::collections::BTreeMap;

use agent_client_protocol::v1::schema::{
    SessionConfigOption, SessionConfigOptionCategory, SessionConfigOptionValue, SessionConfigSelectGroup,
    SessionConfigSelectOption, SessionConfigSelectOptions,
};
use mare_host::Host;
use serde_json::{Value as J, json};

use crate::rpc::call_service;

/// Build ACP `configOptions` (`model` + `reasoning_effort`) from the host's `llm` service.
pub(super) async fn config_options(host: &Host) -> Vec<SessionConfigOption> {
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
pub(super) async fn set_config_option(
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
    Ok(config_options(host).await)
}
