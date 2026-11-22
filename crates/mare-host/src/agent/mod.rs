//! `mare.subagent`: run an independent agent loop in a fresh Lua VM + task.
//! Sub-agents, workflows and teams are built on top of this.

mod approvals;
mod inheritance;
mod runtime;

use std::path::PathBuf;

use mlua::{Lua, Table, UserData, UserDataMethods, Value};
use tokio::sync::{Mutex as AsyncMutex, mpsc, watch};
use tokio_util::sync::CancellationToken;

use crate::Host;
use crate::agent_registry::{AgentEntry, AgentInfo, AgentRegistry, AgentStatus, now_ms, try_send_steer};
use mare_kernel::TapEvent;
use mare_shared::lua::{HISTORY_LOSSLESS_MAX_NODES, json_to_lua, json_to_lua_lossless_bounded, lua_to_json, rt_err};

use approvals::origin_of;
use inheritance::{apply_inheritance, validate_and_resolve_history_model};
use runtime::{ChildEndMeta, ChildRuntimeArgs, parent_session_identity, spawn_child_thread};

pub use crate::approvals::child_events::{ChildApproval, ChildEvent, ChildEventsRx};

/// The host that owns this VM, so `mare.subagent.spawn` can read the parent's permission preset.
pub struct ParentHost(pub std::sync::Weak<Host>);
pub struct ChildEvents(pub mpsc::UnboundedSender<ChildEvent>);
#[derive(Default)]
struct ChildBindingMap {
    by_id: std::collections::HashMap<u64, serde_json::Value>,
    by_session: std::collections::HashMap<String, serde_json::Value>,
}
struct ChildBindings(std::sync::Mutex<ChildBindingMap>);
static NEXT_CHILD: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ChildError {
    Cancelled,
    Failed(String),
}

impl std::fmt::Display for ChildError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => f.write_str("cancelled"),
            Self::Failed(s) => f.write_str(s),
        }
    }
}

pub struct AgentHandle {
    id: String,
    info: AgentInfo,
    events: AsyncMutex<mpsc::Receiver<TapEvent>>,
    result: watch::Receiver<Option<Result<serde_json::Value, ChildError>>>,
    cancel: CancellationToken,
    steer: mpsc::Sender<(String, Option<String>)>,
}

impl UserData for AgentHandle {
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_method("session_id", |_, this, ()| Ok(this.id.clone()));
        m.add_method("info", |lua, this, ()| {
            json_to_lua_lossless_bounded(
                lua,
                &serde_json::to_value(&this.info).map_err(rt_err)?,
                HISTORY_LOSSLESS_MAX_NODES,
            )
        });
        // next_event() -> {name, payload} | nil when finished
        m.add_async_method("next_event", |lua, this, ()| async move {
            match this.events.lock().await.recv().await {
                Some(ev) => {
                    let t = lua.create_table()?;
                    t.set("name", ev.name)?;
                    t.set("payload", json_to_lua(&lua, &ev.payload)?)?;
                    Ok(Value::Table(t))
                }
                None => Ok(Value::Nil),
            }
        });
        // wait() -> result {text, messages, usage} (raises on failure)
        m.add_async_method("wait", |lua, this, ()| async move {
            // Completion belongs to the handle, never to an individual waiter. Each call
            // owns its subscription, so cancellation cannot consume a receiver or retain
            // an exclusive lock needed by a later Lua coroutine.
            let mut receiver = this.result.clone();
            let result = receiver
                .wait_for(Option::is_some)
                .await
                .map(|value| value.clone().unwrap())
                .unwrap_or_else(|_| Err(ChildError::Failed("agent task dropped".into())));
            match result {
                Ok(v) => json_to_lua(&lua, &v),
                Err(e) => Err(rt_err(e.to_string())),
            }
        });
        m.add_method("cancel", |_, this, ()| {
            this.cancel.cancel();
            Ok(())
        });
        m.add_method("steer", |lua, this, text: String| {
            try_send_steer(&this.steer, text, peer_caller_source(lua)).map_err(rt_err)
        });
    }
}

fn peer_caller_source(lua: &Lua) -> Option<String> {
    let caller = mare_kernel::current_export_caller()?;
    let is_peer = lua
        .app_data_ref::<std::sync::Weak<mare_kernel::KernelInner>>()
        .and_then(|w| mare_kernel::Kernel::from_weak(&w))
        .is_some_and(|k| k.is_peer_caller(Some(caller)));
    is_peer.then(|| "peer".to_string())
}

