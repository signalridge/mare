//! Lua value walking for projection, bounded lossy/preserving copies, and marker inspection.
use mare_shared::lua::reg;
use mlua::{Lua, LuaSerdeExt, Table, Value};
use std::collections::HashSet;

use super::{PREFIX, Registry, error, registry_or_default};

/// What a walk does with a string value that is not valid UTF-8 (keys always require UTF-8).
pub(super) enum InvalidUtf8<'a> {
    /// Fail with `PROJECTION_INVALID`.
    Reject,
    /// Replace with U+FFFD and set the flag (caller emits the visible warning).
    Replace(&'a mut bool),
    /// Keep the bytes; registered values inside its valid UTF-8 runs are still projected.
    Preserve,
}

pub(super) struct WalkState<'a> {
    pub(super) seen: HashSet<usize>,
    pub(super) budget: usize,
    pub(super) invalid: InvalidUtf8<'a>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SchemaMode {
    Generic,
    Message,
    ContentBlock,
    CompactedItems,
    CompactedMessage,
    JournalEntry,
    FreeformWithProjectedRefs,
}

fn is_compacted_message_table(t: &Table) -> bool {
    let Ok(Value::String(role_s)) = t.raw_get::<Value>("role") else {
        return false;
    };
    let Ok(role) = role_s.to_str() else {
        return false;
    };
    if !mare_shared::wire_projection::is_protocol_role(&role) {
        return false;
    }
    match t.raw_get::<Value>("type") {
        Ok(Value::String(ty_s)) => ty_s.to_str().ok().as_deref() == Some("message"),
        Ok(Value::Nil) => t.raw_get::<Value>("content").ok().is_some_and(|v| !matches!(v, Value::Nil)),
        _ => false,
    }
}

pub(super) enum EntryAction {
    Preserve,
    Walk { mode: SchemaMode, force_array_mt: bool },
}

impl Registry {
    /// Classify a string-keyed field under `mode` for both Lua table walking and JSON projection.
    pub(super) fn classify_schema_field(
        &self,
        mode: SchemaMode,
        record_type: Option<&str>,
        key: &str,
        str_val: Option<&str>,
        is_container: bool,
        is_array_like: bool,
    ) -> mlua::Result<EntryAction> {
        match mode {
            SchemaMode::Generic => {
                if key.contains(PREFIX) || self.project(key) != key {
                    return Err(error("PROJECTION_INVALID: sensitive or reserved table key"));
                }
                Ok(EntryAction::Walk { mode: SchemaMode::Generic, force_array_mt: false })
            }
            SchemaMode::FreeformWithProjectedRefs => {
                if !self.is_valid_freeform_key(key) {
                    return Err(error("PROJECTION_INVALID: sensitive or reserved table key"));
                }
                Ok(EntryAction::Walk { mode: SchemaMode::FreeformWithProjectedRefs, force_array_mt: false })
            }
            SchemaMode::Message
            | SchemaMode::ContentBlock
            | SchemaMode::CompactedItems
            | SchemaMode::CompactedMessage => {
                if !mare_shared::wire_projection::is_message_schema_key(key) {
                    if !self.is_valid_freeform_key(key) {
                        return Err(error("PROJECTION_INVALID: sensitive or reserved table key"));
                    }
                    return Ok(EntryAction::Walk {
                        mode: SchemaMode::FreeformWithProjectedRefs,
                        force_array_mt: false,
                    });
                }
                let is_top_message = mode == SchemaMode::Message;
                let is_compacted_message = mode == SchemaMode::CompactedMessage;
                Ok(match key {
                    "role"
                        if (is_top_message || is_compacted_message)
                            && str_val.is_some_and(mare_shared::wire_projection::is_protocol_role) =>
                    {
                        EntryAction::Preserve
                    }
                    "type"
                        if (is_compacted_message && str_val == Some("message"))
                            || str_val.is_some_and(mare_shared::wire_projection::is_protocol_block_type) =>
                    {
                        EntryAction::Preserve
                    }
                    "stop_reason"
                        if is_top_message
                            && str_val.is_some_and(mare_shared::wire_projection::is_protocol_stop_reason) =>
                    {
                        EntryAction::Preserve
                    }
                    "items" if is_array_like => {
                        EntryAction::Walk { mode: SchemaMode::CompactedItems, force_array_mt: true }
                    }
                    "content" | "summary" | "citations" if is_array_like => {
                        EntryAction::Walk { mode: SchemaMode::ContentBlock, force_array_mt: true }
                    }
                    "remote" | "source" | "cache_control" | "error_data" | "usage" | "citations" if is_container => {
                        EntryAction::Walk { mode: SchemaMode::ContentBlock, force_array_mt: false }
                    }
                    _ => EntryAction::Walk { mode: SchemaMode::FreeformWithProjectedRefs, force_array_mt: false },
                })
            }
            SchemaMode::JournalEntry => {
                if !mare_shared::wire_projection::is_journal_schema_key_for_type(record_type, key) {
                    if !self.is_valid_freeform_key(key) {
                        return Err(error("PROJECTION_INVALID: sensitive or reserved table key"));
                    }
                    return Ok(EntryAction::Walk {
                        mode: SchemaMode::FreeformWithProjectedRefs,
                        force_array_mt: false,
                    });
                }
                Ok(match key {
                    "type" if str_val.is_some_and(mare_shared::wire_projection::is_known_journal_record_type) => {
                        EntryAction::Preserve
                    }
                    "state"
                        if str_val.is_some_and(|s| {
                            mare_shared::wire_projection::is_journal_state_preserved_for_type(record_type, s)
                        }) =>
                    {
                        EntryAction::Preserve
                    }
                    "message" if is_container && record_type == Some("message") => {
                        EntryAction::Walk { mode: SchemaMode::Message, force_array_mt: false }
                    }
                    _ => EntryAction::Walk { mode: SchemaMode::FreeformWithProjectedRefs, force_array_mt: false },
                })
            }
        }
    }
}

