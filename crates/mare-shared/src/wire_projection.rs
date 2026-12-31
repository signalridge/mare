//! Zero-overhead out-of-process wire projection hook stored in Lua `app_data`.
//!
//! Populated once by `mare_binding::projection::install` and read by core out-of-process
//! exit points (the event log, RPC `Conn::send`, process streams, headless, and ACP).
//! When no sensitive values have ever been registered in the VM, `has_entries` is `false` so
//! callers skip locking and JSON traversal completely.

use std::sync::{
    Arc, RwLock,
    atomic::{AtomicBool, Ordering},
};

use mlua::Lua;
use serde_json::Value;

type JsonProjectFn = Arc<dyn Fn(&mut Value) + Send + Sync>;
type JsonKeyCheckFn = Arc<dyn Fn(&Value) -> Result<(), String> + Send + Sync>;
type StrProjectFn = Arc<dyn Fn(&str) -> String + Send + Sync>;
type BytesProjectFn = Arc<dyn Fn(&[u8]) -> Vec<u8> + Send + Sync>;
type StreamFactoryFn = Arc<dyn Fn() -> Box<dyn ByteStreamProjector> + Send + Sync>;
type RevisionFn = Arc<dyn Fn() -> u64 + Send + Sync>;

/// Bounded stateful byte-stream projector for chunked out-of-process pipes/PTYs.
pub trait ByteStreamProjector: Send {
    fn push(&mut self, chunk: &[u8]) -> Vec<u8>;
    fn finish(&mut self) -> Vec<u8>;
}

/// Zero-overhead per-stream wrapper that stays dormant until any secret is registered.
pub struct WireByteStream {
    projector: Option<WireProjector>,
    inner: Option<Box<dyn ByteStreamProjector>>,
}

impl WireByteStream {
    pub fn new(projector: Option<WireProjector>) -> Self {
        Self { projector, inner: None }
    }

    pub fn push(&mut self, chunk: &[u8]) -> Vec<u8> {
        if let Some(stream) = &mut self.inner {
            return stream.push(chunk);
        }
        if let Some(proj) = self.projector.as_ref().filter(|p| p.is_active()) {
            let mut stream = (proj.stream_fn)();
            let out = stream.push(chunk);
            self.inner = Some(stream);
            return out;
        }
        chunk.to_vec()
    }

    pub fn finish(&mut self) -> Vec<u8> {
        self.inner.take().map(|mut s| s.finish()).unwrap_or_default()
    }
}

/// VM-local hook registered by `mare-binding` and invoked by kernel/CLI out-of-process boundaries.
#[derive(Clone)]
pub struct WireProjector {
    has_entries: Arc<AtomicBool>,
    json_fn: JsonProjectFn,
    key_check_fn: JsonKeyCheckFn,
    str_fn: StrProjectFn,
    bytes_fn: BytesProjectFn,
    stream_fn: StreamFactoryFn,
    revision_fn: RevisionFn,
}

impl WireProjector {
    pub fn new(
        has_entries: Arc<AtomicBool>,
        json_fn: JsonProjectFn,
        str_fn: StrProjectFn,
        bytes_fn: BytesProjectFn,
        stream_fn: StreamFactoryFn,
    ) -> Self {
        Self {
            has_entries,
            json_fn,
            key_check_fn: Arc::new(|_| Ok(())),
            str_fn,
            bytes_fn,
            stream_fn,
            revision_fn: Arc::new(|| 0),
        }
    }

    pub fn with_key_check(mut self, key_check_fn: JsonKeyCheckFn) -> Self {
        self.key_check_fn = key_check_fn;
        self
    }

    /// Track changes to the existing projection registry while an event waits to be committed.
    pub fn with_revision(mut self, revision_fn: RevisionFn) -> Self {
        self.revision_fn = revision_fn;
        self
    }

    pub fn revision(&self) -> u64 {
        (self.revision_fn)()
    }

