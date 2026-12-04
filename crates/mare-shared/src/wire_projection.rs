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
mod tests {
    use super::*;

    struct TestStream(Vec<u8>);
    impl ByteStreamProjector for TestStream {
        fn push(&mut self, chunk: &[u8]) -> Vec<u8> {
            self.0.extend_from_slice(chunk);
            Vec::new()
        }
        fn finish(&mut self) -> Vec<u8> {
            let s = String::from_utf8_lossy(&self.0).replace("SEC", "[REDACTED]");
            self.0.clear();
            s.into_bytes()
        }
    }

    #[test]
    fn inactive_and_active_wire_projector_hooks_behave_as_expected() {
        let lua = Lua::new();
        let slot = hook_slot(&lua);
        assert!(hook(&lua).is_none());
        assert!(slot.active().is_none());
        assert!(active_projector(&lua).is_none());
        let mut plain = serde_json::json!({ "text": "raw" });
        project_json(&lua, &mut plain);
        assert_eq!(plain["text"], "raw");
        assert_eq!(project_str(&lua, "raw"), "raw");

        let flag = Arc::new(AtomicBool::new(false));
        let proj = WireProjector::new(
            Arc::clone(&flag),
            Arc::new(|v| {
                if let Some(s) = v.get("text").and_then(Value::as_str).map(str::to_owned) {
                    v["text"] = Value::String(s.replace("SEC", "[REDACTED]"));
                }
            }),
            Arc::new(|s| s.replace("SEC", "[REDACTED]")),
            Arc::new(|b| String::from_utf8_lossy(b).replace("SEC", "[REDACTED]").into_bytes()),
            Arc::new(|| Box::new(TestStream(Vec::new()))),
        );
        install(&lua, proj.clone());
        assert!(hook(&lua).is_some());
        assert!(active_projector(&lua).is_none());
        assert_eq!(proj.project_bytes(b"SEC"), b"SEC");
        let mut dormant = proj.byte_stream();
        assert_eq!(dormant.push(b"plain"), b"plain");
        assert!(dormant.finish().is_empty());

        flag.store(true, Ordering::Release);
        assert!(slot.active().is_some());
        assert!(active_projector(&lua).is_some());
        let mut msg = serde_json::json!({ "text": "keep SEC" });
        project_json(&lua, &mut msg);
        assert_eq!(msg["text"], "keep [REDACTED]");
        assert_eq!(project_str(&lua, "keep SEC"), "keep [REDACTED]");
        assert_eq!(proj.project_bytes(b"keep SEC"), b"keep [REDACTED]");
        let mut active_stream = proj.byte_stream();
        assert!(active_stream.push(b"SE").is_empty());
        assert!(active_stream.push(b"C").is_empty());
        assert_eq!(active_stream.finish(), b"[REDACTED]");

        let checked = proj.with_key_check(Arc::new(|v| {
            if v.as_object().is_some_and(|m| m.keys().any(|k| k.contains("SEC"))) {
                Err("sensitive key".to_string())
            } else {
                Ok(())
            }
        }));
        assert!(checked.check_json_keys(&serde_json::json!({ "ok": "SEC" })).is_ok());
        assert!(checked.check_json_keys(&serde_json::json!({ "k-SEC": 1 })).is_err());

        let mut nested = serde_json::json!({
            "k-SEC": [{ "nested-SEC": "val-SEC" }],
            "[REDACTED]": "already",
            "SEC": "collides",
        });
        checked.project_json_with_keys(&mut nested);
        let obj = nested.as_object().unwrap();
        assert!(!obj.contains_key("k-SEC"));
        assert!(!obj.contains_key("SEC"));
        assert_eq!(obj["k-[REDACTED]"][0]["nested-[REDACTED]"], "val-[REDACTED]");
        assert_eq!(obj["[REDACTED]"], "already");
        assert_eq!(obj["[REDACTED]#2"], "collides");
    }

