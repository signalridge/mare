//! Explicit, VM-local sensitive value projection. No environment discovery or persistence.
use mlua::{Lua, Table, UserData, UserDataFields, UserDataMethods, Value};
use std::{
    collections::HashSet,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

mod stream;

const PREFIX: &str = "[[mare-value:";
#[derive(Clone, Default)]
struct Registry {
    entries: Vec<Entry>,
    revision: u64,
}
#[derive(Clone)]
struct Entry {
    value: String,
    reference: String,
    active: bool,
}
#[derive(Clone)]
struct State(Arc<Mutex<Registry>>, tokio::sync::watch::Sender<u64>, Arc<AtomicBool>);
impl Default for State {
    fn default() -> Self {
        Self(
            Arc::new(Mutex::new(Registry::default())),
            tokio::sync::watch::channel(0).0,
            Arc::new(AtomicBool::new(false)),
        )
    }
}
struct Changes {
    receiver: tokio::sync::Mutex<tokio::sync::watch::Receiver<u64>>,
    closed: tokio_util::sync::CancellationToken,
}
impl UserData for Changes {
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_method("close", |_, this, ()| {
            this.closed.cancel();
            Ok(())
        });
        m.add_async_method("recv", |_, this, cancel: Option<mlua::AnyUserData>| async move {
            let cancel =
                cancel.map(|u| u.borrow::<crate::task::Token>().map(|t| t.0.clone())).transpose()?.unwrap_or_default();
            let mut receiver = tokio::select! {
                biased;
                _=this.closed.cancelled()=>return Ok(None),
                _=cancel.cancelled()=>return Ok(None),
                receiver=this.receiver.lock()=>receiver,
            };
            tokio::select! {
                biased;
                _=this.closed.cancelled()=>Ok(None),
                _=cancel.cancelled()=>Ok(None),
                changed=receiver.changed()=>{
                    if changed.is_err() {Ok(None)} else {Ok(Some(*receiver.borrow_and_update()))}
                }
            }
        });
    }
}
impl Drop for Changes {
    fn drop(&mut self) {
        self.closed.cancel();
    }
}

fn error(message: &str) -> mlua::Error {
    mlua::Error::runtime(message)
}
struct Lease {
    state: State,
    reference: String,
}
impl Lease {
    fn close(&self) {
        let mut r = self.state.0.lock().expect("projection registry");
        if let Some(e) = r.entries.iter_mut().find(|e| e.reference == self.reference)
            && e.active
        {
            e.active = false;
            r.revision += 1;
            self.state.1.send_replace(r.revision);
        }
    }
}
impl Drop for Lease {
    fn drop(&mut self) {
        self.close();
    }
}
impl UserData for Lease {
    fn add_fields<F: UserDataFields<Self>>(f: &mut F) {
        f.add_field_method_get("reference", |_, this| Ok(this.reference.clone()));
    }
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_method("close", |_, this, ()| {
            this.close();
            Ok(())
        });
    }
}
impl Registry {
    /// Project characters up to `cut` (a valid UTF-8 byte boundary in `input`) using full `input`
    /// for longest-match lookahead. Returns `(projected, consumed_bytes)`.
    pub(super) fn project_prefix(&self, input: &str, cut: usize) -> (String, usize) {
        let mut consumed = 0;
        let mut out = String::new();
        while consumed < cut {
            let rest = &input[consumed..];
            // References are opaque; never run literal replacement inside them.
            if rest.starts_with(PREFIX)
                && let Some(end) = rest.find("]]")
                && self.entries.iter().any(|e| e.reference == rest[..end + 2])
            {
                out.push_str(&rest[..end + 2]);
                consumed += end + 2;
                continue;
            }
            let found = self
                .entries
                .iter()
                .rev()
                .filter(|e| rest.starts_with(&e.value))
                .max_by_key(|e| (e.value.len(), e.active));
            if let Some(e) = found {
                out.push_str(&e.reference);
                consumed += e.value.len();
            } else {
                let c = rest.chars().next().expect("nonempty");
                out.push(c);
                consumed += c.len_utf8();
            }
        }
        (out, consumed)
    }

    fn project(&self, input: &str) -> String {
        if self.entries.is_empty() {
            return input.to_owned();
        }
        self.project_prefix(input, input.len()).0
    }
    fn restore(&self, input: &str) -> mlua::Result<String> {
        let mut out = String::new();
        let mut rest = input;
        while let Some(start) = rest.find(PREFIX) {
            out.push_str(&rest[..start]);
            rest = &rest[start..];
            let end = rest.find("]]").ok_or_else(|| error("PROJECTION_UNKNOWN: malformed value reference"))? + 2;
            let reference = &rest[..end];
            let e = self
                .entries
                .iter()
                .find(|e| e.active && e.reference == reference)
                .ok_or_else(|| error("PROJECTION_UNKNOWN: unknown or revoked value reference"))?;
            out.push_str(&e.value);
            rest = &rest[end..];
        }
        out.push_str(rest);
        Ok(out)
    }
}