    pub fn same_registry(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.json_fn, &other.json_fn)
    }

    #[inline]
    pub fn is_active(&self) -> bool {
        self.has_entries.load(Ordering::Acquire)
    }

    pub fn project_json(&self, value: &mut Value) {
        if self.is_active() {
            (self.json_fn)(value);
        }
    }

    /// Project both JSON object keys and recursive string values in place without key collisions.
    pub fn project_json_with_keys(&self, value: &mut Value) {
        if !self.is_active() {
            return;
        }
        fn walk(this: &WireProjector, value: &mut Value) {
            match value {
                Value::String(text) => *text = this.project_str(text),
                Value::Array(items) => {
                    for item in items {
                        walk(this, item);
                    }
                }
                Value::Object(map) => {
                    let old = std::mem::take(map);
                    for (k, mut v) in old {
                        let projected = this.project_str(&k);
                        walk(this, &mut v);
                        insert_unique_key(map, projected, v);
                    }
                }
                _ => {}
            }
        }
        walk(self, value);
    }

    /// Project a message or message list in place while preserving protocol envelope/schema keys
    /// and fixed `role` / block `type` enum values, projecting all user-controlled string fields
    /// and recursively projecting keys and values inside freeform maps.
    pub fn project_message_json(&self, value: &mut Value) {
        if !self.is_active() {
            return;
        }
        match value {
            Value::Object(map) => walk_message_obj(self, map, true),
            Value::Array(items) => {
                for item in items {
                    self.project_message_json(item);
                }
            }
            other => self.project_json_with_keys(other),
        }
    }

    pub fn check_json_keys(&self, value: &Value) -> Result<(), String> {
        if self.is_active() {
            (self.key_check_fn)(value)?;
        }
        Ok(())
    }

    pub fn project_str(&self, input: &str) -> String {
        if self.is_active() { (self.str_fn)(input) } else { input.to_owned() }
    }

    pub fn project_bytes(&self, bytes: &[u8]) -> Vec<u8> {
        if self.is_active() { (self.bytes_fn)(bytes) } else { bytes.to_vec() }
    }

    pub fn byte_stream(&self) -> WireByteStream {
        WireByteStream::new(Some(self.clone()))
    }
}

const MESSAGE_SCHEMA_KEYS: &[&str] = &[
    "role",
    "content",
    "type",
    "id",
    "tool_call_id",
    "tool_use_id",
    "tool_name",
    "name",
    "arguments",
    "input",
    "output",
    "text",
    "thinking",
    "signature",
    "summary",
    "is_error",
    "error",
    "error_kind",
    "error_code",
    "error_data",
    "original_error_kind",
    "raw_stop_reason",
    "stop_reason",
    "raw_code",
    "raw_type",
    "request_id",
    "provider",
    "model",
    "image_unsupported",
    "media_unsupported",
    "code",
    "message",
    "notification",
    "meta",
    "data",
    "source",
    "media_type",
    "mime_type",
    "url",
    "title",
    "start_index",
    "end_index",
    "citations",
    "redacted",
    "hosted",
    "result",
    "cache_control",
    "ttl",
    "timestamp",
    "created_at_ms",
    "status",
    "kind",
    "provenance",
    "path",
    "detail",
    "details",
    "display",
    "display_text",
    "custom_type",
    "mime",
    "attachment",
    "width",
    "height",
    "sha256",
    "spill_id",
    "size",
    "retrieval_hint",
    "backend",
    "duration_secs",
    "transcription",
    "provider_id",
    "model_id",
    "route",
    "native",
    "remote",
    "items",
    "usage",
    "cache_read",
    "cache_write",
    "cache_write_1h",
    "reasoning",
    "cost",
    "cost_unknown",
    "total",
    "compaction",
    "pruned",
    "preserved",
    "interrupted",
    "subscription",
    "branch_summary",
    "files",
    "turn_id",
    "input_id",
    "input_attempt_id",
    "input_source",
    "client_id",
    "transition_id",
    "peer_message",
    "context_disclosure",
    "shell",
    "turn_aborted",
    "label",
    "task",
    "phase",
    "input_context",
    "image_markers",
    "offset",
    "delta",
    "names",
    "action",
];

pub fn is_message_schema_key(key: &str) -> bool {
    MESSAGE_SCHEMA_KEYS.contains(&key)
}

pub fn is_protocol_role(role: &str) -> bool {
    matches!(role, "user" | "assistant" | "tool_result" | "system" | "developer" | "custom" | "tool")
}

pub fn is_protocol_stop_reason(reason: &str) -> bool {
    matches!(reason, "stop" | "tool_use" | "length" | "error" | "aborted" | "paused" | "filtered" | "other")
}

pub fn is_protocol_block_type(kind: &str) -> bool {
    matches!(
        kind,
        "text"
            | "thinking"
            | "tool_call"
            | "tool_use"
            | "tool_result"
            | "image"
            | "document"
            | "redacted_thinking"
            | "custom"
            | "reasoning"
            | "mention"
            | "compaction"
            | "input_text"
            | "input_image"
            | "output_text"
            | "file"
            | "refusal"
            | "audio"
            | "video"
            | "hosted"
            | "summary_text"
            | "text_delta"
            | "reasoning_delta"
            | "tool_call_start"
            | "tool_call_delta"
            | "hosted_tool_start"
            | "hosted_tool_update"
            | "hosted_tool_done"
            | "annotation"
            | "tools_selected"
            | "ephemeral"
            | "base64"
    )
}

