//! The tool ceiling a child inherits from its parent: which tools and discovery sources a
//! subagent may use, and how a start or resume spec is narrowed to fit under it.

use mlua::Lua;

use super::StartError;

#[derive(Clone, Default)]
pub(super) struct ToolCeiling {
    pub(super) names: Option<std::collections::HashSet<String>>,
    pub(super) sources: std::collections::HashSet<String>,
    pub(super) discovery_names: Option<std::collections::HashSet<String>>,
    pub(super) denied: std::collections::HashSet<String>,
    pub(super) discovered: std::sync::Arc<std::sync::Mutex<std::collections::HashSet<(String, String)>>>,
}

impl ToolCeiling {
    pub(super) fn allows(&self, name: &str, source: Option<&str>) -> bool {
        let Some(names) = &self.names else {
            return true;
        };
        if self.denied.contains(name) {
            return false;
        }
        match self.discovered.lock() {
            Ok(tools) => {
                if let Some((_, allowed_source)) = tools.iter().find(|(allowed, _)| allowed == name) {
                    return source.is_some_and(|src| src == allowed_source);
                }
            }
            Err(_) => return false,
        }
        if self.discovery_names.as_ref().is_some_and(|allowed| allowed.contains(name)) {
            return match source.filter(|src| !src.is_empty()) {
                Some(src) => self.sources.contains(src),
                None => false,
            };
        }
        if names.contains(name) {
            return true;
        }
        match source.filter(|src| !src.is_empty()) {
            Some(src) => self.discovery_names.is_none() && self.sources.contains(src),
            None => false,
        }
    }

    pub(super) fn allows_name(&self, name: &str) -> bool {
        if self.denied.contains(name) {
            return false;
        }
        self.names.as_ref().is_none_or(|names| names.contains(name))
            || self.discovered.lock().is_ok_and(|tools| tools.iter().any(|(n, _)| n == name))
            || (!self.sources.is_empty() && self.discovery_names.as_ref().is_some_and(|names| names.contains(name)))
    }

    pub(super) fn allows_discovered(&self, name: &str, source: Option<&str>) -> bool {
        let Some(source) = source.filter(|src| !src.is_empty()) else {
            return false;
        };
        if self.names.is_none() || self.denied.contains(name) || !self.sources.contains(source) {
            return false;
        }
        if !self.names.as_ref().is_some_and(|names| names.contains(name))
            && self.discovery_names.as_ref().is_some_and(|names| !names.contains(name))
        {
            return false;
        }
        let Ok(mut tools) = self.discovered.lock() else {
            return false;
        };
        if let Some((_, allowed_source)) = tools.iter().find(|(allowed, _)| allowed == name) {
            return allowed_source == source;
        }
        tools.insert((name.to_owned(), source.to_owned()));
        true
    }

    fn allows_source(&self, source: &str) -> bool {
        if source.is_empty() {
            return false;
        }
        if self.names.is_none() {
            return true;
        }
        self.sources.contains(source)
    }

    fn allowed_names(&self) -> Vec<String> {
        let mut names = self.names.clone().unwrap_or_default();
        if let Some(discovery_names) = &self.discovery_names {
            names.extend(discovery_names.iter().cloned());
        }
        if let Ok(discovered) = self.discovered.lock() {
            names.extend(discovered.iter().map(|(name, _)| name.clone()));
        }
        names.retain(|name| !self.denied.contains(name));
        let mut names: Vec<_> = names.into_iter().collect();
        names.sort();
        names
    }
}