fn resolve_cwd(lua: &Lua, spec: &serde_json::Value) -> PathBuf {
    spec.get("cwd").and_then(|v| v.as_str()).map(PathBuf::from).unwrap_or_else(|| {
        lua.globals()
            .get::<Table>("mare")
            .and_then(|m| m.get::<String>("cwd"))
            .map(PathBuf::from)
            .unwrap_or_else(|_| std::env::current_dir().unwrap_or_default())
    })
}

/// spawn{prompt, model, effort, system, cwd, config = {plugins = {...}}, tools = {"read",...},
///       messages = {...} (fork history), plugins_only = bool}
fn spawn(lua: &Lua, opts: Table) -> mlua::Result<AgentHandle> {
    let spec = lua_to_json(lua, Value::Table(opts))?;
    let (handle, _) = spawn_with_spec(lua, spec)?;
    Ok(handle)
}

fn spawn_with_spec(lua: &Lua, mut spec: serde_json::Value) -> mlua::Result<(AgentHandle, AgentInfo)> {
    if let Some(src) = peer_caller_source(lua) {
        if let Some(obj) = spec.as_object_mut() {
            obj.insert("source".into(), serde_json::Value::String(src));
        } else {
            return Err(rt_err("spawn requires an options table"));
        }
    }
    let prompt = spec
        .get("prompt")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .ok_or_else(|| rt_err("spawn requires a string prompt"))?;
    let registry = lua.app_data_ref::<AgentRegistry>().map(|r| r.clone()).unwrap_or_default();
    let requested_name = spec.get("name").and_then(|v| v.as_str()).map(str::to_string);
    let name_reservation = registry.reserve_name(requested_name.as_deref()).map_err(rt_err)?;
    let (scope, reservation) = lua
        .app_data_ref::<crate::agent_tree::Scope>()
        .ok_or_else(|| rt_err("agent tree unavailable"))?
        .reserve()
        .map_err(rt_err)?;
    let cwd = resolve_cwd(lua, &spec);
    let (parent_policy, config, carried) = apply_inheritance(lua, &mut spec)?;
    let history_model = validate_and_resolve_history_model(lua, &spec)?;

    let (ev_tx, ev_rx) = mpsc::channel(mare_kernel::SESSION_LOG_CAPACITY);
    let (res_tx, res_rx) = watch::channel(None);
    let child_id = NEXT_CHILD.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let lifecycle = lua.app_data_ref::<ChildEvents>().map(|c| c.0.clone());
    let parent_session = parent_session_identity(lua)?;
    let transcript = match &parent_session {
        Some(parent) if parent.children_dir.is_some() => Some(crate::child_transcript::Transcript::create(
            parent.children_dir.as_deref().unwrap(),
            &parent.id,
            &cwd,
            &spec,
        )?),
        _ => None,
    };
    let transcript_id = transcript.as_ref().map(|t| t.id.clone());
    if let (Some(parent), Some(id), Some(bindings)) =
        (&parent_session, &transcript_id, lua.app_data_ref::<ChildBindings>())
    {
        let binding = serde_json::json!({
            "child_session_id": id, "parent_session": parent.id, "parent_generation": parent.generation
        });
        let mut guard = bindings.0.lock().unwrap();
        guard.by_id.insert(child_id, binding.clone());
        guard.by_session.insert(id.clone(), binding);
    }

    let session_id = transcript_id.clone().unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let agent_id = format!("agent-{child_id}");
    let label = spec.get("label").or_else(|| spec.get("name")).and_then(|v| v.as_str()).map(str::to_string);
    let run_id = spec.get("run_id").and_then(|v| v.as_str()).map(str::to_string);
    let seq = spec.get("seq").and_then(|v| v.as_u64());
    let mut origin = origin_of(child_id, &spec);
    let task = origin.get("task").and_then(|v| v.as_str()).map(str::to_string);
    let parent_identity = parent_session.as_ref().map(|p| (p.id.clone(), p.generation.clone()));
    if let Some(tx) = &lifecycle {
        let _ = tx.send(ChildEvent::Start {
            id: child_id,
            agent_id: agent_id.clone(),
            name: requested_name.clone(),
            label: label.clone(),
            run_id: run_id.clone(),
            seq,
            task: task.clone(),
            parent_session: parent_identity.clone(),
            child_session_id: transcript_id.clone(),
        });
    }
    if let Some(parent) = &parent_session {
        origin["parent_session"] = parent.id.clone().into();
        origin["parent_generation"] = parent.generation.clone().into();
    }
    if let Some(id) = &transcript_id {
        origin["child_session_id"] = id.clone().into();
    }
    let shares_rules = crate::approvals::shared_rule::shares_parent_rules(&spec);
    let parent_net_approver = mare_binding::netauth::approver(lua);
    if spec.get("agent_label").is_none()
        && let Some(l) = origin.get("label").cloned()
    {
        spec["agent_label"] = l;
    }

    let (steer_tx, steer_rx) = mpsc::channel::<(String, Option<String>)>(crate::agent_registry::STEER_QUEUE_CAPACITY);
    let cancel = scope.cancel.clone();
    let entry_info = AgentInfo {
        session_id: session_id.clone(),
        name: requested_name.clone(),
        label: label.clone(),
        run_id: run_id.clone(),
        seq,
        task,
        parent_session_id: parent_session.as_ref().map(|p| p.id.clone()),
        status: AgentStatus::Running,
        started_at_ms: now_ms(),
        ended_at_ms: None,
        error: None,
    };
    registry.insert(
        name_reservation,
        AgentEntry {
            info: entry_info.clone(),
            result_rx: res_rx.clone(),
            cancel: cancel.clone(),
            steer: steer_tx.clone(),
            collected: false,
        },
    );
    // A child agent gets its own VM, owned by its own thread + single-threaded runtime (the
    // actor model again); it talks to the parent only through Send channels.
    spawn_child_thread(ChildRuntimeArgs {
        prompt,
        cwd,
        spec,
        config,
        history_model,
        parent_policy,
        carried,
        scope,
        reservation,
        parent_net_approver,
        transcript,
        origin,
        shares_rules,
        cancel: cancel.clone(),
        ev_tx,
        steer_rx,
        res_tx,
        lifecycle,
        registry,
        meta: ChildEndMeta {
            child_id,
            session_id: session_id.clone(),
            agent_id,
            name: requested_name,
            label,
            run_id,
            seq,
            parent_session: parent_identity,
            child_session_id: transcript_id,
        },
    })?;
    Ok((
        AgentHandle {
            id: session_id,
            info: entry_info.clone(),
            events: AsyncMutex::new(ev_rx),
            result: res_rx,
            cancel,
            steer: steer_tx,
        },
        entry_info,
    ))
}

