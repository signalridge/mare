//! Incremental byte buffers and event coalescing for streamed output.
//!
//! The coalescer keeps the event-driven 50 ms behavior of `agent/loop.lua`: a caller flushes
//! a changed key before appending the new event, and samples the clock again when it flushes.
//! It does not schedule a timer or dispatch events; those stay with the caller.

/// A growable Lua-compatible byte string. Snapshots borrow the existing bytes; materializing a
/// Lua string or taking the bytes is left to the caller at the point where they are needed.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TextBuffer(Vec<u8>);

impl mlua::UserData for TextBuffer {
    fn add_methods<M: mlua::UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method_mut("append", |_, this, bytes: mlua::LuaString| {
            this.append(bytes.as_bytes().as_ref());
            Ok(())
        });
        methods.add_method("snapshot", |lua, this, ()| lua.create_string(this.as_bytes()));
        methods.add_method_mut("clear", |_, this, ()| {
            this.clear();
            Ok(())
        });
        methods.add_method("len", |_, this, ()| Ok(this.len()));
    }
}

/// Private plugin primitive: providers decide when to materialize a complete string.
pub fn install(lua: &mlua::Lua, mare: &mlua::Table) -> mlua::Result<()> {
    mare.set("_stream_buffer", lua.create_function(|_, ()| Ok(TextBuffer::new()))?)?;
    mare.set("_stream_coalescer", lua.create_function(|_, ()| Ok(LuaCoalescer::default()))?)
}

impl TextBuffer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn append(&mut self, bytes: &[u8]) {
        self.0.extend_from_slice(bytes);
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn clear(&mut self) {
        self.0.clear();
    }

    pub fn take(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.0)
    }
}

/// The only event kinds combined by the current agent sink.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeltaKind {
    Text,
    Thinking,
    ToolCall,
}

/// One combined delta. An ID is optional independently of the event kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delta<Id> {
    pub kind: DeltaKind,
    pub id: Option<Id>,
    pub bytes: Vec<u8>,
}

#[derive(Debug)]
struct Pending<Id> {
    kind: DeltaKind,
    id: Option<Id>,
    bytes: TextBuffer,
}

/// A delta belongs to another key and was not appended. The caller must flush the old key,
/// synchronously dispatch it, then retry with the returned ID and the same kind and bytes.
#[derive(Debug, PartialEq, Eq)]
pub struct KeyChanged<Id> {
    pub id: Option<Id>,
}

/// At most one pending `(kind, id)`; no clocks, timers or callbacks are owned by this value.
///
/// Caller protocol for a delta:
/// 1. `append`; on `KeyChanged`, `flush`, dispatch it, and retry `append`.
/// 2. Call `due` with a fresh clock sample. If true, `flush` using another sample and dispatch.
///
/// For a non-delta, flush and dispatch any pending delta before dispatching the original event.
/// Flush once more when the stream returns, including on cancellation or errors as appropriate
/// for the caller. Never hold a mutable userdata borrow while invoking an external callback.
#[derive(Debug)]
pub struct DeltaCoalescer<Id> {
    pending: Option<Pending<Id>>,
    last_emit_ms: f64,
}

impl<Id> Default for DeltaCoalescer<Id> {
    fn default() -> Self {
        Self { pending: None, last_emit_ms: 0.0 }
    }
}

impl<Id: PartialEq> DeltaCoalescer<Id> {
    pub fn new() -> Self {
        Self::default()
    }

    /// Append bytes if the key matches, otherwise return the unconsumed ID without mutation.
    pub fn append(&mut self, kind: DeltaKind, id: Option<Id>, bytes: &[u8]) -> Result<(), KeyChanged<Id>> {
        if self.pending.as_ref().is_some_and(|p| p.kind != kind || p.id != id) {
            return Err(KeyChanged { id });
        }
        let p = self.pending.get_or_insert_with(|| Pending { kind, id, bytes: TextBuffer::new() });
        p.bytes.append(bytes);
        Ok(())
    }

    /// Called after an append with the current monotonic time, not by a background timer.
    pub fn due(&self, now_ms: f64) -> bool {
        self.pending.is_some() && now_ms - self.last_emit_ms >= 50.0
    }

    /// Remove the pending delta, updating the last emit time before the caller dispatches it.
    /// The clock is not sampled when no delta is pending.
    pub fn flush(&mut self, clock: impl FnOnce() -> f64) -> Option<Delta<Id>> {
        let mut p = self.pending.take()?;
        self.last_emit_ms = clock();
        Some(Delta { kind: p.kind, id: p.id, bytes: p.bytes.take() })
    }

    pub fn has_pending(&self) -> bool {
        self.pending.is_some()
    }
}

/// Lua-facing coalescer for the declared string-or-nil stream-event ID contract. The caller
/// retains a legacy path for out-of-contract Lua IDs and dispatches all callbacks itself.
#[derive(Default)]
struct LuaCoalescer(DeltaCoalescer<Vec<u8>>);

impl mlua::UserData for LuaCoalescer {
    fn add_methods<M: mlua::UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method_mut(
            "append",
            |_, this, (kind, id, bytes): (String, Option<mlua::LuaString>, mlua::LuaString)| {
                let kind = match kind.as_str() {
                    "text_delta" => DeltaKind::Text,
                    "thinking_delta" => DeltaKind::Thinking,
                    "tool_call_delta" => DeltaKind::ToolCall,
                    _ => return Err(mlua::Error::runtime("unsupported coalesced delta type")),
                };
                let id = id.map(|s| s.as_bytes().to_vec());
                Ok(this.0.append(kind, id, bytes.as_bytes().as_ref()).is_ok())
            },
        );
        methods.add_method("has_pending", |_, this, ()| Ok(this.0.has_pending()));
        methods.add_method("due", |_, this, now_ms: f64| Ok(this.0.due(now_ms)));
        methods.add_method_mut("flush", |lua, this, now_ms: f64| {
            let Some(delta) = this.0.flush(|| now_ms) else { return Ok(None) };
            let event = lua.create_table()?;
            event.set(
                "type",
                match delta.kind {
                    DeltaKind::Text => "text_delta",
                    DeltaKind::Thinking => "thinking_delta",
                    DeltaKind::ToolCall => "tool_call_delta",
                },
            )?;
            if let Some(id) = delta.id {
                event.set("id", lua.create_string(id)?)?;
            }
            event.set("delta", lua.create_string(delta.bytes)?)?;
            Ok(Some(event))
        });
    }
}

#[cfg(test)]
mod lua_tests;
#[cfg(test)]
mod tests;