pub(super) fn apply_tool_ceiling(lua: &Lua, spec: &mut serde_json::Value) -> Result<(), StartError> {
    let inherited_ceiling = lua.app_data_ref::<ToolCeiling>().map(|ceiling| ceiling.clone());
    match spec.get(crate::frontend::TOOLS) {
        None | Some(serde_json::Value::Null) => {
            if let Some(ceiling) = &inherited_ceiling
                && ceiling.names.is_some()
            {
                spec[crate::frontend::TOOLS] = serde_json::json!(ceiling.allowed_names());
            }
        }
        Some(serde_json::Value::Array(values)) => {
            let mut names = values
                .iter()
                .map(|value| {
                    value
                        .as_str()
                        .map(str::to_owned)
                        .ok_or_else(|| StartError::coded("invalid_arguments", "tools must contain strings"))
                })
                .collect::<Result<Vec<_>, _>>()?;
            if let Some(ceiling) = &inherited_ceiling
                && ceiling.names.is_some()
            {
                names.retain(|name| ceiling.allows_name(name));
                names.sort();
                names.dedup();
                spec[crate::frontend::TOOLS] = serde_json::json!(names);
            }
        }
        Some(_) => return Err(StartError::coded("invalid_arguments", "tools must be an array")),
    }
    match spec.get("tool_discovery_sources") {
        None | Some(serde_json::Value::Null) => {}
        Some(serde_json::Value::Array(values)) => {
            let mut sources = values
                .iter()
                .map(|value| {
                    value.as_str().filter(|s| !s.is_empty()).map(str::to_owned).ok_or_else(|| {
                        StartError::coded("invalid_arguments", "tool_discovery_sources must contain nonempty strings")
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;
            if let Some(ceiling) = &inherited_ceiling {
                sources.retain(|source| ceiling.allows_source(source));
            }
            sources.sort();
            sources.dedup();
            spec["tool_discovery_sources"] = serde_json::json!(sources);
        }
        Some(_) => {
            return Err(StartError::coded("invalid_arguments", "tool_discovery_sources must be an array"));
        }
    }
    match spec.get("tool_discovery_names") {
        None | Some(serde_json::Value::Null) => {
            if let Some(ceiling) = &inherited_ceiling
                && let Some(inherited) = &ceiling.discovery_names
            {
                let mut names: Vec<_> = inherited.iter().filter(|name| ceiling.allows_name(name)).cloned().collect();
                names.sort();
                spec["tool_discovery_names"] = serde_json::json!(names);
            }
        }
        Some(serde_json::Value::Array(values)) => {
            let mut names = values
                .iter()
                .map(|value| {
                    value.as_str().filter(|name| !name.is_empty()).map(str::to_owned).ok_or_else(|| {
                        StartError::coded("invalid_arguments", "tool_discovery_names must contain nonempty strings")
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;
            if let Some(ceiling) = &inherited_ceiling {
                names.retain(|name| ceiling.allows_name(name));
            }
            names.sort();
            names.dedup();
            spec["tool_discovery_names"] = serde_json::json!(names);
        }
        Some(_) => return Err(StartError::coded("invalid_arguments", "tool_discovery_names must be an array")),
    }
    match spec.get("tool_ceiling_denied") {
        None | Some(serde_json::Value::Null) => {
            if let Some(ceiling) = &inherited_ceiling
                && !ceiling.denied.is_empty()
            {
                let mut denied: Vec<_> = ceiling.denied.iter().cloned().collect();
                denied.sort();
                spec["tool_ceiling_denied"] = serde_json::json!(denied);
            }
        }
        Some(serde_json::Value::Array(values)) => {
            let mut denied = values
                .iter()
                .map(|value| {
                    value.as_str().map(str::to_owned).ok_or_else(|| {
                        StartError::coded("invalid_arguments", "tool_ceiling_denied must contain strings")
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;
            if let Some(ceiling) = &inherited_ceiling {
                denied.extend(ceiling.denied.iter().cloned());
            }
            denied.sort();
            denied.dedup();
            spec["tool_ceiling_denied"] = serde_json::json!(denied);
        }
        Some(_) => return Err(StartError::coded("invalid_arguments", "tool_ceiling_denied must be an array")),
    }
    match spec.get("tool_explicit_declarations") {
        None | Some(serde_json::Value::Null) => {}
        Some(serde_json::Value::Array(values)) => {
            let allowed: std::collections::HashSet<_> = spec
                .get(crate::frontend::TOOLS)
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(serde_json::Value::as_str)
                .collect();
            let denied: std::collections::HashSet<_> = spec
                .get("tool_ceiling_denied")
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(serde_json::Value::as_str)
                .collect();
            let has_tools_ceiling = spec.get(crate::frontend::TOOLS).is_some_and(serde_json::Value::is_array);
            let mut explicit = values
                .iter()
                .map(|value| {
                    value.as_str().filter(|name| !name.is_empty()).map(str::to_owned).ok_or_else(|| {
                        StartError::coded(
                            "invalid_arguments",
                            "tool_explicit_declarations must contain nonempty strings",
                        )
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;
            explicit.retain(|name| {
                !denied.contains(name.as_str())
                    && (!has_tools_ceiling || allowed.contains(name.as_str()))
                    && inherited_ceiling.as_ref().is_none_or(|ceiling| ceiling.allows_name(name))
            });
            explicit.sort();
            explicit.dedup();
            spec["tool_explicit_declarations"] = serde_json::json!(explicit);
        }
        Some(_) => {
            return Err(StartError::coded("invalid_arguments", "tool_explicit_declarations must be an array"));
        }
    }
    if let Some(ceiling) = &inherited_ceiling {
        let allowed: std::collections::HashSet<_> = spec
            .get(crate::frontend::TOOLS)
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(serde_json::Value::as_str)
            .collect();
        let denied: std::collections::HashSet<_> = spec
            .get("tool_ceiling_denied")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(serde_json::Value::as_str)
            .collect();
        if let Ok(discovered) = ceiling.discovered.lock() {
            let mut pairs: Vec<_> = discovered
                .iter()
                .filter(|(name, _)| allowed.contains(name.as_str()) && !denied.contains(name.as_str()))
                .map(|(name, source)| serde_json::json!({ "name": name, "source": source }))
                .collect();
            pairs.sort_by(|a, b| {
                a.get("name")
                    .and_then(serde_json::Value::as_str)
                    .cmp(&b.get("name").and_then(serde_json::Value::as_str))
            });
            if !pairs.is_empty() {
                spec["tool_ceiling_discovered"] = serde_json::Value::Array(pairs);
            }
        }
    }
    Ok(())
}