fn registry(lua: &Lua) -> mlua::Result<AgentRegistry> {
    lua.app_data_ref::<AgentRegistry>().map(|r| r.clone()).ok_or_else(|| rt_err("subagent registry unavailable"))
}

const SUBAGENT_TABLE_KEY: &str = "mare.subagent_table";

pub(crate) fn subagent_table(lua: &Lua) -> mlua::Result<Table> {
    lua.named_registry_value(SUBAGENT_TABLE_KEY)
}

pub fn install(lua: &Lua, mare: &Table) -> mlua::Result<()> {
    let (tx, rx) = mpsc::unbounded_channel();
    lua.set_app_data(AgentRegistry::default());
    lua.set_app_data(ChildEvents(tx));
    lua.set_app_data(ChildBindings(std::sync::Mutex::new(ChildBindingMap::default())));
    lua.set_app_data(ChildEventsRx(std::sync::Mutex::new(Some(rx))));
    let t = lua.create_table()?;
    t.set("spawn", lua.create_function(spawn)?)?;
    t.set(
        "list",
        lua.create_function(|lua, ()| {
            let list = lua.app_data_ref::<AgentRegistry>().map(|r| r.list()).unwrap_or_default();
            json_to_lua_lossless_bounded(lua, &serde_json::to_value(list).map_err(rt_err)?, HISTORY_LOSSLESS_MAX_NODES)
        })?,
    )?;
    t.set(
        "get",
        lua.create_function(|lua, id: String| {
            let item = lua.app_data_ref::<AgentRegistry>().and_then(|r| r.get(&id));
            match item {
                Some(info) => json_to_lua_lossless_bounded(
                    lua,
                    &serde_json::to_value(info).map_err(rt_err)?,
                    HISTORY_LOSSLESS_MAX_NODES,
                ),
                None => Ok(Value::Nil),
            }
        })?,
    )?;
    t.set(
        "wait",
        lua.create_async_function(|lua, (id, opts): (String, Option<Table>)| async move {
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
        })?,
    )?;
    t.set(
        "steer",
        lua.create_function(|lua, (id, text): (String, String)| {
            registry(lua)?.steer_with(&id, text, peer_caller_source(lua)).map_err(rt_err)
        })?,
    )?;
    t.set("cancel", lua.create_function(|lua, id: String| registry(lua)?.cancel(&id).map_err(rt_err))?)?;
    // Only bindings minted by this host are eligible to join a live row to a transcript.
    t.set(
        "identity",
        lua.create_function(|lua, id: Value| {
            let binding = lua.app_data_ref::<ChildBindings>().and_then(|b| {
                let guard = b.0.lock().ok()?;
                match id {
                    Value::String(ref s) => guard.by_session.get(&*s.to_str().ok()?).cloned(),
                    Value::Integer(n) if n >= 0 => guard.by_id.get(&(n as u64)).cloned(),
                    _ => None,
                }
            });
            match binding {
                Some(binding) => json_to_lua(lua, &binding),
                None => Ok(Value::Nil),
            }
        })?,
    )?;
    // what of a config value would not reach a sub-agent's VM (functions it can't carry)
    t.set("uncarried", lua.create_function(|lua, v: Value| mare_shared::carry::uncarried(lua, v))?)?;
    crate::approvals::proposed_rule::install(lua, &t)?;
    lua.set_named_registry_value(SUBAGENT_TABLE_KEY, t.clone())?;
    mare.set(mare_plugin::SUBAGENT_GLOBAL_NAME, t)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use mlua::ObjectLike;
    use std::{
        future::Future,
        task::{Context, Poll, Waker},
    };

    fn assert_pending(future: std::pin::Pin<&mut impl Future>) {
        assert!(matches!(future.poll(&mut Context::from_waker(Waker::noop())), Poll::Pending));
    }

    async fn cancelled_wait_preserves_result(outcome: Option<Result<serde_json::Value, String>>) {
        let lua = Lua::new();
        let (tx, rx) = watch::channel(None);
        let (_events_tx, events) = mpsc::channel(1);
        let (steer, _steer_rx) = mpsc::channel(crate::agent_registry::STEER_QUEUE_CAPACITY);
        let cancel = CancellationToken::new();
        let handle = lua
            .create_userdata(AgentHandle {
                id: "child-1".into(),
                info: AgentInfo {
                    session_id: "child-1".into(),
                    name: None,
                    label: None,
                    run_id: None,
                    seq: None,
                    task: None,
                    parent_session_id: None,
                    status: AgentStatus::Running,
                    started_at_ms: 0,
                    ended_at_ms: None,
                    error: None,
                },
                events: AsyncMutex::new(events),
                result: rx,
                cancel: cancel.clone(),
                steer,
            })
            .unwrap();
        let mut first = Box::pin(handle.call_async_method::<Value>("wait", ()));
        let mut second = Box::pin(handle.call_async_method::<Value>("wait", ()));
        assert_pending(first.as_mut());
        assert_pending(second.as_mut());
        drop(first);
        // Cancellation only drops this wait; the child and the second waiter remain live.
        assert!(!cancel.is_cancelled());
        assert_pending(second.as_mut());
        let expected = outcome.clone().unwrap_or_else(|| Err("agent task dropped".into()));
        match outcome {
            Some(result) => {
                tx.send(Some(result.map_err(ChildError::Failed))).unwrap();
            }
            None => drop(tx),
        }
        let result = second.await;
        let repeated = handle.call_async_method::<Value>("wait", ()).await;
        for actual in [result, repeated] {
            match &expected {
                Ok(value) => assert_eq!(lua_to_json(&lua, actual.unwrap()).unwrap(), *value),
                Err(error) => assert!(actual.unwrap_err().to_string().contains(error)),
            }
        }
    }

    #[tokio::test]
    async fn cancelled_agent_wait_preserves_completion() {
        cancelled_wait_preserves_result(Some(Ok(serde_json::json!({"text": "finished"})))).await;
    }

    #[tokio::test]
    async fn cancelled_agent_wait_preserves_error() {
        cancelled_wait_preserves_result(Some(Err("child failed".into()))).await;
    }

    #[tokio::test]
    async fn cancelled_agent_wait_preserves_sender_drop() {
        cancelled_wait_preserves_result(None).await;
    }

    #[tokio::test]
    async fn mare_subagent_large_history_identity_and_timeout_validation() {
        let lua = Lua::new();
        let mare = lua.create_table().unwrap();
        lua.globals().set("mare", mare.clone()).unwrap();
        install(&lua, &mare).unwrap();

        let reg = lua.app_data_ref::<AgentRegistry>().unwrap().clone();
        // Big child (> 10,000 JSON nodes across messages)
        let res = reg.reserve_name(Some("big-child")).unwrap();
        let (res_tx, res_rx) = watch::channel(None);
        let (steer, _steer_rx) = mpsc::channel(crate::agent_registry::STEER_QUEUE_CAPACITY);
        reg.insert(
            res,
            AgentEntry {
                info: AgentInfo {
                    session_id: "big-session-id".into(),
                    name: Some("big-child".into()),
                    label: None,
                    run_id: None,
                    seq: None,
                    task: None,
                    parent_session_id: None,
                    status: AgentStatus::Running,
                    started_at_ms: 0,
                    ended_at_ms: None,
                    error: None,
                },
                result_rx: res_rx,
                cancel: CancellationToken::new(),
                steer,
                collected: false,
            },
        );
        let big_msgs: Vec<serde_json::Value> = (0..2_500)
            .map(|i| serde_json::json!({ "role": "user", "content": [{ "type": "text", "text": i }] }))
            .collect();
        reg.mark_finished("big-session-id", AgentStatus::Completed, None);
        res_tx.send(Some(Ok(serde_json::json!({ "text": "big-ok", "messages": big_msgs, "usage": null })))).unwrap();

        // Populate ChildBindings for both numeric child_id and session_id string.
        {
            let bindings = lua.app_data_ref::<ChildBindings>().unwrap();
            let mut g = bindings.0.lock().unwrap();
            let b = serde_json::json!({
                "child_session_id": "big-session-id",
                "parent_session": "parent-1",
                "parent_generation": "gen-1"
            });
            g.by_id.insert(7, b.clone());
            g.by_session.insert("big-session-id".into(), b);
        }

        // Running child for zero-timeout check
        let run_res = reg.reserve_name(Some("slow-child")).unwrap();
        let (_run_tx, run_rx) = watch::channel(None);
        let (run_steer, _run_steer_rx) = mpsc::channel(crate::agent_registry::STEER_QUEUE_CAPACITY);
        reg.insert(
            run_res,
            AgentEntry {
                info: AgentInfo {
                    session_id: "slow-session-id".into(),
                    name: Some("slow-child".into()),
                    label: None,
                    run_id: None,
                    seq: None,
                    task: None,
                    parent_session_id: None,
                    status: AgentStatus::Running,
                    started_at_ms: 0,
                    ended_at_ms: None,
                    error: None,
                },
                result_rx: run_rx,
                cancel: CancellationToken::new(),
                steer: run_steer,
                collected: false,
            },
        );

        let (msg_len, usage_nil, id_by_str, id_by_num, zero_to, neg_err): (
            usize,
            bool,
            String,
            String,
            bool,
            String,
        ) = lua
            .load(
                r#"
                local w = mare.subagent.wait("big-child")
                assert(w.text == "big-ok")
                local by_s = mare.subagent.identity("big-session-id")
                local by_n = mare.subagent.identity(7)
                local z = mare.subagent.wait("slow-child", { timeout_ms = 0 })
                local ok_neg, err_neg = pcall(mare.subagent.wait, "big-child", { timeout_ms = -1 })
                assert(not ok_neg)
                return #w.messages, w.usage == nil, by_s.child_session_id, by_n.child_session_id, z.timed_out, tostring(err_neg)
                "#,
            )
            .eval_async()
            .await
            .unwrap();
        assert_eq!(msg_len, 2_500);
        assert!(usage_nil);
        assert_eq!(id_by_str, "big-session-id");
        assert_eq!(id_by_num, "big-session-id");
        assert!(zero_to);
        assert!(neg_err.contains("timeout_ms"), "{neg_err}");
    }
}
