//! Host methods (`session.*`, `workspace.*`) registered on the kernel, their argument decoding,
//! selector resolution and host service-call helpers.

use std::path::Path;
use std::rc::Rc;
use std::sync::{Arc, Weak as ArcWeak};

use mlua::{MultiValue, ObjectLike, Value};
use serde_json::{Value as J, json};

use super::SessionOrchestrator;
use super::caller::{OrchestratorCaller, OrchestratorError};
use super::lifecycle::canonical_dir;
use crate::Host;
use crate::frontend::SESSION_SERVICE;

fn static_error_code(code: &str) -> &'static str {
    if let Some(core) = mare_shared::errors::CoreErrorCode::from_code(code) {
        return core.as_str();
    }
    match code {
        "session.unknown_item" => "session.unknown_item",
        "session.already_loaded" => "session.already_loaded",
        "session_already_loaded" => "session_already_loaded",
        _ => "internal",
    }
}

fn orchestrator_error_to_lua(err: OrchestratorError) -> mlua::Error {
    mlua::Error::external(mare_shared::errors::Coded { code: static_error_code(&err.code), message: err.message })
}

pub(super) fn authorize_switch_settings(anchor: &Host, caller: &OrchestratorCaller) -> Result<(), OrchestratorError> {
    if anchor.kernel.service(mare_shared::LLM_SERVICE_NAME).is_none() {
        return Ok(());
    }
    for operation in ["set_model", "set_effort"] {
        if !anchor.kernel.permitted_for_caller(caller.ctx_id, mare_shared::LLM_SERVICE_NAME, operation) {
            return Err(OrchestratorError::denied(format!(
                "restoring session settings needs llm.{operation}, not allowed for the connection this runs for"
            )));
        }
    }
    Ok(())
}

fn caller_from_host_call(orch: &SessionOrchestrator, host: &Arc<Host>) -> OrchestratorCaller {
    let ctx_id = mare_kernel::current_export_caller().or_else(mare_kernel::active_owner_id);
    if let Some(cid) = ctx_id
        && let Some(identity) = orch.ext().caller_identity(host, cid)
    {
        return OrchestratorCaller::from_access(
            host,
            ctx_id,
            identity.conn_id,
            identity.is_owner,
            identity.receipt_scope,
        );
    }
    let is_owner = !host.kernel.is_peer_caller(ctx_id);
    let receipt_scope = if is_owner {
        "primary".to_owned()
    } else {
        ctx_id.map_or_else(|| "peer".to_owned(), |id| format!("peer:{id}"))
    };
    OrchestratorCaller::from_access(host, ctx_id, None, is_owner, receipt_scope)
}

/// Register the four host-provided session lifecycle methods (`create`, `load`, `fork`, `close`)
/// on `kernel` via [`mare_kernel::Kernel::register_host_method_async`].
///
/// Calls dispatch through whichever [`SessionOrchestrator`] is currently bound to the [`Host`]
/// (`Capacity::Single` on standalone/attached hosts, `Capacity::Multi` once registered in a
/// multi-runtime [`crate::HostManager`]).
pub(crate) fn register_session_host_methods(
    kernel: &mare_kernel::Kernel,
    host_slot: crate::startup::request_gate::HostSlot,
) -> anyhow::Result<()> {
    let lua = kernel.lua().clone();
    for method in ["create", "load", "fork", "close"] {
        let host_slot = Rc::clone(&host_slot);
        let func = mare_shared::lua::reg::service_async_fn(
            &lua,
            SESSION_SERVICE,
            method,
            move |lua, raw_args: MultiValue| {
                let host_slot = Rc::clone(&host_slot);
                async move {
                    let Some(host) = host_slot.get().and_then(ArcWeak::upgrade) else {
                        return Err(orchestrator_error_to_lua(OrchestratorError::coded(
                            "unavailable",
                            "host is shutting down",
                        )));
                    };
                    let Some(orch) = host.orchestrator() else {
                        return Err(orchestrator_error_to_lua(OrchestratorError::coded(
                            "unavailable",
                            "session orchestrator is not attached",
                        )));
                    };
                    let arguments =
                        decode_host_method_args(&lua, method, raw_args).map_err(orchestrator_error_to_lua)?;
                    let caller = caller_from_host_call(&orch, &host);
                    let out = match method {
                        "create" => orch.create(&caller, &host, &arguments).await,
                        "load" => orch.load(&caller, &host, &arguments).await,
                        "fork" => orch.fork(&caller, &host, &arguments).await,
                        "close" => orch.close(&caller, &host, &arguments).await,
                        _ => unreachable!(),
                    }
                    .map_err(orchestrator_error_to_lua)?;
                    mare_shared::lua::json_to_lua_lossless(&lua, &out)
                        .map_err(|e| orchestrator_error_to_lua(OrchestratorError::internal(e.to_string())))
                }
            },
        )?;
        kernel.register_host_method_async(SESSION_SERVICE, method, func)?;
    }
    Ok(())
}