fn is_array_like_table(lua: &Lua, t: &Table) -> mlua::Result<bool> {
    if t.is_empty() {
        return Ok(true);
    }
    if t.raw_len() == 0 && !t.metatable().is_some_and(|mt| mt == lua.array_metatable()) {
        return Ok(false);
    }
    for pair in t.pairs::<Value, Value>() {
        let (k, _) = pair?;
        if !matches!(k, Value::Integer(i) if i > 0) {
            return Ok(false);
        }
    }
    Ok(true)
}

impl Registry {
    fn classify_table_entry(
        &self,
        lua: &Lua,
        record_type: Option<&str>,
        key: &Value,
        value: &Value,
        mode: SchemaMode,
    ) -> mlua::Result<EntryAction> {
        let Value::String(s) = key else {
            return Ok(EntryAction::Walk { mode, force_array_mt: false });
        };
        let key_str = s.to_str().map_err(|_| error("PROJECTION_INVALID: expected UTF-8 key"))?;
        let str_val = match value {
            Value::String(vs) => vs.to_str().ok(),
            _ => None,
        };
        let is_container = matches!(value, Value::Table(_));
        let is_array_like = match value {
            Value::Table(inner)
                if matches!(
                    mode,
                    SchemaMode::Message
                        | SchemaMode::ContentBlock
                        | SchemaMode::CompactedItems
                        | SchemaMode::CompactedMessage
                ) && matches!(key_str.as_ref(), "content" | "items" | "summary" | "citations") =>
            {
                is_array_like_table(lua, inner)?
            }
            _ => false,
        };
        self.classify_schema_field(mode, record_type, &key_str, str_val.as_deref(), is_container, is_array_like)
    }

    pub(super) fn walk(
        &self,
        lua: &Lua,
        v: Value,
        restore: bool,
        depth: usize,
        state: &mut WalkState<'_>,
    ) -> mlua::Result<Value> {
        self.walk_mode(lua, v, restore, depth, state, SchemaMode::Generic)
    }

    pub(super) fn walk_mode(
        &self,
        lua: &Lua,
        v: Value,
        restore: bool,
        depth: usize,
        state: &mut WalkState<'_>,
        mode: SchemaMode,
    ) -> mlua::Result<Value> {
        self.walk_mode_inner(lua, v, restore, depth, state, mode, false)
    }