/// What a walk does with a string value that is not valid UTF-8 (keys always require UTF-8).
enum InvalidUtf8<'a> {
    /// Fail with `PROJECTION_INVALID`.
    Reject,
    /// Replace with U+FFFD and set the flag (caller emits the visible warning).
    Replace(&'a mut bool),
    /// Keep the bytes; registered values inside its valid UTF-8 runs are still projected.
    Preserve,
}

struct WalkState<'a> {
    seen: HashSet<usize>,
    budget: usize,
    invalid: InvalidUtf8<'a>,
}

impl Registry {
    /// Project registered values inside each valid UTF-8 run, keeping invalid bytes verbatim.
    /// A registered value is valid UTF-8, so every occurrence lies within one valid run.
    fn project_bytes(&self, bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(bytes.len());
        for chunk in bytes.utf8_chunks() {
            out.extend_from_slice(self.project(chunk.valid()).as_bytes());
            out.extend_from_slice(chunk.invalid());
        }
        out
    }
}

impl Registry {
    fn walk(&self, lua: &Lua, v: Value, restore: bool, depth: usize, state: &mut WalkState<'_>) -> mlua::Result<Value> {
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
                // Always a detached copy: callers publish it (e.g. into session memory) and may
                // keep mutating the original.
                let copy = lua.create_table()?;
                for pair in t.pairs::<Value, Value>() {
                    if state.budget == 0 {
                        return Err(error("PROJECTION_LIMIT: value exceeds resource limit"));
                    }
                    let (key, value) = pair?;
                    if let Value::String(ref s) = key {
                        let key = s.to_str().map_err(|_| error("PROJECTION_INVALID: expected UTF-8 key"))?;
                        if key.contains(PREFIX) || self.project(&key) != key.as_ref() {
                            return Err(error("PROJECTION_INVALID: sensitive or reserved table key"));
                        }
                    }
                    copy.raw_set(key, self.walk(lua, value, restore, depth + 1, state)?)?;
                }
                state.seen.remove(&id);
                copy.set_metatable(t.metatable())?;
                mare_shared::lua::copy_tool_schema_marker(lua, &t, &copy)?;
                Ok(Value::Table(copy))
            }
            other => Ok(other),
        }
    }
}
fn state(lua: &Lua) -> State {
    lua.app_data_ref::<State>().expect("projection installed").clone()
}
fn registry_or_default(lua: &Lua) -> mlua::Result<Option<Registry>> {
    let Some(state) = lua.app_data_ref::<State>() else {
        return Ok(None);
    };
    Ok(Some(state.0.lock().map_err(|_| error("projection registry unavailable"))?.clone()))
}
/// Project a detached copy. Non-text userdata/functions remain opaque and are not inspected.
pub fn project(lua: &Lua, value: Value) -> mlua::Result<Value> {
    let Some(r) = registry_or_default(lua)? else {
        return Ok(value);
    };
    // Do not hold a Rust mutex across Lua allocation: GC may close a registration lease.
    let mut state = WalkState {
        seen: HashSet::new(),
        budget: mare_shared::lua::HISTORY_LOSSLESS_MAX_NODES,
        invalid: InvalidUtf8::Reject,
    };
    r.walk(lua, value, false, 0, &mut state)
}

/// Project a detached copy with an explicit node budget and optional lossy UTF-8 replacement
/// for string values (keys still require valid UTF-8).
pub fn project_lossy_bounded(lua: &Lua, value: Value, max_nodes: usize) -> mlua::Result<(Value, bool)> {
    let r = registry_or_default(lua)?.unwrap_or_default();
    let mut lossy = false;
    let mut state = WalkState { seen: HashSet::new(), budget: max_nodes, invalid: InvalidUtf8::Replace(&mut lossy) };
    let projected = r.walk(lua, value, false, 0, &mut state)?;
    Ok((projected, lossy))
}

/// Project a detached copy with an explicit node budget, keeping non-UTF-8 string values
/// byte-for-byte (registered values in their valid runs are still projected). Keys still
/// require UTF-8. Session memory uses this: replacement happens only when a file is written.
pub fn project_preserving_bounded(lua: &Lua, value: Value, max_nodes: usize) -> mlua::Result<Value> {
    let r = registry_or_default(lua)?.unwrap_or_default();
    let mut state = WalkState { seen: HashSet::new(), budget: max_nodes, invalid: InvalidUtf8::Preserve };
    r.walk(lua, value, false, 0, &mut state)
}

#[derive(Clone, Default)]
pub struct JsonProjector(Option<Registry>);