/// Register the host-provided `workspace` service methods (`workspace.get`, `workspace.set_trust`)
/// on `kernel` so both Lua callers (`ctx.workspace:get()` / `ctx.workspace:set_trust(...)`) and
/// the generic `Scope::Workspace` RPC bridge share one host implementation.
pub(crate) fn register_workspace_host_methods(
    kernel: &mare_kernel::Kernel,
    host_slot: crate::startup::request_gate::HostSlot,
) -> anyhow::Result<()> {
    let lua = kernel.lua().clone();

    let get_slot = Rc::clone(&host_slot);
    let get_fn = mare_shared::lua::reg::service_sync_fn(
        &lua,
        mare_shared::WORKSPACE_SERVICE_NAME,
        "get",
        move |lua, _raw_args: MultiValue| {
            let Some(host) = get_slot.get().and_then(ArcWeak::upgrade) else {
                return Err(orchestrator_error_to_lua(OrchestratorError::coded(
                    "unavailable",
                    "host is shutting down",
                )));
            };
            let dirs = host
                .workspace_dirs()
                .map_err(|e| orchestrator_error_to_lua(OrchestratorError::internal(e.to_string())))?;
            let payload = json!({
                "root": host.workspace_root().to_string_lossy(),
                "trusted": host.is_project_trusted(),
                "dirs": dirs,
            });
            mare_shared::lua::json_to_lua_lossless(lua, &payload)
                .map_err(|e| orchestrator_error_to_lua(OrchestratorError::internal(e.to_string())))
        },
    )?;
    kernel.register_host_method(mare_shared::WORKSPACE_SERVICE_NAME, "get", get_fn)?;

    let trust_slot = Rc::clone(&host_slot);
    let set_trust_fn = mare_shared::lua::reg::service_async_fn(
        &lua,
        mare_shared::WORKSPACE_SERVICE_NAME,
        "set_trust",
        move |lua, raw_args: MultiValue| {
            let trust_slot = Rc::clone(&trust_slot);
            async move {
                let Some(host) = trust_slot.get().and_then(ArcWeak::upgrade) else {
                    return Err(orchestrator_error_to_lua(OrchestratorError::coded(
                        "unavailable",
                        "host is shutting down",
                    )));
                };
                let mut it = raw_args.into_iter();
                let trusted = match it.next() {
                    Some(Value::Boolean(b)) => b,
                    _ => {
                        return Err(orchestrator_error_to_lua(OrchestratorError::invalid_arguments(
                            "trusted must be a boolean",
                        )));
                    }
                };
                let persist = match it.next() {
                    None | Some(Value::Nil) => true,
                    Some(Value::Boolean(b)) => b,
                    _ => {
                        return Err(orchestrator_error_to_lua(OrchestratorError::invalid_arguments(
                            "save must be a boolean",
                        )));
                    }
                };
                let ws_id = host.workspace.id().clone();
                // Mark the host call past its commit boundary before persisting or iterating over
                // workspace hosts so mid-flight cancellation cannot leave sessions in split trust state.
                mare_kernel::mark_host_service_call_committed(host.kernel.id());
                if let Some(orch) = host.orchestrator()
                    && orch.workspaces().get(&ws_id).is_some()
                {
                    orch.set_workspace_trust(&ws_id, trusted, persist)
                        .await
                        .map_err(|e| orchestrator_error_to_lua(OrchestratorError::from_session_error(e)))?;
                } else {
                    host.set_workspace_trust(trusted, persist)
                        .await
                        .map_err(|e| orchestrator_error_to_lua(OrchestratorError::internal(e.to_string())))?;
                }
                Ok(Value::Table(lua.create_table()?))
            }
        },
    )?;
    kernel.register_host_method_async(mare_shared::WORKSPACE_SERVICE_NAME, "set_trust", set_trust_fn)?;
    Ok(())
}