pub fn is_known_journal_record_type(record_type: &str) -> bool {
    matches!(
        record_type,
        "session"
            | "message"
            | "tool_state"
            | "state"
            | "name"
            | "label"
            | "archive"
            | "compaction"
            | "custom"
            | "model"
            | "prune"
            | "leaf"
            | "thinking"
            | "branch_summary"
            | "usage"
            | "session_info"
    )
}

pub fn is_journal_schema_key_for_type(record_type: Option<&str>, key: &str) -> bool {
    match record_type {
        Some("session") => matches!(
            key,
            "type"
                | "version"
                | "session_id"
                | "parent_session_id"
                | "run_id"
                | "seq"
                | "label"
                | "cwd"
                | "created_at_ms"
                | "meta"
        ),
        Some("message") => matches!(
            key,
            "type"
                | "entry_id"
                | "parent_entry_id"
                | "created_at_ms"
                | "message"
                | "turn_id"
                | "input_id"
                | "transition_id"
                | "image_markers"
        ),
        Some("tool_state") => matches!(
            key,
            "type"
                | "entry_id"
                | "parent_entry_id"
                | "created_at_ms"
                | "state"
                | "tool_call_id"
                | "tool_name"
                | "name"
                | "side_effect"
                | "idempotent"
                | "status"
                | "phase"
                | "error"
                | "result"
                | "reason"
        ),
        Some("state") => matches!(key, "type" | "state" | "ok" | "created_at_ms"),
        Some("name") => matches!(key, "type" | "name" | "created_at_ms"),
        Some("label") => {
            matches!(key, "type" | "entry_id" | "parent_entry_id" | "target_entry_id" | "label" | "created_at_ms")
        }
        Some("archive") => matches!(key, "type" | "archived" | "created_at_ms"),
        Some("compaction") => matches!(
            key,
            "type"
                | "entry_id"
                | "parent_entry_id"
                | "first_kept_entry_id"
                | "summary"
                | "tokens_before"
                | "tokens_after"
                | "token_basis"
                | "method"
                | "range"
                | "preserved"
                | "remote"
                | "projections"
                | "from_hook"
                | "details"
                | "created_at_ms"
        ),
        Some("custom") => matches!(
            key,
            "type"
                | "entry_id"
                | "parent_entry_id"
                | "kind"
                | "provenance"
                | "data"
                | "at_entry_id"
                | "scope"
                | "created_at_ms"
        ),
        Some("model") => matches!(
            key,
            "type"
                | "entry_id"
                | "parent_entry_id"
                | "model"
                | "provider"
                | "model_id"
                | "effort"
                | "at_entry_id"
                | "created_at_ms"
        ),
        Some("prune") => matches!(
            key,
            "type"
                | "entry_id"
                | "parent_entry_id"
                | "target_entry_ids"
                | "method"
                | "tokens_before"
                | "tokens_after"
                | "created_at_ms"
        ),
        Some("leaf") => matches!(key, "type" | "leaf_entry_id" | "target_entry_id" | "created_at_ms"),
        Some("thinking") => {
            matches!(key, "type" | "entry_id" | "parent_entry_id" | "thinking_level" | "effort" | "created_at_ms")
        }
        Some("branch_summary") => matches!(
            key,
            "type"
                | "entry_id"
                | "parent_entry_id"
                | "from_id"
                | "from_entry_id"
                | "summary"
                | "details"
                | "files"
                | "from_hook"
                | "created_at_ms"
        ),
        Some("usage") => matches!(key, "type" | "entry_id" | "parent_entry_id" | "usage" | "cost" | "created_at_ms"),
        Some("session_info") => matches!(key, "type" | "entry_id" | "parent_entry_id" | "name" | "created_at_ms"),
        _ => matches!(key, "type" | "entry_id" | "parent_entry_id" | "created_at_ms"),
    }
}

pub fn is_journal_state_preserved_for_type(record_type: Option<&str>, state: &str) -> bool {
    match record_type {
        Some("state") => matches!(state, "running" | "closed"),
        Some("tool_state") => matches!(state, "prepared" | "started" | "completed"),
        _ => false,
    }
}

fn insert_unique_key(map: &mut serde_json::Map<String, Value>, key: String, value: Value) {
    if !map.contains_key(&key) {
        map.insert(key, value);
        return;
    }
    let mut n = 2usize;
    loop {
        let candidate = format!("{key}#{n}");
        if !map.contains_key(&candidate) {
            map.insert(candidate, value);
            break;
        }
        n += 1;
    }
}

