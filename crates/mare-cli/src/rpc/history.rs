//! History RPC uses the same policy-bound `mare.store` Lua primitives as tools, executed
//! under the host's active `cwd` + `deny_read` policy via `run_host_query`.

use super::*;
use serde::Serialize;

#[derive(Serialize)]
struct LuaFilters {
    #[serde(skip_serializing_if = "Option::is_none")]
    exclude_id: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    exclude_ids: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    archived: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    session_ids: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    created_at_from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    created_at_to: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent_session_ids: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    include_root_sessions: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    availability: Option<Vec<String>>,
}

impl From<proto::HistoryFilters> for LuaFilters {
    fn from(f: proto::HistoryFilters) -> Self {
        Self {
            exclude_id: f.exclude_id,
            exclude_ids: f.exclude_ids,
            archived: f.archived,
            session_ids: f.session_ids,
            created_at_from: f.created_at_from,
            created_at_to: f.created_at_to,
            parent_session_ids: f.parent_session_ids,
            include_root_sessions: f.include_root_sessions,
            availability: f.availability,
        }
    }
}

#[derive(Serialize)]
struct LuaEventFilters {
    #[serde(skip_serializing_if = "Option::is_none")]
    seq_from: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    seq_to: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    time_from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    time_to: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    event_types: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    surfaces: Option<Vec<String>>,
}

impl From<proto::HistoryEventFilters> for LuaEventFilters {
    fn from(f: proto::HistoryEventFilters) -> Self {
        Self {
            seq_from: f.seq_from,
            seq_to: f.seq_to,
            time_from: f.time_from,
            time_to: f.time_to,
            event_types: f.event_types,
            surfaces: f.surfaces,
        }
    }
}

#[derive(Serialize)]
struct LuaSearch {
    query: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    title_query: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sort_key: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sort_direction: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    filters: Option<LuaFilters>,
    #[serde(skip_serializing_if = "Option::is_none")]
    event_filters: Option<LuaEventFilters>,
    #[serde(skip_serializing_if = "Option::is_none")]
    session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cursor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    step_bound: Option<bool>,
}

#[derive(Serialize)]
struct LuaRead {
    event_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    before: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    after: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    offset: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_bytes: Option<usize>,
}

#[derive(Serialize)]
struct LuaTraceSession {
    session_id: String,
}

#[derive(Serialize)]
struct LuaTraceEvent {
    #[serde(skip_serializing_if = "Option::is_none")]
    session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    event_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    seq: Option<usize>,
}

async fn run_store(host: &Host, store_fn: &str, args: J) -> Result<J> {
    let live = call_service(host, "session", "live_snapshot", vec![]).await.ok().filter(|v| !v.is_null());
    let lua = host.lua();
    let store: Table = lua.globals().get::<Table>("mare")?.get("store")?;
    let func: Function = store.get(store_fn)?;
    let args_lua = json_to_lua(lua, &args)?;
    let opts_lua = match live {
        Some(snap) => json_to_lua(lua, &json!({ "live_sessions": [snap] }))?,
        None => Value::Nil,
    };
    let result =
        mare_binding::exec_ctx::run_host_query(lua, &host.cwd, func, MultiValue::from_vec(vec![args_lua, opts_lua]))
            .await
            .map_err(|error| super::coded(lua, error.into()))?;
    Ok(match result.into_iter().next() {
        Some(Value::Nil) | None => J::Null,
        Some(v) => lua_to_json(lua, v)?,
    })
}

fn search_to_lua(s: proto::HistorySearchParams) -> Result<J> {
    Ok(serde_json::to_value(LuaSearch {
        query: s.query,
        title_query: s.title_query,
        sort_key: s.sort_key.map(proto::HistorySortKey::as_lua),
        sort_direction: s.sort_direction.map(proto::HistorySortDirection::as_lua),
        filters: s.filters.map(Into::into),
        event_filters: s.event_filters.map(Into::into),
        session_id: s.session_id,
        cursor: s.cursor,
        step_bound: s.step_bound,
    })?)
}

fn roundtrip<T: serde::de::DeserializeOwned + Serialize>(raw: J) -> Result<J> {
    let typed: T = serde_json::from_value(raw)?;
    Ok(serde_json::to_value(typed)?)
}

fn rpc_err(code: i64, message: impl Into<String>) -> proto::RpcError {
    proto::RpcError { code, message: message.into(), data: None }
}

pub(super) async fn query(host: &Host, method: &str, p: &Option<J>) -> std::result::Result<J, proto::RpcError> {
    let invalid = |e: String| rpc_err(codes::INVALID_PARAMS, e);
    let internal = super::failure;
    match method {
        methods::SESSION_SEARCH_SESSIONS => {
            let args: proto::HistorySearchParams = params_req(p).map_err(invalid)?;
            let lua_args = search_to_lua(args).map_err(internal)?;
            let raw = run_store(host, "search_sessions", lua_args).await.map_err(internal)?;
            roundtrip::<proto::HistoryPage>(raw).map_err(internal)
        }
        methods::SESSION_SEARCH_EVENTS => {
            let args: proto::HistorySearchParams = params_req(p).map_err(invalid)?;
            if args.session_id.as_deref().is_none_or(str::is_empty) {
                return Err(invalid("sessionId is required for session.search_events".into()));
            }
            let lua_args = search_to_lua(args).map_err(internal)?;
            let raw = run_store(host, "search_events", lua_args).await.map_err(internal)?;
            roundtrip::<proto::HistoryPage>(raw).map_err(internal)
        }
        methods::SESSION_READ_EVENT => {
            let args: proto::HistoryReadParams = params_req(p).map_err(invalid)?;
            let lua_args = serde_json::to_value(LuaRead {
                event_id: args.event_id,
                before: args.before,
                after: args.after,
                offset: args.offset,
                max_bytes: args.max_bytes,
            })
            .map_err(|e| internal(e.into()))?;
            let raw = run_store(host, "read_event", lua_args).await.map_err(internal)?;
            roundtrip::<proto::HistoryEvent>(raw).map_err(internal)
        }
        methods::SESSION_TRACE_SESSION => {
            let args: proto::HistoryTraceSessionParams = params_req(p).map_err(invalid)?;
            let lua_args = serde_json::to_value(LuaTraceSession { session_id: args.session_id })
                .map_err(|e| internal(e.into()))?;
            let raw = run_store(host, "trace_session", lua_args).await.map_err(internal)?;
            roundtrip::<proto::HistorySessionTrace>(raw).map_err(internal)
        }
        methods::SESSION_TRACE_EVENT => {
            let args: proto::HistoryTraceEventParams = params_req(p).map_err(invalid)?;
            let lua_args = serde_json::to_value(LuaTraceEvent {
                session_id: args.session_id,
                event_id: args.event_id,
                seq: args.seq,
            })
            .map_err(|e| internal(e.into()))?;
            let raw = run_store(host, "trace_event", lua_args).await.map_err(internal)?;
            roundtrip::<proto::HistoryEventTrace>(raw).map_err(internal)
        }
        _ => Err(rpc_err(codes::METHOD_NOT_FOUND, format!("unknown history method `{method}`"))),
    }
}