fn decode_host_method_args(lua: &mlua::Lua, method: &str, raw_args: MultiValue) -> Result<J, OrchestratorError> {
    let mut it = raw_args.into_iter();
    if method == "close" {
        let first = it.next();
        let second = it.next();
        let mut obj = match second {
            None | Some(Value::Nil) => serde_json::Map::new(),
            Some(v) => match mare_shared::lua::lua_to_json(lua, v)
                .map_err(|e| OrchestratorError::invalid_arguments(e.to_string()))?
            {
                J::Object(m) => m,
                _ => return Err(OrchestratorError::invalid_arguments("close options must be a table")),
            },
        };
        match first {
            None | Some(Value::Nil) => {}
            Some(Value::String(s)) => {
                obj.insert(
                    "session_id".into(),
                    J::String(s.to_str().map_err(|e| OrchestratorError::invalid_arguments(e.to_string()))?.to_owned()),
                );
            }
            Some(v) => match mare_shared::lua::lua_to_json(lua, v)
                .map_err(|e| OrchestratorError::invalid_arguments(e.to_string()))?
            {
                J::Object(m) => {
                    for (k, val) in m {
                        obj.entry(k).or_insert(val);
                    }
                }
                _ => return Err(OrchestratorError::invalid_arguments("session_id must be a string")),
            },
        }
        return Ok(J::Object(obj));
    }
    match it.next() {
        None | Some(Value::Nil) => Ok(json!({})),
        Some(v) => {
            mare_shared::lua::lua_to_json(lua, v).map_err(|e| OrchestratorError::invalid_arguments(e.to_string()))
        }
    }
}

pub(super) async fn resolve_selector_via_list(
    anchor: &Host,
    selector: &str,
    include_archived: bool,
) -> Result<String, OrchestratorError> {
    let queries = if include_archived {
        vec![json!({ "all": true }), json!({ "all": true, "archived": true })]
    } else {
        vec![json!({ "all": true })]
    };
    let mut rows: Vec<J> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for query in queries {
        let Ok(list_val) = host_call_service_json(anchor, SESSION_SERVICE, "list", vec![query]).await else {
            continue;
        };
        if let Some(batch) = list_val.get("data").and_then(J::as_array) {
            for row in batch {
                let key = row.get("path").and_then(J::as_str).or_else(|| row.get("session_id").and_then(J::as_str));
                if let Some(k) = key
                    && seen.insert(k.to_owned())
                {
                    rows.push(row.clone());
                }
            }
        }
    }
    let mut matches: Vec<String> = Vec::new();
    for row in &rows {
        let Some(path) = row.get("path").and_then(J::as_str).filter(|p| !p.is_empty()) else {
            continue;
        };
        let id = row.get("session_id").and_then(J::as_str);
        if id == Some(selector) {
            return Ok(path.to_owned());
        }
        let by_prefix = id.is_some_and(|i| i.starts_with(selector));
        let by_name = row.get("name").and_then(J::as_str).is_some_and(|n| n.eq_ignore_ascii_case(selector));
        if by_prefix || by_name {
            matches.push(path.to_owned());
        }
    }
    match matches.len() {
        0 => Err(OrchestratorError::unknown_session(format!("no session matches `{selector}`"))),
        1 => Ok(matches.remove(0)),
        _ => Err(OrchestratorError::invalid_arguments(format!("`{selector}` matches more than one session"))),
    }
}