    #[test]
    fn project_message_json_preserves_schema_and_projects_user_fields_and_freeform_maps() {
        let flag = Arc::new(AtomicBool::new(true));
        let redact = |s: &str| {
            s.replace("role", "[R_ROLE]")
                .replace("text", "[R_TEXT]")
                .replace("user", "[R_USER]")
                .replace("SECRET", "[R_SEC]")
        };
        let proj = WireProjector::new(
            flag,
            Arc::new(|_| {}),
            Arc::new(redact),
            Arc::new(|b| b.to_vec()),
            Arc::new(|| Box::new(TestStream(Vec::new()))),
        );

        let mut msgs = serde_json::json!([
            {
                "role": "user",
                "SECRET_EXTRA": "val role SECRET",
                "content": [
                    { "type": "text", "text": "hello role SECRET" },
                    { "type": "tool_use", "id": "call-SECRET", "name": "role_tool", "input": { "role": "user", "SECRET": "v" } }
                ]
            },
            {
                "role": "tool_result",
                "tool_name": "SECRET_tool",
                "output": "out role",
                "error": "err SECRET",
                "meta": { "role": "inner", "text": "inner text" },
                "content": "string content role SECRET"
            }
        ]);
        proj.project_message_json(&mut msgs);

        assert_eq!(msgs[0]["role"], "user");
        assert!(msgs[0].get("SECRET_EXTRA").is_none());
        assert_eq!(msgs[0]["[R_SEC]_EXTRA"], "val [R_ROLE] [R_SEC]");
        assert_eq!(msgs[0]["content"][0]["type"], "text");
        assert_eq!(msgs[0]["content"][0]["text"], "hello [R_ROLE] [R_SEC]");
        assert_eq!(msgs[0]["content"][1]["type"], "tool_use");
        assert_eq!(msgs[0]["content"][1]["id"], "call-[R_SEC]");
        assert_eq!(msgs[0]["content"][1]["name"], "[R_ROLE]_tool");
        assert_eq!(msgs[0]["content"][1]["input"]["[R_ROLE]"], "[R_USER]");
        assert_eq!(msgs[0]["content"][1]["input"]["[R_SEC]"], "v");
        assert!(msgs[0]["content"][1]["input"].get("role").is_none());

        assert_eq!(msgs[1]["role"], "tool_result");
        assert_eq!(msgs[1]["tool_name"], "[R_SEC]_tool");
        assert_eq!(msgs[1]["output"], "out [R_ROLE]");
        assert_eq!(msgs[1]["error"], "err [R_SEC]");
        assert_eq!(msgs[1]["meta"]["[R_ROLE]"], "inner");
        assert_eq!(msgs[1]["meta"]["[R_TEXT]"], "inner [R_TEXT]");
        assert_eq!(msgs[1]["content"], "string content [R_ROLE] [R_SEC]");
    }

    #[test]
    fn project_message_json_preserves_extended_block_types_and_schema_keys() {
        let flag = Arc::new(AtomicBool::new(true));
        let redact = |s: &str| {
            s.replace("mention", "[R_MENTION]")
                .replace("reasoning", "[R_REASONING]")
                .replace("custom", "[R_CUSTOM]")
                .replace("compaction", "[R_COMPACTION]")
                .replace("input_text", "[R_IN_TEXT]")
                .replace("input_image", "[R_IN_IMG]")
                .replace("output_text", "[R_OUT_TEXT]")
                .replace("file", "[R_FILE]")
                .replace("refusal", "[R_REFUSAL]")
                .replace("SECRET", "[R_SEC]")
        };
        let proj = WireProjector::new(
            flag,
            Arc::new(|_| {}),
            Arc::new(redact),
            Arc::new(|b| b.to_vec()),
            Arc::new(|| Box::new(TestStream(Vec::new()))),
        );

        let mut msgs = serde_json::json!([
            {
                "role": "user",
                "turn_id": "turn-SECRET",
                "label": "lbl-SECRET",
                "task": "task-SECRET",
                "phase": "phase-SECRET",
                "input_context": { "SECRET": "v" },
                "image_markers": [{ "start": 0, "stop": 5 }],
                "content": [
                    { "type": "mention", "path": "src/mention-SECRET.rs", "name": "mention" },
                    { "type": "reasoning", "text": "reasoning SECRET" },
                    { "type": "custom", "kind": "custom", "data": { "custom": "val" } },
                    { "type": "compaction", "text": "compaction SECRET" },
                    { "type": "input_text", "text": "input_text SECRET" },
                    { "type": "input_image", "url": "https://example.com/SECRET.png", "detail": "high" },
                    { "type": "output_text", "text": "output_text SECRET" },
                    { "type": "file", "path": "file-SECRET.txt", "mime": "text/plain" },
                    { "type": "refusal", "text": "refusal SECRET" }
                ]
            },
            {
                "role": "assistant",
                "provider_id": "prov-SECRET",
                "model_id": "model-SECRET",
                "compaction": true,
                "native": { "k": "SECRET" },
                "remote": { "items": [{ "type": "compaction", "text": "remote SECRET" }] },
                "content": []
            }
        ]);
        proj.project_message_json(&mut msgs);

        assert_eq!(msgs[0]["turn_id"], "turn-[R_SEC]");
        assert_eq!(msgs[0]["label"], "lbl-[R_SEC]");
        assert_eq!(msgs[0]["task"], "task-[R_SEC]");
        assert_eq!(msgs[0]["phase"], "phase-[R_SEC]");
        assert_eq!(msgs[0]["input_context"]["[R_SEC]"], "v");
        assert!(msgs[0]["image_markers"].is_array());

        let blocks = msgs[0]["content"].as_array().unwrap();
        let expected_types = [
            "mention",
            "reasoning",
            "custom",
            "compaction",
            "input_text",
            "input_image",
            "output_text",
            "file",
            "refusal",
        ];
        for (idx, expected) in expected_types.iter().enumerate() {
            assert_eq!(blocks[idx]["type"], *expected, "block {idx} type overwritten: {}", blocks[idx]);
        }
        assert_eq!(blocks[0]["path"], "src/[R_MENTION]-[R_SEC].rs");
        assert_eq!(blocks[0]["name"], "[R_MENTION]");
        assert_eq!(blocks[1]["text"], "[R_REASONING] [R_SEC]");
        assert_eq!(blocks[2]["data"]["[R_CUSTOM]"], "val");
        assert_eq!(blocks[7]["path"], "[R_FILE]-[R_SEC].txt");
        assert_eq!(blocks[7]["mime"], "text/plain");

        assert_eq!(msgs[1]["provider_id"], "prov-[R_SEC]");
        assert_eq!(msgs[1]["model_id"], "model-[R_SEC]");
        assert_eq!(msgs[1]["compaction"], true);
        assert_eq!(msgs[1]["native"]["k"], "[R_SEC]");
        assert_eq!(msgs[1]["remote"]["items"][0]["type"], "compaction");
        assert_eq!(msgs[1]["remote"]["items"][0]["text"], "remote [R_SEC]");
    }

