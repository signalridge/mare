//! `install`: build the `mare.subagent` table and the per-VM state it relies on.

use mlua::{Lua, Table, Value};
use tokio::sync::mpsc;

use crate::agent_registry::AgentRegistry;
use mare_shared::lua::{HISTORY_LOSSLESS_MAX_NODES, json_to_lua, json_to_lua_lossless_bounded, rt_err};

use super::ceiling::ToolCeiling;
use super::handles::SubagentTranscriptReader;
use super::inheritance::parent_permission_sync;
use super::resume::resume_raw;
use super::runtime::current_session_scope;
use super::start::start_raw;
use super::{
    ChildBindings, ChildEvents, ChildEventsRx, DEFAULT_DRAIN_TIMEOUT, ParentHost, SUBAGENT_TABLE_KEY, SessionScope,
    SessionScopeState, drain_session_inner, peer_caller_source, registry,
};

pub fn install(lua: &Lua, mare: &Table) -> mlua::Result<()> {
    let (tx, rx) = mpsc::unbounded_channel();
    lua.set_app_data(AgentRegistry::default());
    lua.set_app_data(ChildEvents(tx));
    lua.set_app_data(ChildBindings::default());
    lua.set_app_data(ChildEventsRx(std::sync::Mutex::new(Some(rx))));
    let args_table = mare.get::<Option<Table>>("args")?;
    let tool_ceiling =
        args_table.as_ref().map(|args| args.get::<Option<Vec<String>>>("tool_ceiling")).transpose()?.flatten();
    let tool_discovery_sources = args_table
        .as_ref()
        .map(|args| args.get::<Option<Vec<String>>>("tool_discovery_sources"))
        .transpose()?
        .flatten()
        .unwrap_or_default()
        .into_iter()
        .filter(|source| !source.is_empty())
        .collect();
    let tool_discovery_names = args_table
        .as_ref()
        .map(|args| args.get::<Option<Vec<String>>>("tool_discovery_names"))
        .transpose()?
        .flatten()
        .map(|names| names.into_iter().collect());
    let tool_ceiling_discovered: std::collections::HashSet<_> = args_table
        .as_ref()
        .map(|args| args.get::<Option<Vec<Table>>>("tool_ceiling_discovered"))
        .transpose()?
        .flatten()
        .unwrap_or_default()
        .into_iter()
        .map(|entry| {
            let name = entry.get::<String>("name")?;
            let source = entry.get::<String>("source")?;
            if name.is_empty() || source.is_empty() {
                return Err(mlua::Error::RuntimeError("invalid inherited discovered tool".into()));
            }
            Ok((name, source))
        })
        .collect::<mlua::Result<_>>()?;
    let tool_ceiling_denied = args_table
        .as_ref()
        .map(|args| args.get::<Option<Vec<String>>>("tool_ceiling_denied"))
        .transpose()?
        .flatten()
        .unwrap_or_default()
        .into_iter()
        .collect();
    lua.set_app_data(ToolCeiling {
        names: tool_ceiling.map(|names| names.into_iter().collect()),
        sources: tool_discovery_sources,
        discovery_names: tool_discovery_names,
        denied: tool_ceiling_denied,
        discovered: std::sync::Arc::new(std::sync::Mutex::new(tool_ceiling_discovered)),
    });
    let root = lua.app_data_ref::<crate::agent_tree::Scope>().ok_or_else(|| rt_err("agent tree unavailable"))?.clone();
    lua.set_app_data(SessionScope(std::sync::Arc::new(std::sync::Mutex::new(SessionScopeState {
        active: root.session_scope(),
        pending_drains: Vec::new(),
        draining: false,
    }))));
    use mare_shared::lua::reg;
    let t = lua.create_table()?;
    t.set(
        "start",
        mare_shared::lua_error::wrap_coded(
            lua,
            "@subagent/wrap",
            reg::async_fn(lua, "mare.subagent.start", start_raw)?,
        )?,
    )?;
    t.set(
        "resume",
        mare_shared::lua_error::wrap_coded(
            lua,
            "@subagent/wrap",
            reg::async_fn(lua, "mare.subagent.resume", resume_raw)?,
        )?,
    )?;
    reg::set_sync_fn(lua, &t, "mare.subagent", "tool_allowed", |lua, (name, source): (String, Option<String>)| {
        let ceiling = lua.app_data_ref::<ToolCeiling>().ok_or_else(|| rt_err("tool ceiling unavailable"))?;
        Ok(ceiling.allows(&name, source.as_deref()))
    })?;
    reg::set_sync_fn(
        lua,
        &t,
        "mare.subagent",
        "tool_discovered_allowed",
        |lua, (name, source): (String, Option<String>)| {
            let ceiling = lua.app_data_ref::<ToolCeiling>().ok_or_else(|| rt_err("tool ceiling unavailable"))?;
            Ok(ceiling.allows_discovered(&name, source.as_deref()))
        },
    )?;
    reg::set_async_fn(lua, &t, "mare.subagent", "drain_session", |lua, ()| async move {
        let timeout = lua
            .app_data_ref::<ParentHost>()
            .and_then(|p| p.0.upgrade())
            .map(|host| host.shutdown_grace())
            .unwrap_or(DEFAULT_DRAIN_TIMEOUT);
        drain_session_inner(
            &lua,
            "session_switch",
            timeout,
            "subagents did not stop before the session switch",
            "child notifications did not drain before the session switch",
        )
        .await
    })?;
    reg::set_sync_fn(lua, &t, "mare.subagent", "list", |lua, ()| {
        let list = registry(lua)?.list();
        json_to_lua_lossless_bounded(lua, &serde_json::to_value(list).map_err(rt_err)?, HISTORY_LOSSLESS_MAX_NODES)
    })?;
    reg::set_sync_fn(lua, &t, "mare.subagent", "get", |lua, id: Value| {
        let Value::String(id) = id else { return Err(rt_err("subagent_id must be a string")) };
        let id = id.to_str()?.to_owned();
        let item = registry(lua)?.get(&id);
        match item {
            Some(info) => json_to_lua_lossless_bounded(
                lua,
                &serde_json::to_value(info).map_err(rt_err)?,
                HISTORY_LOSSLESS_MAX_NODES,
            ),
            None => Ok(Value::Nil),
        }
    })?;
    reg::set_async_fn(lua, &t, "mare.subagent", "wait", |lua, (id, opts): (String, Option<Table>)| async move {
        let reg = registry(&lua)?;
        let timeout_ms = match opts.as_ref().map(|o| o.get::<Value>("timeout_ms")).transpose()? {
            None | Some(Value::Nil) => None,
            Some(Value::Integer(ms)) if ms >= 0 => Some(ms as u64),
            Some(Value::Integer(_)) => return Err(rt_err("invalid timeout_ms: must be >= 0")),
            Some(_) => return Err(rt_err("invalid timeout_ms: expected integer")),
        };
        let cancel =
            opts.as_ref().and_then(|o| o.get::<Option<Value>>("cancel").ok().flatten()).and_then(|v| match v {
                Value::UserData(ud) => ud.borrow::<mare_binding::task::Token>().ok().map(|t| t.0.clone()),
                _ => None,
            });
        let res = reg.wait(&id, timeout_ms, cancel).await.map_err(rt_err)?;
        json_to_lua_lossless_bounded(&lua, &serde_json::to_value(res).map_err(rt_err)?, HISTORY_LOSSLESS_MAX_NODES)
    })?;
    reg::set_sync_fn(lua, &t, "mare.subagent", "steer", |lua, (id, text): (String, String)| {
        registry(lua)?
            .steer_with_sync(&id, text, peer_caller_source(lua), |scope| {
                parent_permission_sync(lua, scope).map(Some).map_err(|e| e.to_string())
            })
            .map_err(rt_err)
    })?;
    reg::set_async_fn(
        lua,
        &t,
        "mare.subagent",
        "steer_with_receipt",
        |lua, (id, text, opts): (String, String, Option<Table>)| async move {
            let reg = registry(&lua)?;
            let src = peer_caller_source(&lua);
            let client_id = opts.and_then(|o| o.get::<Option<String>>("client_id").ok().flatten());
            let receipt = reg
                .steer_with_receipt(&id, text, src, client_id, |scope| {
                    parent_permission_sync(&lua, scope).map(Some).map_err(|e| e.to_string())
                })
                .await
                .map_err(rt_err)?;
            json_to_lua(&lua, &serde_json::to_value(receipt).map_err(rt_err)?)
        },
    )?;
    reg::set_async_fn(lua, &t, "mare.subagent", "open_transcript", |lua, id: String| async move {
        let reg = registry(&lua)?;
        let open = reg.open_transcript(&id).await.map_err(rt_err)?;
        Ok(SubagentTranscriptReader::from_open(open))
    })?;
    reg::set_sync_fn(lua, &t, "mare.subagent", "cancel", |lua, id: String| registry(lua)?.cancel(&id).map_err(rt_err))?;
    // Only bindings minted by this host are eligible to join a live row to a transcript.
    reg::set_sync_fn(lua, &t, "mare.subagent", "identity", |lua, id: Value| {
        let Value::String(id) = id else {
            return Err(rt_err("subagent identity id must be a string"));
        };
        let id = id.to_str()?.to_owned();
        let scope = current_session_scope(lua)?;
        let binding = lua.app_data_ref::<ChildBindings>().and_then(|b| {
            let guard = b.0.lock().ok()?;
            let binding = guard.by_subagent.get(&id).cloned()?;
            let (parent, session_epoch) = scope.as_ref()?;
            (binding.get("parent_session_id").and_then(serde_json::Value::as_str) == Some(parent.as_str())
                && binding.get("parent_session_epoch").and_then(serde_json::Value::as_str)
                    == Some(session_epoch.as_str()))
            .then_some(binding)
        });
        match binding {
            Some(binding) => json_to_lua(lua, &binding),
            None => Ok(Value::Nil),
        }
    })?;
    // what of a config value would not reach a sub-agent's VM (functions it can't carry)
    reg::set_sync_fn(lua, &t, "mare.subagent", "uncarried", |lua, v: Value| mare_shared::carry::uncarried(lua, v))?;
    crate::approvals::proposed_rule::install(lua, &t)?;
    lua.set_named_registry_value(SUBAGENT_TABLE_KEY, t.clone())?;
    mare.set(mare_plugin::SUBAGENT_GLOBAL_NAME, t)?;
    Ok(())
}