pub(super) async fn resolve_single_close_target(
    anchor: &Host,
    selector: &str,
) -> Result<Option<String>, (&'static str, String)> {
    let mut rows: Vec<J> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for query in [json!({ "all": true }), json!({ "all": true, "archived": true })] {
        let Ok(list_val) = host_call_service_json(anchor, SESSION_SERVICE, "list", vec![query]).await else {
            continue;
        };
        if let Some(batch) = list_val.get("data").and_then(J::as_array) {
            for row in batch {
                let key = row.get("session_id").and_then(J::as_str).or_else(|| row.get("path").and_then(J::as_str));
                if let Some(k) = key
                    && seen.insert(k.to_owned())
                {
                    rows.push(row.clone());
                }
            }
        }
    }
    if rows.is_empty() {
        return Ok(None);
    }
    let sel_canon = canonical_dir(Path::new(selector));
    for row in &rows {
        let id = row.get("session_id").and_then(J::as_str);
        let path = row.get("path").and_then(J::as_str);
        if id == Some(selector) || path.is_some_and(|p| selector == p || canonical_dir(Path::new(p)) == sel_canon) {
            return Ok(id.map(str::to_owned));
        }
    }
    let mut matches: Vec<String> = Vec::new();
    if selector.len() >= 4 {
        for row in &rows {
            if let Some(id) = row.get("session_id").and_then(J::as_str)
                && id.starts_with(selector)
            {
                matches.push(id.to_owned());
            }
        }
    }
    if matches.is_empty() {
        for row in &rows {
            if row.get("name").and_then(J::as_str) == Some(selector)
                && let Some(id) = row.get("session_id").and_then(J::as_str)
            {
                matches.push(id.to_owned());
            }
        }
    }
    match matches.len() {
        0 => Ok(None),
        1 => Ok(matches.into_iter().next()),
        _ => Err(("invalid_arguments", format!("session id `{selector}` is ambiguous"))),
    }
}

pub(super) fn opt_str(obj: &serde_json::Map<String, J>, key: &str) -> Result<Option<String>, OrchestratorError> {
    match obj.get(key) {
        Some(v) => v
            .as_str()
            .map(|s| Some(s.to_owned()))
            .ok_or_else(|| OrchestratorError::invalid_arguments(format!("{key} must be a string"))),
        None => Ok(None),
    }
}

pub(super) fn parse_request_id(obj: &serde_json::Map<String, J>) -> Result<Option<String>, OrchestratorError> {
    match obj.get("request_id") {
        Some(v) => match v.as_str() {
            Some(s) if !s.is_empty() => Ok(Some(s.to_owned())),
            _ => Err(OrchestratorError::invalid_arguments("request_id must be a non-empty string")),
        },
        None => Ok(None),
    }
}

/// The agent service's `get().busy` (no message snapshot, unlike `activity()`); `None` when the
/// service is missing or the call fails or yields.
pub(super) fn agent_busy(host: &Host) -> Option<bool> {
    let agent = host.service_table(crate::frontend::AGENT_SERVICE)?;
    let get = agent.get::<mlua::Function>("get").ok()?;
    match get.call::<Value>(agent).ok()? {
        Value::Table(info) => info.get::<Option<bool>>("busy").ok().flatten(),
        _ => None,
    }
}

pub(super) fn is_lua_session_busy(host: &Host) -> bool {
    if let Some(status_tbl) = host.service_table("status")
        && let Ok(get_fn) = status_tbl.get::<mlua::Function>("get")
    {
        match get_fn.call::<Value>(status_tbl) {
            Ok(Value::Table(st)) => {
                if st.get::<Option<String>>("state").ok().flatten().as_deref() != Some("idle") {
                    return true;
                }
            }
            _ => return true,
        }
    }
    if let Some(agent_tbl) = host.service_table(crate::frontend::AGENT_SERVICE)
        && let Ok(act_fn) = agent_tbl.get::<mlua::Function>("activity")
    {
        match act_fn.call::<Value>(agent_tbl) {
            Ok(Value::Table(act)) => {
                if act.get::<bool>("busy").unwrap_or(false)
                    || act.get::<usize>("queued").unwrap_or(0) > 0
                    || act.get::<Option<mlua::Table>>("running_tools").ok().flatten().is_some_and(|rt| rt.raw_len() > 0)
                {
                    return true;
                }
            }
            _ => return true,
        }
    }
    if let Some(jobs_tbl) = host.service_table("jobs")
        && let Ok(list_fn) = jobs_tbl.get::<mlua::Function>("list")
    {
        match list_fn.call::<Value>(jobs_tbl) {
            Ok(Value::Table(res)) => {
                if let Ok(Some(data)) = res.get::<Option<mlua::Table>>("data") {
                    for entry in data.sequence_values::<Value>() {
                        let Ok(Value::Table(job)) = entry else { continue };
                        if job.get::<Option<String>>("status").ok().flatten().as_deref() == Some("running") {
                            return true;
                        }
                    }
                }
            }
            _ => return true,
        }
    }
    if let Some(tasks_tbl) = host.service_table("tasks") {
        if let Ok(counts_fn) = tasks_tbl.get::<mlua::Function>("counts") {
            match counts_fn.call::<(usize, usize, Value)>(tasks_tbl.clone()) {
                Ok((running, waiting, workflow)) => {
                    if running > 0 || waiting > 0 || !workflow.is_nil() {
                        return true;
                    }
                }
                Err(_) => return true,
            }
        }
        if let Ok(app_fn) = tasks_tbl.get::<mlua::Function>("active_approval")
            && !app_fn.call::<Value>(tasks_tbl).is_ok_and(|v| v.is_nil())
        {
            return true;
        }
    }
    false
}