    #[test]
    fn schema_tables_have_no_duplicates_and_preserve_custom_and_tool_roles_and_journal_helpers() {
        let assert_unique = |slice: &[&str], name: &str| {
            let mut seen = std::collections::HashSet::new();
            for item in slice {
                assert!(seen.insert(*item), "duplicate entry {item:?} in {name}");
            }
        };
        assert_unique(MESSAGE_SCHEMA_KEYS, "MESSAGE_SCHEMA_KEYS");

        assert!(is_protocol_role("custom"));
        assert!(is_protocol_role("tool"));
        assert!(!is_protocol_role("arbitrary"));
        for reason in ["stop", "tool_use", "length", "error", "aborted", "paused", "filtered", "other"] {
            assert!(is_protocol_stop_reason(reason), "expected stop_reason {reason} to be preserved");
        }
        assert!(!is_protocol_stop_reason("arbitrary"));

        assert!(is_journal_state_preserved_for_type(Some("state"), "running"));
        assert!(is_journal_state_preserved_for_type(Some("state"), "closed"));
        assert!(!is_journal_state_preserved_for_type(Some("state"), "started"));
        assert!(is_journal_state_preserved_for_type(Some("tool_state"), "prepared"));
        assert!(is_journal_state_preserved_for_type(Some("tool_state"), "started"));
        assert!(is_journal_state_preserved_for_type(Some("tool_state"), "completed"));
        assert!(!is_journal_state_preserved_for_type(Some("tool_state"), "finished"));
        assert!(!is_journal_state_preserved_for_type(Some("tool_state"), "cancelled"));
        assert!(!is_journal_state_preserved_for_type(Some("tool_state"), "failed"));
        assert!(!is_journal_state_preserved_for_type(Some("tool_state"), "closed"));
        assert!(!is_journal_state_preserved_for_type(Some("plugin/example"), "closed"));
        assert!(!is_journal_state_preserved_for_type(Some("custom"), "closed"));
        assert!(!is_journal_state_preserved_for_type(None, "closed"));

        assert!(is_known_journal_record_type("session"));
        assert!(is_known_journal_record_type("message"));
        assert!(is_known_journal_record_type("session_info"));
        assert!(!is_known_journal_record_type("plugin/example"));

        assert!(is_journal_schema_key_for_type(Some("message"), "entry_id"));
        assert!(is_journal_schema_key_for_type(Some("message"), "message"));
        assert!(!is_journal_schema_key_for_type(Some("message"), "state"));
        assert!(is_journal_schema_key_for_type(Some("state"), "state"));
        assert!(!is_journal_schema_key_for_type(Some("custom"), "state"));
        assert!(!is_journal_schema_key_for_type(Some("plugin/example"), "state"));
        assert!(!is_journal_schema_key_for_type(Some("plugin/example"), "message"));
        assert!(is_journal_schema_key_for_type(Some("plugin/example"), "type"));
        assert!(is_journal_schema_key_for_type(Some("plugin/example"), "entry_id"));
        assert!(is_journal_schema_key_for_type(None, "created_at_ms"));
        assert!(!is_journal_schema_key_for_type(None, "state"));

        let flag = Arc::new(AtomicBool::new(true));
        let redact = |s: &str| {
            s.replace("role", "[R_ROLE]")
                .replace("custom", "[R_CUSTOM]")
                .replace("tool", "[R_TOOL]")
                .replace("provider", "[R_PROVIDER]")
                .replace("filtered", "[R_FILTERED]")
                .replace("SECRET", "[R_SEC]")
        };
        let proj = WireProjector::new(
            flag,
            Arc::new(|_| {}),
            Arc::new(redact),
            Arc::new(|b| b.to_vec()),
            Arc::new(|| Box::new(TestStream(Vec::new()))),
        );

        let mut msgs = serde_json::json!([
            {
                "role": "custom",
                "custom_type": "note/custom",
                "display": true,
                "details": { "role": "inner" },
                "content": [{ "type": "text", "text": "custom role payload SECRET", "citations": [{ "url": "https://SECRET", "title": "custom" }] }]
            },
            {
                "role": "tool",
                "error_kind": "server",
                "error_code": "llm.server",
                "error_data": { "provider": "SECRET", "raw_code": "tool-SECRET" },
                "usage": { "cache_read": 10, "cost_unknown": false },
                "content": "tool role SECRET"
            },
            {
                "role": "assistant",
                "stop_reason": "filtered",
                "raw_stop_reason": "filtered",
                "content": []
            }
        ]);
        proj.project_message_json(&mut msgs);
        assert_eq!(msgs[0]["role"], "custom");
        assert_eq!(msgs[0]["custom_type"], "note/[R_CUSTOM]");
        assert_eq!(msgs[0]["details"]["[R_ROLE]"], "inner");
        assert_eq!(msgs[0]["content"][0]["type"], "text");
        assert_eq!(msgs[0]["content"][0]["text"], "[R_CUSTOM] [R_ROLE] payload [R_SEC]");
        assert_eq!(msgs[0]["content"][0]["citations"][0]["url"], "https://[R_SEC]");
        assert_eq!(msgs[0]["content"][0]["citations"][0]["title"], "[R_CUSTOM]");

        assert_eq!(msgs[1]["role"], "tool");
        assert_eq!(msgs[1]["error_data"]["provider"], "[R_SEC]");
        assert_eq!(msgs[1]["error_data"]["raw_code"], "[R_TOOL]-[R_SEC]");
        assert_eq!(msgs[1]["usage"]["cache_read"], 10);
        assert_eq!(msgs[1]["content"], "[R_TOOL] [R_ROLE] [R_SEC]");

        assert_eq!(msgs[2]["role"], "assistant");
        assert_eq!(msgs[2]["stop_reason"], "filtered");
        assert_eq!(msgs[2]["raw_stop_reason"], "[R_FILTERED]");
    }