    #[expect(clippy::too_many_arguments)]
    fn walk_mode_inner(
        &self,
        lua: &Lua,
        v: Value,
        restore: bool,
        depth: usize,
        state: &mut WalkState<'_>,
        mode: SchemaMode,
        force_array_mt: bool,
    ) -> mlua::Result<Value> {
        if depth > 64 {
            return Err(error("PROJECTION_LIMIT: value exceeds depth limit"));
        }
        if state.budget == 0 {
            return Err(error("PROJECTION_LIMIT: value exceeds resource limit"));
        }
        state.budget -= 1;
        match v {
            Value::String(s) => {
                let text = match s.to_str() {
                    Ok(s) => s.to_owned(),
                    Err(_) => {
                        let flag = match &mut state.invalid {
                            InvalidUtf8::Reject => return Err(error("PROJECTION_INVALID: expected UTF-8 text")),
                            InvalidUtf8::Preserve => {
                                if self.entries.is_empty() {
                                    return Ok(Value::String(s));
                                }
                                return Ok(Value::String(lua.create_string(self.project_bytes(&s.as_bytes()))?));
                            }
                            InvalidUtf8::Replace(flag) => flag,
                        };
                        let bytes = s.as_bytes();
                        **flag = true;
                        tracing::warn!(
                            byte_len = bytes.len(),
                            "projection: lossily replacing non-UTF-8 bytes in string value"
                        );
                        let replaced = String::from_utf8_lossy(&bytes).into_owned();
                        let projected = if restore { self.restore(&replaced)? } else { self.project(&replaced) };
                        return Ok(Value::String(lua.create_string(projected)?));
                    }
                };
                if !restore && self.entries.is_empty() {
                    return Ok(Value::String(s));
                }
                let projected = if restore { self.restore(&text)? } else { self.project(&text) };
                Ok(Value::String(lua.create_string(projected)?))
            }
            Value::Table(t) => {
                let id = t.to_pointer() as usize;
                if !state.seen.insert(id) {
                    return Err(error("PROJECTION_INVALID: cyclic table"));
                }
                let effective_mode = if mode == SchemaMode::CompactedItems && is_compacted_message_table(&t) {
                    SchemaMode::CompactedMessage
                } else {
                    mode
                };
                let record_type: Option<String> = (effective_mode == SchemaMode::JournalEntry)
                    .then(|| {
                        t.raw_get::<Value>("type").ok().and_then(|v| match v {
                            Value::String(s) => s.to_str().ok().map(|s| s.to_owned()),
                            _ => None,
                        })
                    })
                    .flatten();
                // Always a detached copy: callers publish it (e.g. into session memory) and may
                // keep mutating the original.
                let copy = lua.create_table()?;
                for pair in t.pairs::<Value, Value>() {
                    if state.budget == 0 {
                        return Err(error("PROJECTION_LIMIT: value exceeds resource limit"));
                    }
                    let (key, value) = pair?;
                    let projected_val =
                        match self.classify_table_entry(lua, record_type.as_deref(), &key, &value, effective_mode)? {
                            EntryAction::Preserve => {
                                if depth + 1 > 64 {
                                    return Err(error("PROJECTION_LIMIT: value exceeds depth limit"));
                                }
                                if state.budget == 0 {
                                    return Err(error("PROJECTION_LIMIT: value exceeds resource limit"));
                                }
                                state.budget -= 1;
                                value
                            }
                            EntryAction::Walk { mode: next_mode, force_array_mt: child_array_mt } => {
                                self.walk_mode_inner(lua, value, restore, depth + 1, state, next_mode, child_array_mt)?
                            }
                        };
                    copy.raw_set(key, projected_val)?;
                }
                state.seen.remove(&id);
                if effective_mode == SchemaMode::Generic {
                    copy.set_metatable(t.metatable())?;
                } else if force_array_mt || t.metatable().is_some_and(|mt| mt == lua.array_metatable()) {
                    copy.set_metatable(Some(lua.array_metatable()))?;
                } else if let Some(mt) = t.metatable()
                    && mt == mare_shared::lua_error::error_metatable(lua)?
                {
                    copy.set_metatable(Some(mt))?;
                }
                mare_shared::lua::copy_tool_schema_marker(lua, &t, &copy)?;
                Ok(Value::Table(copy))
            }
            other => Ok(other),
        }
    }
}

fn project_with_mode(lua: &Lua, value: Value, mode: SchemaMode) -> mlua::Result<Value> {
    let r = match registry_or_default(lua)? {
        Some(r) => r,
        None if mode == SchemaMode::Generic => return Ok(value),
        None => Registry::default(),
    };
    // Do not hold a Rust mutex across Lua allocation: GC may close a registration lease.
    let mut state = WalkState {
        seen: HashSet::new(),
        budget: mare_shared::lua::HISTORY_LOSSLESS_MAX_NODES,
        invalid: InvalidUtf8::Reject,
    };
    r.walk_mode(lua, value, false, 0, &mut state, mode)
}

fn project_lossy_bounded_with_mode(
    lua: &Lua,
    value: Value,
    max_nodes: usize,
    mode: SchemaMode,
) -> mlua::Result<(Value, bool)> {
    let r = registry_or_default(lua)?.unwrap_or_default();
    let mut lossy = false;
    let mut state = WalkState { seen: HashSet::new(), budget: max_nodes, invalid: InvalidUtf8::Replace(&mut lossy) };
    let projected = r.walk_mode(lua, value, false, 0, &mut state, mode)?;
    Ok((projected, lossy))
}

