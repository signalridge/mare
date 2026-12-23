//! The Lua userdata handed back to callers: `mare.SubagentHandle` for a running child and
//! `mare.SubagentTranscriptReader` for reading a child transcript.

use mlua::{UserData, UserDataRegistry, Value};
use tokio::sync::{Mutex as AsyncMutex, mpsc, watch};
use tokio_util::sync::CancellationToken;

use crate::agent_registry::{AgentInfo, ChildTranscriptOpen, ChildTranscriptSnapshot, SteerMessage, try_send_steer};
use mare_kernel::TapEvent;
use mare_shared::lua::{HISTORY_LOSSLESS_MAX_NODES, json_to_lua, json_to_lua_lossless_bounded, rt_err};

use super::inheritance::parent_permission_sync;
use super::{ChildError, peer_caller_source};

pub struct AgentHandle {
    pub(super) id: String,
    pub(super) info: AgentInfo,
    pub(super) events: AsyncMutex<mpsc::Receiver<TapEvent>>,
    pub(super) result: watch::Receiver<Option<Result<serde_json::Value, ChildError>>>,
    pub(super) cancel: CancellationToken,
    pub(super) cancel_scope: Option<crate::agent_tree::Scope>,
    pub(super) inherits_parent_preset: bool,
    pub(super) steer: mpsc::Sender<SteerMessage>,
}

impl UserData for AgentHandle {
    fn register(m: &mut UserDataRegistry<Self>) {
        use mare_shared::lua::reg;
        reg::sync_method(m, "mare.SubagentHandle", "subagent_id", |_, this, ()| Ok(this.id.clone()));
        reg::sync_method(m, "mare.SubagentHandle", "info", |lua, this, ()| {
            json_to_lua_lossless_bounded(
                lua,
                &serde_json::to_value(&this.info).map_err(rt_err)?,
                HISTORY_LOSSLESS_MAX_NODES,
            )
        });
        // next_event() -> {name, payload} | nil when finished
        reg::async_method(m, "mare.SubagentHandle", "next_event", |lua, this, ()| async move {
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
        reg::async_method(m, "mare.SubagentHandle", "wait", |lua, this, ()| async move {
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
                Err(ChildError::Cancelled) => Err(mlua::Error::external(mare_shared::errors::Coded {
                    code: "cancelled",
                    message: "cancelled".into(),
                })),
                Err(ChildError::Failed(msg)) => Err(rt_err(msg)),
            }
        });
        reg::sync_method(m, "mare.SubagentHandle", "cancel", |_, this, ()| {
            if let Some(scope) = &this.cancel_scope {
                scope.cancel_as("parent");
            } else {
                this.cancel.cancel();
            }
            Ok(())
        });
        reg::sync_method(m, "mare.SubagentHandle", "steer", |lua, this, text: String| {
            let sync = match (this.inherits_parent_preset, this.cancel_scope.as_ref()) {
                (true, Some(scope)) => Some(parent_permission_sync(lua, scope)?),
                _ => None,
            };
            try_send_steer(&this.steer, text, peer_caller_source(lua), sync).map_err(rt_err)
        });
    }
}

pub struct SubagentTranscriptReader {
    snapshot: ChildTranscriptSnapshot,
    cursor: AsyncMutex<Option<mare_kernel::EventCursor>>,
    closed: CancellationToken,
}

impl SubagentTranscriptReader {
    pub(super) fn from_open(open: ChildTranscriptOpen) -> Self {
        match open {
            ChildTranscriptOpen::Live(attached) => Self {
                snapshot: attached.snapshot,
                cursor: AsyncMutex::new(Some(attached.cursor)),
                closed: CancellationToken::new(),
            },
            ChildTranscriptOpen::Finished(snapshot) => {
                Self { snapshot, cursor: AsyncMutex::new(None), closed: CancellationToken::new() }
            }
        }
    }
}

impl UserData for SubagentTranscriptReader {
    fn register(m: &mut UserDataRegistry<Self>) {
        use mare_shared::lua::reg;
        reg::sync_method(m, "mare.SubagentTranscriptReader", "snapshot", |lua, this, ()| {
            json_to_lua_lossless_bounded(
                lua,
                &serde_json::to_value(&this.snapshot).map_err(rt_err)?,
                HISTORY_LOSSLESS_MAX_NODES,
            )
        });
        reg::async_method(m, "mare.SubagentTranscriptReader", "next_event", |lua, this, ()| async move {
            let mut guard = this.cursor.lock().await;
            let Some(cursor) = guard.as_mut() else {
                return Ok(Value::Nil);
            };
            let next = tokio::select! {
                biased;
                _ = this.closed.cancelled() => None,
                rec = cursor.recv() => rec,
            };
            let Some(rec) = next else {
                *guard = None;
                return Ok(Value::Nil);
            };
            let t = lua.create_table()?;
            match rec {
                mare_kernel::CursorRecord::Event { event, .. } => {
                    t.set("kind", "event")?;
                    t.set("seq", event.seq)?;
                    t.set("name", event.name)?;
                    t.set("payload", json_to_lua(&lua, &event.payload)?)?;
                }
                mare_kernel::CursorRecord::Lagged { from_seq, to_seq } => {
                    t.set("kind", "cursor_lagged")?;
                    t.set("from_seq", from_seq)?;
                    t.set("to_seq", to_seq)?;
                }
                mare_kernel::CursorRecord::Dropped { count, .. } => {
                    t.set("kind", "cursor_dropped")?;
                    t.set("count", count)?;
                }
            }
            Ok(Value::Table(t))
        });
        reg::sync_method(m, "mare.SubagentTranscriptReader", "close", |_, this, ()| {
            this.closed.cancel();
            if let Ok(mut guard) = this.cursor.try_lock() {
                *guard = None;
            }
            Ok(())
        });
    }
}