    #[test]
    fn project_message_json_scopes_stop_reason_and_role_to_top_level_message() {
        let flag = Arc::new(AtomicBool::new(true));
        let redact = |s: &str| {
            s.replace("filtered", "[R_FILTERED]").replace("provider", "[R_PROVIDER]").replace("user", "[R_USER]")
        };
        let proj = WireProjector::new(
            flag,
            Arc::new(|_| {}),
            Arc::new(redact),
            Arc::new(|b| b.to_vec()),
            Arc::new(|| Box::new(TestStream(Vec::new()))),
        );

        let mut msg = serde_json::json!({
            "role": "assistant",
            "stop_reason": "filtered",
            "error_data": { "stop_reason": "filtered" },
            "remote": {
                "stop_reason": "filtered",
                "items": [{ "type": "compaction", "stop_reason": "filtered" }]
            },
            "content": [
                { "type": "provider.ext", "stop_reason": "filtered", "role": "user" },
                {
                    "type": "text",
                    "text": "ok",
                    "stop_reason": "filtered",
                    "citations": [{ "url": "https://example.test", "stop_reason": "filtered" }]
                }
            ]
        });
        proj.project_message_json(&mut msg);

        assert_eq!(msg["role"], "assistant");
        assert_eq!(msg["stop_reason"], "filtered");
        assert_eq!(msg["error_data"]["stop_reason"], "[R_FILTERED]");
        assert_eq!(msg["remote"]["stop_reason"], "[R_FILTERED]");
        assert_eq!(msg["remote"]["items"][0]["type"], "compaction");
        assert_eq!(msg["remote"]["items"][0]["stop_reason"], "[R_FILTERED]");
        assert_eq!(msg["content"][0]["type"], "[R_PROVIDER].ext");
        assert_eq!(msg["content"][0]["stop_reason"], "[R_FILTERED]");
        assert_eq!(msg["content"][0]["role"], "[R_USER]");
        assert_eq!(msg["content"][1]["type"], "text");
        assert_eq!(msg["content"][1]["stop_reason"], "[R_FILTERED]");
        assert_eq!(msg["content"][1]["citations"][0]["stop_reason"], "[R_FILTERED]");
    }
}