fn project_preserving_bounded_with_mode(
    lua: &Lua,
    value: Value,
    max_nodes: usize,
    mode: SchemaMode,
) -> mlua::Result<Value> {
    let r = registry_or_default(lua)?.unwrap_or_default();
    let mut state = WalkState { seen: HashSet::new(), budget: max_nodes, invalid: InvalidUtf8::Preserve };
    r.walk_mode(lua, value, false, 0, &mut state, mode)
}

/// Project a detached copy. Non-text userdata/functions remain opaque and are not inspected.
pub fn project(lua: &Lua, value: Value) -> mlua::Result<Value> {
    project_with_mode(lua, value, SchemaMode::Generic)
}

/// Project a detached copy with an explicit node budget and optional lossy UTF-8 replacement
/// for string values (keys still require valid UTF-8).
pub fn project_lossy_bounded(lua: &Lua, value: Value, max_nodes: usize) -> mlua::Result<(Value, bool)> {
    project_lossy_bounded_with_mode(lua, value, max_nodes, SchemaMode::Generic)
}

/// Project a detached copy with an explicit node budget, keeping non-UTF-8 string values
/// byte-for-byte (registered values in their valid runs are still projected). Keys still
/// require UTF-8. Session memory uses this: replacement happens only when a file is written.
pub fn project_preserving_bounded(lua: &Lua, value: Value, max_nodes: usize) -> mlua::Result<Value> {
    project_preserving_bounded_with_mode(lua, value, max_nodes, SchemaMode::Generic)
}

pub(super) fn contains_marker(lua: &Lua, v: Value) -> mlua::Result<bool> {
    fn contains(v: Value, seen: &mut HashSet<usize>, depth: usize) -> mlua::Result<bool> {
        if depth > 64 {
            return Err(error("PROJECTION_LIMIT: value exceeds depth limit"));
        }
        match v {
            Value::String(s) => Ok(s.to_string_lossy().contains(PREFIX)),
            Value::Table(t) => {
                if !seen.insert(t.to_pointer() as usize) {
                    return Err(error("PROJECTION_INVALID: cyclic table"));
                }
                for pair in t.pairs::<Value, Value>() {
                    let (k, v) = pair?;
                    if contains(k, seen, depth + 1)? || contains(v, seen, depth + 1)? {
                        return Ok(true);
                    }
                }
                seen.remove(&(t.to_pointer() as usize));
                Ok(false)
            }
            _ => Ok(false),
        }
    }
    let _ = lua;
    contains(v, &mut HashSet::new(), 0)
}

pub(super) fn install(lua: &Lua, api: &Table) -> mlua::Result<()> {
    reg::set_sync_fn(lua, api, "mare.projection", "project", |lua, (value, opts): (Value, Option<Table>)| {
        let flag = |name: &str| opts.as_ref().and_then(|t| t.get::<Option<bool>>(name).ok().flatten()).unwrap_or(false);
        let (lossy, preserve) = (flag("lossy"), flag("preserve_invalid"));
        if lossy && preserve {
            return Err(error("PROJECTION_INVALID: lossy and preserve_invalid are exclusive"));
        }
        let schema = match opts.as_ref().map(|t| t.get::<Value>("schema")).transpose()? {
            None | Some(Value::Nil) => SchemaMode::Generic,
            Some(Value::String(s)) => match s.to_str().ok().as_deref() {
                Some("message") => SchemaMode::Message,
                Some("journal_entry") => SchemaMode::JournalEntry,
                _ => return Err(error("PROJECTION_INVALID: unknown projection schema")),
            },
            Some(_) => return Err(error("PROJECTION_INVALID: unknown projection schema")),
        };
        if preserve {
            let projected =
                project_preserving_bounded_with_mode(lua, value, mare_shared::lua::HISTORY_LOSSLESS_MAX_NODES, schema)?;
            Ok(mlua::MultiValue::from_vec(vec![projected]))
        } else if lossy {
            let (projected, was_lossy) =
                project_lossy_bounded_with_mode(lua, value, mare_shared::lua::HISTORY_LOSSLESS_MAX_NODES, schema)?;
            Ok(mlua::MultiValue::from_vec(vec![projected, Value::Boolean(was_lossy)]))
        } else {
            Ok(mlua::MultiValue::from_vec(vec![project_with_mode(lua, value, schema)?]))
        }
    })
}
