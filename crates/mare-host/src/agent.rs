//! `mare.agent`: run an independent agent loop in a fresh Lua VM + task.
//! Sub-agents, workflows and teams are built on top of this.

use std::path::PathBuf;

use mlua::{Lua, Table, UserData, UserDataMethods, Value};
use tokio::sync::{Mutex as AsyncMutex, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::{Host, HostOptions};
use mare_kernel::TapEvent;
use mare_shared::lua::{json_to_lua, lua_to_json, rt_err};

/// Lifecycle of child agents, sent to the parent host, which emits them as `agent/child-start`
/// and `agent/child-end` (the status plugin reports `working` while any runs, SPEC §5.10).
pub enum ChildEvent {
    Start { id: u64, label: Option<String> },
    End { id: u64, ok: bool },
}
pub struct ChildEvents(pub mpsc::UnboundedSender<ChildEvent>);
pub struct ChildEventsRx(pub std::sync::Mutex<Option<mpsc::UnboundedReceiver<ChildEvent>>>);
static NEXT_CHILD: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

pub struct AgentHandle {
    events: AsyncMutex<mpsc::Receiver<TapEvent>>,
    result: AsyncMutex<Option<oneshot::Receiver<Result<serde_json::Value, String>>>>,
    done: std::sync::Mutex<Option<Result<serde_json::Value, String>>>,
    cancel: CancellationToken,
    steer: mpsc::UnboundedSender<String>,
}

impl UserData for AgentHandle {
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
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
            if let Some(rx) = this.result.lock().await.take() {
                let r = rx.await.unwrap_or_else(|_| Err("agent task dropped".into()));
                *this.done.lock().unwrap() = Some(r);
            }
            match this.done.lock().unwrap().clone() {
                Some(Ok(v)) => json_to_lua(&lua, &v),
                Some(Err(e)) => Err(rt_err(e)),
                None => Ok(Value::Nil),
            }
        });
        m.add_method("cancel", |_, this, ()| {
            this.cancel.cancel();
            Ok(())
        });
        m.add_method("steer", |_, this, text: String| Ok(this.steer.send(text).is_ok()));
    }
}