fn walk_message_content(projector: &WireProjector, value: &mut Value) {
    match value {
        Value::String(text) => *text = projector.project_str(text),
        Value::Array(items) => {
            for item in items {
                match item {
                    Value::Object(block) => walk_message_obj(projector, block, false),
                    other => projector.project_json_with_keys(other),
                }
            }
        }
        other => projector.project_json_with_keys(other),
    }
}

fn walk_message_nested(projector: &WireProjector, value: &mut Value) {
    match value {
        Value::Object(map) => walk_message_obj(projector, map, false),
        Value::Array(items) => {
            for item in items {
                walk_message_nested(projector, item);
            }
        }
        other => projector.project_json_with_keys(other),
    }
}

fn walk_message_obj(projector: &WireProjector, map: &mut serde_json::Map<String, Value>, is_top_message: bool) {
    let old = std::mem::take(map);
    let mut extra = Vec::new();
    for (k, mut v) in old {
        if !is_message_schema_key(&k) {
            extra.push((k, v));
            continue;
        }
        match k.as_str() {
            "role" => {
                if !(is_top_message && matches!(&v, Value::String(s) if is_protocol_role(s))) {
                    projector.project_json_with_keys(&mut v);
                }
            }
            "type" => {
                if !matches!(&v, Value::String(s) if is_protocol_block_type(s)) {
                    projector.project_json_with_keys(&mut v);
                }
            }
            "stop_reason" => {
                if !(is_top_message && matches!(&v, Value::String(s) if is_protocol_stop_reason(s))) {
                    projector.project_json_with_keys(&mut v);
                }
            }
            "content" | "items" | "summary" => walk_message_content(projector, &mut v),
            "remote" | "source" | "cache_control" | "error_data" | "usage" | "citations" => {
                walk_message_nested(projector, &mut v);
            }
            _ => projector.project_json_with_keys(&mut v),
        }
        map.insert(k, v);
    }
    for (k, mut v) in extra {
        let projected_k = projector.project_str(&k);
        projector.project_json_with_keys(&mut v);
        insert_unique_key(map, projected_k, v);
    }
}

/// Shared slot held by `Kernel` / `EventLog` so pure-Rust events bind eagerly regardless of
/// `projection::install` vs `Kernel::new` initialization order.
#[derive(Clone, Default)]
pub struct WireProjectorSlot(Arc<RwLock<Option<WireProjector>>>);

impl WireProjectorSlot {
    pub fn set(&self, projector: WireProjector) {
        *self.0.write().expect("wire projector slot lock") = Some(projector);
    }

    pub fn get(&self) -> Option<WireProjector> {
        self.0.read().expect("wire projector slot lock").clone()
    }

    #[inline]
    pub fn active(&self) -> Option<WireProjector> {
        self.0.read().expect("wire projector slot lock").as_ref().filter(|p| p.is_active()).cloned()
    }
}

/// Return (or initialize) the VM's shared wire projector slot in `lua.app_data`.
pub fn hook_slot(lua: &Lua) -> WireProjectorSlot {
    if let Some(slot) = lua.app_data_ref::<WireProjectorSlot>() {
        return (*slot).clone();
    }
    let slot = WireProjectorSlot::default();
    lua.set_app_data(slot.clone());
    slot
}

/// Register the VM-local wire projector hook in `lua.app_data`.
pub fn install(lua: &Lua, projector: WireProjector) {
    hook_slot(lua).set(projector);
}

/// Clone the VM's projector handle (preserving the zero-cost `is_active` atomic flag).
pub fn hook(lua: &Lua) -> Option<WireProjector> {
    lua.app_data_ref::<WireProjectorSlot>().and_then(|slot| slot.get())
}

/// Return the VM's projector only when sensitive entries are registered; `None` otherwise.
#[inline]
pub fn active_projector(lua: &Lua) -> Option<WireProjector> {
    lua.app_data_ref::<WireProjectorSlot>().and_then(|slot| slot.active())
}

/// Project `value` in place if sensitive entries exist in `lua`, or return without locking.
#[inline]
pub fn project_json(lua: &Lua, value: &mut Value) {
    if let Some(p) = active_projector(lua) {
        p.project_json(value);
    }
}

/// Project `input` if sensitive entries exist in `lua`, returning a fresh string when active.
pub fn project_str(lua: &Lua, input: &str) -> String {
    match active_projector(lua) {
        Some(p) => p.project_str(input),
        None => input.to_owned(),
    }
}

#[cfg(test)]
#[path = "wire_projection_tests.rs"]
mod tests;