pub(super) fn parse_subscribe(obj: &serde_json::Map<String, J>) -> Result<Option<bool>, OrchestratorError> {
    match obj.get("subscribe") {
        Some(v) => {
            v.as_bool().map(Some).ok_or_else(|| OrchestratorError::invalid_arguments("subscribe must be a boolean"))
        }
        None => Ok(None),
    }
}

pub(super) async fn host_call_service_json(
    host: &Host,
    service: &str,
    method: &str,
    args: Vec<J>,
) -> Result<J, OrchestratorError> {
    let Some(Value::Table(svc)) = host.kernel.service(service) else {
        return Err(OrchestratorError::coded("unavailable", format!("service `{service}` is not available")));
    };
    match svc.get::<Value>(method) {
        Ok(Value::Function(_)) => {}
        Ok(Value::Nil) => {
            return Err(OrchestratorError::coded(
                "unavailable",
                format!("service `{service}` does not implement `{method}`"),
            ));
        }
        Ok(_) => {
            return Err(OrchestratorError::coded(
                "unavailable",
                format!("service `{service}.{method}` is not callable"),
            ));
        }
        Err(e) => return Err(OrchestratorError::internal(e.to_string())),
    }
    let lua = host.lua();
    let mut mv = MultiValue::new();
    for a in args {
        mv.push_back(mare_shared::lua::json_to_lua(lua, &a).map_err(|e| OrchestratorError::internal(e.to_string()))?);
    }
    let result = host.call_service(service, method, mv).await.map_err(|err| {
        if let Some(table) = mare_shared::lua_error::recall_error(lua, &err.to_string())
            && let Ok(rendered) = table.to_string()
            && let Some((code, msg)) = rendered.split_once(": ")
            && code != "internal"
            && (mare_shared::errors::is_core(code) || mare_shared::errors::is_domain_code(code))
        {
            return OrchestratorError::coded(code, msg);
        }
        for cause in err.chain() {
            if let Some(coded) = cause.downcast_ref::<mare_shared::errors::Coded>() {
                return OrchestratorError::coded(coded.code, coded.message.clone());
            }
            if let Some(lua_err) = cause.downcast_ref::<mlua::Error>()
                && let Some(coded) = lua_err.downcast_ref::<mare_shared::errors::Coded>()
            {
                return OrchestratorError::coded(coded.code, coded.message.clone());
            }
        }
        OrchestratorError::internal(err.to_string())
    })?;
    Ok(match result.into_iter().next() {
        Some(Value::Nil) | None => J::Null,
        Some(v) => mare_shared::lua::lua_to_json(lua, v).map_err(|e| OrchestratorError::internal(e.to_string()))?,
    })
}

pub(crate) async fn host_session_info_field(host: &Host, key: &str) -> Option<String> {
    let info = host.session_info().ok().flatten()?;
    info.get::<Option<String>>(key).ok().flatten().filter(|s| !s.is_empty())
}

pub(crate) async fn host_session_id(host: &Host) -> Option<String> {
    if let Some(id) = host_session_info_field(host, "session_id").await {
        return Some(id);
    }
    host.kernel.event_log().session_identity().0.filter(|s| !s.is_empty())
}