impl JsonProjector {
    pub fn from_lua(lua: &Lua) -> mlua::Result<Self> {
        let Some(state) = lua.app_data_ref::<State>() else {
            return Ok(Self(None));
        };
        let r = state.0.lock().map_err(|_| error("projection registry unavailable"))?.clone();
        Ok(Self(if r.entries.is_empty() { None } else { Some(r) }))
    }

    pub fn project_json(&self, value: &mut serde_json::Value) {
        let Some(r) = &self.0 else {
            return;
        };
        fn walk(r: &Registry, value: &mut serde_json::Value) {
            match value {
                serde_json::Value::String(text) => *text = r.project(text),
                serde_json::Value::Array(items) => items.iter_mut().for_each(|v| walk(r, v)),
                serde_json::Value::Object(items) => items.values_mut().for_each(|v| walk(r, v)),
                _ => {}
            }
        }
        walk(r, value);
    }

    pub fn project_json_checked(&self, value: &mut serde_json::Value) -> mlua::Result<()> {
        let Some(r) = &self.0 else {
            return Ok(());
        };
        fn walk(r: &Registry, value: &mut serde_json::Value) -> mlua::Result<()> {
            match value {
                serde_json::Value::String(text) => *text = r.project(text),
                serde_json::Value::Array(items) => {
                    for v in items {
                        walk(r, v)?;
                    }
                }
                serde_json::Value::Object(items) => {
                    for (key, v) in items {
                        if key.contains(PREFIX) || r.project(key) != *key {
                            return Err(error("PROJECTION_INVALID: sensitive or reserved table key"));
                        }
                        walk(r, v)?;
                    }
                }
                _ => {}
            }
            Ok(())
        }
        walk(r, value)
    }
}
/// Resolve a private native JSON copy for schema validation, without returning plaintext to Lua
/// or invoking any callback. Execution still resolves separately against the approved revision.
pub fn restore_json(lua: &Lua, mut value: serde_json::Value, revision: u64) -> mlua::Result<serde_json::Value> {
    fn walk(r: &Registry, value: &mut serde_json::Value, depth: usize, budget: &mut usize) -> mlua::Result<()> {
        if depth > 64 || *budget == 0 {
            return Err(error("PROJECTION_LIMIT: value exceeds validation limit"));
        }
        *budget -= 1;
        match value {
            serde_json::Value::String(text) => *text = r.restore(text)?,
            serde_json::Value::Array(items) => {
                for item in items {
                    walk(r, item, depth + 1, budget)?;
                }
            }
            serde_json::Value::Object(items) => {
                for (key, item) in items {
                    if key.contains(PREFIX) || r.project(key) != *key {
                        return Err(error("PROJECTION_INVALID: sensitive or reserved table key"));
                    }
                    walk(r, item, depth + 1, budget)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
    let state =
        lua.app_data_ref::<State>().map(|s| s.clone()).ok_or_else(|| error("projection registry unavailable"))?;
    let r = state.0.lock().map_err(|_| error("projection registry unavailable"))?;
    if r.revision != revision {
        return Err(error("PROJECTION_CHANGED: value registrations changed"));
    }
    walk(&r, &mut value, 0, &mut 10_000)?;
    Ok(value)
}

// Derived only by native approval receipt consumption. Nothing in the Lua API can mint one.
struct RestoreAuthorization {
    arguments: serde_json::Value,
    revision: u64,
    snapshot: String,
    used: AtomicBool,
}
impl UserData for RestoreAuthorization {}

/// Bind the existing native human approval to one exact projected argument value. The caller
/// must first consume its native receipt against the arguments captured when the UI was issued.
/// This is a Rust-only bridge for that receipt owner, not another approval or Lua minting API.
pub fn authorize(
    lua: &Lua,
    arguments: serde_json::Value,
    revision: u64,
    snapshot: &str,
) -> mlua::Result<mlua::AnyUserData> {
    if snapshot.is_empty() {
        return Err(error("PROJECTION_AUTHORIZATION: missing approved snapshot"));
    }
    // Validate every reference now; revision is checked again immediately before restoration.
    restore_json(lua, arguments.clone(), revision)?;
    lua.create_userdata(RestoreAuthorization {
        arguments,
        revision,
        snapshot: snapshot.to_owned(),
        used: AtomicBool::new(false),
    })
}

struct ByteStream {
    registry: Arc<Mutex<Registry>>,
    pending: Vec<u8>,
}

impl ByteStream {
    fn take(&mut self, finish: bool) -> Vec<u8> {
        let Some(snapshot) = snapshot_if_nonempty(&self.registry) else {
            return std::mem::take(&mut self.pending);
        };
        let longest = snapshot.entries.iter().map(|e| e.value.len()).max().unwrap_or(1);
        let raw_limit =
            if finish { self.pending.len() } else { self.pending.len().saturating_sub(longest.saturating_sub(1)) };
        let mut pos = 0usize;
        let mut consumed = 0usize;
        let mut out = Vec::new();
        for chunk in self.pending.utf8_chunks() {
            if pos >= raw_limit {
                break;
            }
            let valid = chunk.valid();
            let invalid = chunk.invalid();
            if !valid.is_empty() {
                let valid_end = pos + valid.len();
                if valid_end > raw_limit {
                    let mut local_cut = raw_limit - pos;
                    while !valid.is_char_boundary(local_cut) {
                        local_cut -= 1;
                    }
                    let (projected, used) = snapshot.project_prefix(valid, local_cut);
                    out.extend_from_slice(projected.as_bytes());
                    consumed = pos + used;
                    break;
                }
                let (projected, used) = snapshot.project_prefix(valid, valid.len());
                out.extend_from_slice(projected.as_bytes());
                consumed = pos + used;
            }
            let pos_inv = pos + valid.len();
            if !invalid.is_empty() {
                let at_end = pos_inv + invalid.len() == self.pending.len();
                let truncated_utf8 =
                    !finish && at_end && std::str::from_utf8(invalid).is_err_and(|e| e.error_len().is_none());
                if truncated_utf8 || pos_inv >= raw_limit {
                    break;
                }
                out.extend_from_slice(invalid);
                consumed = pos_inv + invalid.len();
            }
            pos = pos_inv + invalid.len();
        }
        self.pending.drain(..consumed);
        out
    }
}

impl mare_shared::wire_projection::ByteStreamProjector for ByteStream {
    fn push(&mut self, chunk: &[u8]) -> Vec<u8> {
        self.pending.extend_from_slice(chunk);
        self.take(false)
    }

    fn finish(&mut self) -> Vec<u8> {
        self.take(true)
    }
}

fn snapshot_if_nonempty(reg: &Mutex<Registry>) -> Option<Registry> {
    let guard = reg.lock().expect("projection registry unavailable");
    (!guard.entries.is_empty()).then(|| guard.clone())
}

pub fn install(lua: &Lua, mare: &Table) -> mlua::Result<()> {
    let state_val = State::default();
    lua.set_app_data(state_val.clone());
    let has_entries = Arc::clone(&state_val.2);
    let r_json = Arc::clone(&state_val.0);
    let r_str = Arc::clone(&state_val.0);
    let r_bytes = Arc::clone(&state_val.0);
    let r_stream = Arc::clone(&state_val.0);
    let projector = mare_shared::wire_projection::WireProjector::new(
        has_entries,
        Arc::new(move |value| {
            let Some(r) = snapshot_if_nonempty(&r_json) else { return };
            JsonProjector(Some(r)).project_json(value);
        }),
        Arc::new(move |input| match snapshot_if_nonempty(&r_str) {
            Some(r) => r.project(input),
            None => input.to_owned(),
        }),
        Arc::new(move |bytes| match snapshot_if_nonempty(&r_bytes) {
            Some(r) => r.project_bytes(bytes),
            None => bytes.to_vec(),
        }),
        Arc::new(move || Box::new(ByteStream { registry: Arc::clone(&r_stream), pending: Vec::new() })),
    );
    mare_shared::wire_projection::install(lua, projector);
    let api = lua.create_table()?;
    api.set(
        "register",
        lua.create_function(|lua, value: String| {
            if value.is_empty() || value.contains(PREFIX) || PREFIX.contains(&value) {
                return Err(error(
                    "PROJECTION_INVALID: value must be nonempty UTF-8 without reserved-reference overlap",
                ));
            }
            let state = state(lua);
            let reference;
            {
                let mut r = state.0.lock().map_err(|_| error("projection registry unavailable"))?;

                if r.entries.iter().any(|e| e.reference.contains(&value)) {
                    return Err(error("PROJECTION_INVALID: value overlaps an existing reference"));
                }
                if r.entries.iter().any(|e| e.active && e.value == value) {
                    return Err(error("PROJECTION_INVALID: value already registered"));
                }
                reference = (0..16)
                    .find_map(|_| {
                        let candidate = format!("{PREFIX}{}]]", uuid::Uuid::new_v4());
                        (!candidate.contains(&value)
                            && !r.entries.iter().any(|e| e.reference == candidate || candidate.contains(&e.value)))
                        .then_some(candidate)
                    })
                    .ok_or_else(|| error("PROJECTION_COLLISION: could not allocate a safe reference"))?;
                r.entries.push(Entry { value, reference: reference.clone(), active: true });
                r.revision += 1;
                state.2.store(true, Ordering::Release);
                state.1.send_replace(r.revision);
            }
            Ok(Lease { state, reference })
        })?,
    )?;
    api.set(
        "project",
        lua.create_function(|lua, (value, opts): (Value, Option<Table>)| {
            let flag =
                |name: &str| opts.as_ref().and_then(|t| t.get::<Option<bool>>(name).ok().flatten()).unwrap_or(false);
            let (lossy, preserve) = (flag("lossy"), flag("preserve_invalid"));
            if lossy && preserve {
                return Err(error("PROJECTION_INVALID: lossy and preserve_invalid are exclusive"));
            }
            if preserve {
                let projected = project_preserving_bounded(lua, value, mare_shared::lua::HISTORY_LOSSLESS_MAX_NODES)?;
                Ok(mlua::MultiValue::from_vec(vec![projected]))
            } else if lossy {
                let (projected, was_lossy) =
                    project_lossy_bounded(lua, value, mare_shared::lua::HISTORY_LOSSLESS_MAX_NODES)?;
                Ok(mlua::MultiValue::from_vec(vec![projected, Value::Boolean(was_lossy)]))
            } else {
                Ok(mlua::MultiValue::from_vec(vec![project(lua, value)?]))
            }
        })?,
    )?;
    api.set(
        "restore",
        lua.create_function(|lua, (v, revision): (Value, u64)| {
            let context = mare_shared::exec_ctx::current(lua)
                .ok_or_else(|| error("PROJECTION_CONTEXT: restoration requires an approved execution context"))?;
            let authorization = context
                .get::<Option<mlua::AnyUserData>>("projection_authorization")?
                .ok_or_else(|| error("PROJECTION_AUTHORIZATION: restoration requires native human authorization"))?;
            let authorization = authorization
                .borrow::<RestoreAuthorization>()
                .map_err(|_| error("PROJECTION_AUTHORIZATION: invalid restoration capability"))?;
            if context.get::<Option<String>>("approval_snapshot")?.as_deref() != Some(authorization.snapshot.as_str())
                || context.get::<Option<u64>>("projection_version")? != Some(revision)
                || authorization.revision != revision
                || mare_shared::lua::strict_lua_to_json(lua, v.clone())? != authorization.arguments
            {
                return Err(error("PROJECTION_AUTHORIZATION: arguments are not bound to this approved execution"));
            }

            let state = state(lua);
            let r = state.0.lock().map_err(|_| error("projection registry unavailable"))?.clone();
            if r.revision != revision {
                return Err(error("PROJECTION_CHANGED: value registrations changed"));
            }
            if authorization.used.swap(true, Ordering::SeqCst) {
                return Err(error("PROJECTION_AUTHORIZATION: restoration capability was already consumed"));
            }
            let mut walk_state = WalkState {
                seen: HashSet::new(),
                budget: mare_shared::lua::HISTORY_LOSSLESS_MAX_NODES,
                invalid: InvalidUtf8::Reject,
            };
            let restored = r.walk(lua, v, true, 0, &mut walk_state)?;
            if state.0.lock().map_err(|_| error("projection registry unavailable"))?.revision != revision {
                return Err(error("PROJECTION_CHANGED: value registrations changed during restoration"));
            }
            Ok(restored)
        })?,
    )?;
    api.set(
        "revision",
        lua.create_function(|lua, ()| {
            Ok(state(lua).0.lock().map_err(|_| error("projection registry unavailable"))?.revision)
        })?,
    )?;
    // Includes revoked tombstones: output from a cancelled task can still arrive afterwards.
    api.set(
        "active",
        lua.create_function(|lua, ()| {
            Ok(!state(lua).0.lock().map_err(|_| error("projection registry unavailable"))?.entries.is_empty())
        })?,
    )?;
    api.set(
        "contains",
        lua.create_function(|lua, v: Value| {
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
        })?,
    )?;
    api.set(
        "subscribe",
        lua.create_function(|lua, ()| {
            Ok(Changes {
                receiver: tokio::sync::Mutex::new(state(lua).1.subscribe()),
                closed: tokio_util::sync::CancellationToken::new(),
            })
        })?,
    )?;
    stream::install(lua, &api)?;
    mare.set("projection", api)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn revision_events_coalesce_and_close_or_cancel_wakes_receivers() {
        let lua = Lua::new();
        let mare = lua.create_table().unwrap();
        install(&lua, &mare).unwrap();
        lua.globals().set("mare", mare).unwrap();
        let token = tokio_util::sync::CancellationToken::new();
        token.cancel();
        lua.globals().set("cancelled", crate::task::Token(token)).unwrap();
        lua.load(
            r#"
            local p=mare.projection local events=p.subscribe()
            local a=p.register('FAKE_watch_value_one') local b=p.register('FAKE_watch_value_two')
            assert(events:recv()==p.revision())
            a:close() assert(events:recv()==p.revision())
            assert(events:recv(cancelled)==nil)
            events:close() assert(events:recv()==nil)
        "#,
        )
        .exec_async()
        .await
        .unwrap();
    }

    #[test]
    fn a_separate_vm_cannot_restore_parent_references() {
        let parent = Lua::new();
        let mare = parent.create_table().unwrap();
        install(&parent, &mare).unwrap();
        parent.globals().set("mare", mare).unwrap();
        let reference: String =
            parent.load("keep=mare.projection.register('FAKE_parent_secret'); return keep.reference").eval().unwrap();
        let child = Lua::new();
        let mare = child.create_table().unwrap();
        install(&child, &mare).unwrap();
        assert!(restore_json(&child, serde_json::json!({"value":reference}), 0).is_err());
    }

    #[test]
    fn projection_preserves_schema_ordering_metadata() {
        let lua = Lua::new();
        let mare = lua.create_table().unwrap();
        install(&lua, &mare).unwrap();
        let source: Value = lua.load(r#"return {type='object', ['x-mare-order']={'z','a'}, properties={a={type='string'}, z={type='string'}}}"#).eval().unwrap();
        mare_shared::lua::mark_tool_schema(&lua, &source).unwrap();
        let projected = project(&lua, source).unwrap();
        let json = mare_shared::lua::lua_to_json(&lua, projected).unwrap();
        let keys: Vec<_> = json["properties"].as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(keys, vec!["z", "a"]);
        assert!(json.get("x-mare-order").is_none());
    }

    #[tokio::test]
    async fn exposed_codemode_callback_cannot_restore_a_reference_outside_approved_arguments() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let lua = Lua::new();
                let mare = lua.create_table().unwrap();
                install(&lua, &mare).unwrap();
                crate::sandbox::local::install(&lua, &mare).unwrap();
                lua.globals().set("mare", mare).unwrap();
                let revision: u64 = lua
                    .load(
                        r#"
            lease = mare.projection.register('FAKE_unapproved_other_secret')
            reference = lease.reference
            return mare.projection.revision()
        "#,
                    )
                    .eval()
                    .unwrap();
                let context = lua.create_table().unwrap();
                context.set("approval_snapshot", "ordinary-tool-without-hidden-input").unwrap();
                context.set("projection_version", revision).unwrap();
                let callback = lua
                    .load(
                        r#"return function()
            -- Build marker fragments in model code; there is no marker in the tool argument.
            local code = "assert(mare == nil); return restore_hidden('[[mare-' .. 'value:' .. " ..
                string.format('%q', reference:sub(14, -3)) .. " .. ']]', revision())"
            assert(not mare.projection.contains(code))
            local sandbox = mare.sandbox.new({expose={
                restore_hidden=mare.projection.restore, revision=mare.projection.revision
            }})
            local result, err = sandbox:run(code)
            assert(result == nil and tostring(err):find('PROJECTION_AUTHORIZATION', 1, true),
                'unapproved codemode callback recovered another registered value')
        end"#,
                    )
                    .eval::<mlua::Function>()
                    .unwrap();
                mare_shared::exec_ctx::run_in(&lua, context, callback, mlua::MultiValue::new()).await.unwrap();
            })
            .await;
    }

    #[test]
    fn projected_validation_uses_the_immutable_original_schema_and_rejects_foreign_markers() {
        let lua = Lua::new();
        let mare = lua.create_table().unwrap();
        crate::codec::install(&lua, &mare).unwrap();
        install(&lua, &mare).unwrap();
        lua.globals().set("mare", mare).unwrap();
        lua.load(
            r#"
            local p = mare.projection
            local raw = 'FAKE_hidden_"value\\with_escape'
            local lease = p.register(raw)
            local source = {type='object', required={'payload'}, properties={payload={type='string', enum={raw}}}}
            local schema = mare.schema.compile(source)
            local fingerprint = schema:fingerprint()
            source.properties.payload.enum[1] = 'tampered'
            local projected = p.project({payload=raw})
            assert(projected.payload == lease.reference)
            assert(schema:fingerprint() == fingerprint)
            assert(pcall(schema.validate_projected, schema, projected, p.revision()))
            assert(not pcall(schema.validate, schema, projected))
            assert(not pcall(schema.validate_projected, schema, {payload='tampered'}, p.revision()))
            assert(not pcall(schema.validate_projected, schema, {payload='[[mare-value:unknown]]'}, p.revision()))
            assert(not pcall(schema.validate_projected, schema, {payload='[[mare-value:unfinished'}, p.revision()))
            local previous = p.revision()
            lease:close()
            local ok, err = pcall(schema.validate_projected, schema, projected, previous)
            assert(not ok and tostring(err):find('PROJECTION_CHANGED', 1, true))
            assert(not pcall(schema.validate_projected, schema, projected, p.revision()))
        "#,
        )
        .exec()
        .unwrap();
    }

    #[test]
    fn native_authorization_is_exact_single_use_and_preserves_original_arguments() {
        let lua = Lua::new();
        let mare = lua.create_table().unwrap();
        install(&lua, &mare).unwrap();
        lua.globals().set("mare", mare).unwrap();
        let revision: u64 = lua
            .load(
                r#"
            lease = mare.projection.register('FAKE_approved_payload')
            safe = mare.projection.project({payload='FAKE_approved_payload'})
            other_lease = mare.projection.register('FAKE_other_unapproved_payload')
            other = mare.projection.project({payload='FAKE_other_unapproved_payload'})
            assert(not pcall(mare.projection.restore, safe, mare.projection.revision()))
            return mare.projection.revision()
        "#,
            )
            .eval()
            .unwrap();
        let context = lua.create_table().unwrap();
        context.set("approval_snapshot", "frozen-call-snapshot").unwrap();
        context.set("projection_version", revision).unwrap();
        let arguments = mare_shared::lua::strict_lua_to_json(&lua, lua.globals().get("safe").unwrap()).unwrap();
        context
            .set("projection_authorization", authorize(&lua, arguments, revision, "frozen-call-snapshot").unwrap())
            .unwrap();
        let callback = lua
            .load(
                r#"return function()
            local p = mare.projection
            local ok, err = pcall(p.restore, other, p.revision())
            assert(not ok and tostring(err):find('PROJECTION_AUTHORIZATION', 1, true))
            ok, err = pcall(p.restore, {payload=safe.payload, rewritten='extra'}, p.revision())
            assert(not ok and tostring(err):find('PROJECTION_AUTHORIZATION', 1, true))
            local restored = p.restore(safe, p.revision())
            assert(restored.payload == 'FAKE_approved_payload')
            assert(safe.payload == lease.reference)
            ok, err = pcall(p.restore, safe, p.revision())
            assert(not ok and tostring(err):find('already consumed', 1, true))
            assert(not pcall(p.restore, '[[mare-value:unknown]]', p.revision()))
            lease:close()
            local ok, err = pcall(p.restore, safe, p.revision())
            assert(not ok and tostring(err):find('PROJECTION_AUTHORIZATION', 1, true))
        end"#,
            )
            .eval::<mlua::Function>()
            .unwrap();
        let thread = lua.create_thread(callback).unwrap();
        mare_shared::exec_ctx::bind(&lua, &thread, Some(context)).unwrap();
        thread.resume::<()>(()).unwrap();
    }

    #[test]
    fn lease_projection_scope_and_revision() {
        let lua = Lua::new();
        let mare = lua.create_table().unwrap();
        install(&lua, &mare).unwrap();
        lua.globals().set("mare", mare).unwrap();
        lua.load(
            r#"
            local p = mare.projection
            local a = p.register('FAKE_secret_one')
            local b = p.register('FAKE_secret_one_long')
            local rev = p.revision()
            local original = {text='FAKE_secret_one_long FAKE_secret_one', n=12}
            local mt={} setmetatable(original,mt)
            local safe = p.project(original)
            assert(getmetatable(safe)==mt)
            assert(safe.text == b.reference .. ' ' .. a.reference)
            assert(original.text == 'FAKE_secret_one_long FAKE_secret_one')
            assert(p.project(safe).text == safe.text)
            assert(not pcall(p.restore,safe,rev)) -- no plaintext getter outside approved execution
            assert(not tostring(a):find('FAKE'))
            assert(not pcall(p.project, {FAKE_secret_one='key collision'}))
            local cycle={} cycle.self=cycle assert(not pcall(p.project,cycle))
            assert(not pcall(p.register,''))
            local short=p.register('ZZZ'); assert(p.project('ZZZ')==short.reference); short:close()
            assert(not pcall(p.register,'mare-value'))
            assert(not pcall(p.register,a.reference:sub(15,25)))
            assert(not p.project('[[mare-value:FAKE_secret_one]]'):find('FAKE_secret_one',1,true))
            assert(not pcall(p.register,'FAKE_secret_one'))
            assert(not pcall(p.restore, '[[mare-value:unknown]]', rev))
            a:close() a:close()
            assert(not pcall(p.restore,safe,rev))
            assert(not pcall(p.restore,a.reference,p.revision()))
            local d=p.register('FAKE_gc_secret') local old=d.reference d=nil collectgarbage('collect')
            assert(not pcall(p.restore,old,p.revision()))
            local deep={} local tail=deep for i=1,66 do tail.child={} tail=tail.child end
            assert(not pcall(p.project,deep))
            assert(not pcall(p.contains,deep))
            assert(p.project('FAKE_secret_one') == a.reference)
            local c=p.register('FAKE_secret_one')
            assert(c.reference ~= a.reference)
            assert(p.project('FAKE_secret_one') == c.reference)
            assert(not pcall(p.restore,a.reference,p.revision()))
        "#,
        )
        .exec()
        .unwrap();
    }

    #[test]
    fn project_lossy_bounded_stops_copying_at_node_budget_and_replaces_non_utf8_values() {
        let lua = Lua::new();
        let mare = lua.create_table().unwrap();
        install(&lua, &mare).unwrap();
        lua.globals().set("mare", mare).unwrap();

        let big = lua.create_table().unwrap();
        for i in 1..=200_000 {
            big.raw_set(i, i).unwrap();
        }
        lua.gc_collect().unwrap();
        lua.gc_stop();
        let before = lua.used_memory();
        let err = project_lossy_bounded(&lua, Value::Table(big), 1_000).unwrap_err().to_string();
        let grown = lua.used_memory().saturating_sub(before);
        assert!(err.contains("exceeds resource limit"), "{err}");
        assert!(grown < 64 * 1024, "projection copied {grown} bytes before enforcing node budget");
        lua.gc_restart();

        let (projected_ok, lossy_ok): (Table, bool) = lua
            .load(
                r#"
                local lease = mare.projection.register("SECRET_VAL")
                local tbl = { msg = "prefix SECRET_VAL \xff suffix" }
                local out, lossy = mare.projection.project(tbl, { lossy = true })
                assert(out.msg:find(lease.reference, 1, true), "secret must still be projected: " .. out.msg)
                assert(not out.msg:find("SECRET_VAL", 1, true), "secret leaked: " .. out.msg)
                assert(out.msg:find("\u{FFFD}", 1, true), "expected U+FFFD replacement: " .. out.msg)
                return out, lossy
                "#,
            )
            .eval()
            .unwrap();
        assert!(lossy_ok);
        assert!(projected_ok.get::<String>("msg").unwrap().contains('\u{FFFD}'));

        let bad_key = lua.create_table().unwrap();
        bad_key.set(lua.create_string(b"bad\xffkey").unwrap(), "v").unwrap();
        let key_err = project_lossy_bounded(&lua, Value::Table(bad_key), 100).unwrap_err().to_string();
        assert!(key_err.contains("expected UTF-8 key"), "{key_err}");
    }

    // A registered value is still hidden when it sits inside a non-UTF-8 string whose bytes are
    // kept (session memory), and an unchanged table still comes back as a fresh copy.
    #[test]
    fn preserve_invalid_keeps_bytes_but_projects_registered_values_and_always_copies() {
        let lua = Lua::new();
        let mare = lua.create_table().unwrap();
        install(&lua, &mare).unwrap();
        lua.globals().set("mare", mare).unwrap();
        lua.load(
            r#"
            local plain = { nested = { v = "x\xff" } }
            local copy = mare.projection.project(plain, { preserve_invalid = true })
            assert(copy ~= plain and copy.nested ~= plain.nested, "must be a detached copy")
            assert(copy.nested.v == "x\xff", "bytes kept without registrations")
            local lease = mare.projection.register("SECRET_VAL")
            local out = mare.projection.project({ msg = "a\xffSECRET_VAL\xe4\xb8" }, { preserve_invalid = true })
            assert(out.msg == "a\xff" .. lease.reference .. "\xe4\xb8", "got " .. out.msg)
            assert(not pcall(mare.projection.project, {}, { lossy = true, preserve_invalid = true }))
            "#,
        )
        .exec()
        .unwrap();
    }

    #[test]
    fn byte_stream_handles_every_split_including_utf8_and_invalid_bytes() {
        let lua = Lua::new();
        let mare = lua.create_table().unwrap();
        install(&lua, &mare).unwrap();
        lua.globals().set("mare", mare).unwrap();
        lua.load(
            r#"
            KEEP_A = mare.projection.register("FAKE_秘密_secret")
            KEEP_B = mare.projection.register("FAKE_秘密_secret_long")
            "#,
        )
        .exec()
        .unwrap();
        let proj = mare_shared::wire_projection::hook(&lua).unwrap();
        let input: Vec<u8> =
            b"prefix FAKE_\xe7\xa7\x98\xe5\xaf\x86_secret_long \xff mid FAKE_\xe7\xa7\x98\xe5\xaf\x86_secret tail"
                .to_vec();
        let expected = proj.project_bytes(&input);
        assert!(!String::from_utf8_lossy(&expected).contains("FAKE_"));
        assert!(expected.contains(&0xff));

        for split in 0..=input.len() {
            let mut stream = proj.byte_stream();
            let mut out = stream.push(&input[..split]);
            out.extend_from_slice(&stream.push(&input[split..]));
            out.extend_from_slice(&stream.finish());
            assert_eq!(out, expected, "split={split}");
            assert!(stream.finish().is_empty());
        }

        // Byte-by-byte streaming across every UTF-8 byte boundary also matches whole-buffer output.
        let mut per_byte = proj.byte_stream();
        let mut out = Vec::new();
        for b in &input {
            out.extend_from_slice(&per_byte.push(std::slice::from_ref(b)));
        }
        out.extend_from_slice(&per_byte.finish());
        assert_eq!(out, expected);
    }
}