/// spawn{prompt, model, effort, system, cwd, config = {plugins = {...}}, tools = {"read",...},
///       messages = {...} (fork history), plugins_only = bool}
fn spawn(lua: &Lua, opts: Table) -> mlua::Result<AgentHandle> {
    let prompt: String = opts.get("prompt")?;
    let cwd: PathBuf = opts.get::<Option<String>>("cwd")?.map(PathBuf::from).unwrap_or_else(|| {
        lua.globals()
            .get::<Table>("mare")
            .and_then(|m| m.get::<String>("cwd"))
            .map(PathBuf::from)
            .unwrap_or_else(|_| std::env::current_dir().unwrap_or_default())
    });
    let parent_policy =
        mare_binding::exec_ctx::active(lua)?.map(|a| a.policy).or_else(|| mare_binding::ossandbox::current(lua));
    let inherited_preset = match parent_policy.as_ref().map(|p| p.level) {
        Some(mare_binding::ossandbox::Level::ReadOnly) => "read-only",
        Some(mare_binding::ossandbox::Level::WorkspaceWrite) => "auto",
        _ => "full-access",
    };
    let mut spec = lua_to_json(lua, Value::Table(opts.clone()))?;
    if let Some(obj) = spec.as_object_mut() {
        obj.insert("permission_ceiling".into(), inherited_preset.into());
        obj.entry("permission").or_insert_with(|| inherited_preset.into());
    }
    // inherit parent config, overlay `config` from opts
    let mut config: serde_json::Value = lua
        .globals()
        .get::<Table>("mare")
        .and_then(|m| m.get::<Value>("config"))
        .ok()
        .and_then(|v| lua_to_json(lua, v).ok())
        .filter(|v| v.is_object())
        .unwrap_or_else(|| serde_json::json!({}));
    if let Some(over) = spec.get("config").cloned().filter(|v| v.is_object()) {
        mare_config::merge_json(&mut config, over);
    }
    for key in ["model", "effort"] {
        if let Some(v) = spec.get(key).and_then(|v| v.as_str()) {
            config[key] = serde_json::Value::String(v.into());
        }
    }
    let (ev_tx, ev_rx) = mpsc::channel(mare_kernel::TAP_CAPACITY);
    let (res_tx, res_rx) = oneshot::channel();
    let child_id = NEXT_CHILD.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let lifecycle = lua.app_data_ref::<ChildEvents>().map(|c| c.0.clone());
    if let Some(tx) = &lifecycle {
        let label = spec.get("label").or_else(|| spec.get("name")).and_then(|v| v.as_str()).map(str::to_string);
        let _ = tx.send(ChildEvent::Start { id: child_id, label });
    }
    let (steer_tx, mut steer_rx) = mpsc::unbounded_channel::<String>();
    let cancel = CancellationToken::new();
    let cancel2 = cancel.clone();
    // A child agent gets its own VM, owned by its own thread + single-threaded runtime (the
    // actor model again); it talks to the parent only through Send channels.
    std::thread::Builder::new()
        .name("mare-agent".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(rt) => rt,
                Err(e) => {
                    let _ = res_tx.send(Err(e.to_string()));
                    return;
                }
            };
            let local = tokio::task::LocalSet::new();
            let res: Result<serde_json::Value, String> = local.block_on(&rt, async move {
                let host = Host::new_child(
                    HostOptions {
                        cwd,
                        mode: mare_shared::ui::Mode::Child,
                        config,
                        load_init: false,
                        project_trusted: false,
                        args: spec.clone(),
                        no_user_plugins: false,
                    },
                    parent_policy,
                )
                .await
                .map_err(|e| e.to_string())?;
                // the child's identity (`mare.agent_id`): background jobs it starts belong to it,
                // not to the main agent (SPEC §5.7)
                if let Ok(m) = host.lua().globals().get::<Table>("mare") {
                    let _ = m.raw_set("agent_id", format!("agent-{child_id}"));
                }
                host.kernel.add_tap(ev_tx);
                let h2 = host.clone();
                let steer_task = tokio::task::spawn_local(async move {
                    while let Some(s) = steer_rx.recv().await {
                        let _ = h2.steer(&s).await;
                    }
                });
                let opts = serde_json::json!({
                    "messages": spec.get("messages").cloned().unwrap_or(serde_json::Value::Null),
                    "system": spec.get("system").cloned().unwrap_or(serde_json::Value::Null),
                    "tools": spec.get("tools").cloned().unwrap_or(serde_json::Value::Null),
                });
                let r = tokio::select! {
                    r = host.prompt(&prompt, opts) => r.map_err(|e| e.to_string()),
                    _ = cancel2.cancelled() => {
                        let _ = host.abort().await;
                        Err("cancelled".to_string())
                    }
                };
                steer_task.abort();
                host.shutdown().await;
                r
            });
            if let Some(tx) = &lifecycle {
                let _ = tx.send(ChildEvent::End { id: child_id, ok: res.is_ok() });
            }
            let _ = res_tx.send(res);
        })
        .map_err(rt_err)?;
    Ok(AgentHandle {
        events: AsyncMutex::new(ev_rx),
        result: AsyncMutex::new(Some(res_rx)),
        done: std::sync::Mutex::new(None),
        cancel,
        steer: steer_tx,
    })
}

pub fn install(lua: &Lua, mare: &Table) -> mlua::Result<()> {
    let (tx, rx) = mpsc::unbounded_channel();
    lua.set_app_data(ChildEvents(tx));
    lua.set_app_data(ChildEventsRx(std::sync::Mutex::new(Some(rx))));
    let t = lua.create_table()?;
    t.set("spawn", lua.create_function(spawn)?)?;
    mare.set("agent", t)?;
    Ok(())
}
