//! Explicit, VM-local sensitive value projection. No environment discovery or persistence.
use mare_shared::lua::reg;
use mlua::{Lua, Table, UserData, UserDataFields, UserDataRegistry, Value};
use std::collections::HashSet;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

mod json;
mod lua_walk;
mod stream;
#[cfg(test)]
mod tests;

pub use json::{JsonProjector, authorize, restore_json};
pub use lua_walk::{project, project_lossy_bounded, project_preserving_bounded};
pub(crate) use stream::SpillWriter;

pub(super) const PREFIX: &str = "[[mare-value:";
pub(super) const MAX_HISTORICAL_REFS: usize = 65_536;

#[derive(Clone, Default)]
pub(super) struct Registry {
    pub(super) entries: Vec<Entry>,
    pub(super) historical_refs: HashSet<String>,
    pub(super) revision: u64,
}

#[derive(Clone)]
pub(super) struct Entry {
    pub(super) value: String,
    pub(super) reference: String,
    pub(super) active: bool,
}

#[derive(Clone)]
pub(super) struct State(
    pub(super) Arc<Mutex<Registry>>,
    pub(super) tokio::sync::watch::Sender<u64>,
    pub(super) Arc<AtomicBool>,
);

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
    fn register(m: &mut UserDataRegistry<Self>) {
        reg::sync_method(m, "mare.ProjectionChanges", "close", |_, this, ()| {
            this.closed.cancel();
            Ok(())
        });
        reg::async_method(
            m,
            "mare.ProjectionChanges",
            "recv",
            |_, this, cancel: Option<mlua::AnyUserData>| async move {
                let cancel = cancel
                    .map(|u| u.borrow::<crate::task::Token>().map(|t| t.0.clone()))
                    .transpose()?
                    .unwrap_or_default();
                let mut receiver = tokio::select! {
                    biased;
                    _ = this.closed.cancelled() => return Ok(None),
                    _ = cancel.cancelled() => return Ok(None),
                    receiver = this.receiver.lock() => receiver,
                };
                tokio::select! {
                    biased;
                    _ = this.closed.cancelled() => Ok(None),
                    _ = cancel.cancelled() => Ok(None),
                    changed = receiver.changed() => {
                        if changed.is_err() { Ok(None) } else { Ok(Some(*receiver.borrow_and_update())) }
                    }
                }
            },
        );
    }
}

impl Drop for Changes {
    fn drop(&mut self) {
        self.closed.cancel();
    }
}

pub(super) fn error(message: &str) -> mlua::Error {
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
    fn register(m: &mut UserDataRegistry<Self>) {
        Self::add_fields(m);
        reg::sync_method(m, "mare.ProjectionLease", "close", |_, this, ()| {
            this.close();
            Ok(())
        });
    }
}

fn parse_reference_prefix(rest: &str) -> Option<&str> {
    let after_prefix = rest.strip_prefix(PREFIX)?;
    let bytes = after_prefix.as_bytes();
    if bytes.get(36..38) != Some(b"]]") {
        return None;
    }
    let inner = std::str::from_utf8(&bytes[..36]).ok()?;
    if inner.bytes().filter(|&b| b == b'-').count() != 4 || uuid::Uuid::parse_str(inner).is_err() {
        return None;
    }
    Some(&rest[..PREFIX.len() + 38])
}

fn collect_valid_references(key: &str, out: &mut HashSet<String>) {
    let mut pos = 0usize;
    while let Some(rel) = key[pos..].find(PREFIX) {
        let start = pos + rel;
        let rest = &key[start..];
        if let Some(reference) = parse_reference_prefix(rest) {
            out.insert(reference.to_owned());
            if out.len() >= MAX_HISTORICAL_REFS {
                break;
            }
            pos = start + reference.len();
        } else {
            pos = start + PREFIX.len();
        }
    }
}

/// Record well-formed `[[mare-value:<uuid>]]` object keys observed in persisted host session
/// records so a fresh VM can replay historical tool arguments without bypassing fresh-input checks.
pub(crate) fn record_persisted_keys(lua: &Lua, entries: &[serde_json::Value]) {
    let Some(state) = lua.app_data_ref::<State>() else {
        return;
    };
    let mut found = HashSet::new();
    let mut stack: Vec<&serde_json::Value> = entries.iter().collect();
    while let Some(val) = stack.pop() {
        match val {
            serde_json::Value::Array(items) => stack.extend(items.iter()),
            serde_json::Value::Object(map) => {
                for (k, v) in map {
                    if k.contains(PREFIX) {
                        collect_valid_references(k, &mut found);
                        if found.len() >= MAX_HISTORICAL_REFS {
                            break;
                        }
                    }
                    if matches!(v, serde_json::Value::Array(_) | serde_json::Value::Object(_)) {
                        stack.push(v);
                    }
                }
                if found.len() >= MAX_HISTORICAL_REFS {
                    break;
                }
            }
            _ => {}
        }
    }
    if found.is_empty() {
        return;
    }
    let Ok(mut r) = state.0.lock() else {
        return;
    };
    for reference in found {
        if r.historical_refs.len() >= MAX_HISTORICAL_REFS {
            break;
        }
        r.historical_refs.insert(reference);
    }
}

impl Registry {
    fn is_known_reference(&self, reference: &str) -> bool {
        self.entries.iter().any(|e| e.reference == reference)
            || (parse_reference_prefix(reference) == Some(reference) && self.historical_refs.contains(reference))
    }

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
                && self.is_known_reference(&rest[..end + 2])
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

    pub(super) fn project(&self, input: &str) -> String {
        if self.entries.is_empty() {
            return input.to_owned();
        }
        self.project_prefix(input, input.len()).0
    }

    pub(super) fn restore(&self, input: &str) -> mlua::Result<String> {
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

    /// Return `true` iff `key` contains at least one exact registered (or retired tombstone)
    /// reference from `self.entries` or persisted reference from `self.historical_refs`,
    /// and every non-reference segment is free of `PREFIX` and unprojected registered values.
    pub(super) fn is_valid_projected_key(&self, key: &str) -> bool {
        if (self.entries.is_empty() && self.historical_refs.is_empty()) || !key.contains(PREFIX) {
            return false;
        }
        let mut pos = 0usize;
        let mut matched = 0usize;
        while let Some(rel) = key[pos..].find(PREFIX) {
            let start = pos + rel;
            let gap = &key[pos..start];
            if self.project(gap) != gap {
                return false;
            }
            let rest = &key[start..];
            let matched_len = if let Some(entry) =
                self.entries.iter().filter(|e| rest.starts_with(&e.reference)).max_by_key(|e| e.reference.len())
            {
                entry.reference.len()
            } else if let Some(hist_ref) = parse_reference_prefix(rest).filter(|r| self.historical_refs.contains(*r)) {
                hist_ref.len()
            } else {
                return false;
            };
            matched += 1;
            pos = start + matched_len;
        }
        let tail = &key[pos..];
        if self.project(tail) != tail {
            return false;
        }
        matched > 0 && self.project(key) == key
    }

    /// Return `true` iff `key` is safe in a freeform map: clean of reserved prefixes and
    /// registered values, or a valid projected key backed by `self.entries`.
    pub(super) fn is_valid_freeform_key(&self, key: &str) -> bool {
        if key.contains(PREFIX) { self.is_valid_projected_key(key) } else { self.project(key) == key }
    }

    /// Project registered values inside each valid UTF-8 run, keeping invalid bytes verbatim.
    /// A registered value is valid UTF-8, so every occurrence lies within one valid run.
    pub(super) fn project_bytes(&self, bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(bytes.len());
        for chunk in bytes.utf8_chunks() {
            out.extend_from_slice(self.project(chunk.valid()).as_bytes());
            out.extend_from_slice(chunk.invalid());
        }
        out
    }
}

pub(super) fn state(lua: &Lua) -> State {
    lua.app_data_ref::<State>().expect("projection installed").clone()
}

pub(super) fn registry_or_default(lua: &Lua) -> mlua::Result<Option<Registry>> {
    let Some(state) = lua.app_data_ref::<State>() else {
        return Ok(None);
    };
    Ok(Some(state.0.lock().map_err(|_| error("projection registry unavailable"))?.clone()))
}

pub(super) fn snapshot_if_nonempty(reg: &Mutex<Registry>) -> Option<Registry> {
    let guard = reg.lock().expect("projection registry unavailable");
    (!guard.entries.is_empty()).then(|| guard.clone())
}

/// Read-only projection entries carried from a parent VM into a child VM.
#[derive(Clone, Default)]
pub struct InheritedProjection {
    entries: Vec<(String, String)>,
    historical_refs: Vec<String>,
}

impl InheritedProjection {
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty() && self.historical_refs.is_empty()
    }
}

/// Snapshot all projection registrations from `lua` so a child VM masks the same raw values
/// using the parent's opaque references (projection-only; restore stays refused).
pub fn snapshot_for_child(lua: &Lua) -> mlua::Result<InheritedProjection> {
    let Some(state) = lua.app_data_ref::<State>() else {
        return Ok(InheritedProjection::default());
    };
    let guard = state.0.lock().map_err(|_| error("projection registry unavailable"))?;
    let entries = guard.entries.iter().map(|e| (e.value.clone(), e.reference.clone())).collect();
    let historical_refs = guard.historical_refs.iter().cloned().collect();
    Ok(InheritedProjection { entries, historical_refs })
}

/// Install a parent's projection snapshot into a child VM as inactive (projection-only) entries.
pub fn inherit_into(lua: &Lua, snapshot: &InheritedProjection) -> mlua::Result<()> {
    if snapshot.is_empty() {
        return Ok(());
    }
    let state = lua.app_data_ref::<State>().ok_or_else(|| error("projection registry unavailable"))?.clone();
    let mut r = state.0.lock().map_err(|_| error("projection registry unavailable"))?;
    let mut added_entries = false;
    for (value, reference) in &snapshot.entries {
        if r.entries.iter().any(|e| e.value == *value && e.reference == *reference) {
            continue;
        }
        r.entries.push(Entry { value: value.clone(), reference: reference.clone(), active: false });
        added_entries = true;
    }
    for reference in &snapshot.historical_refs {
        if r.historical_refs.len() >= MAX_HISTORICAL_REFS {
            break;
        }
        r.historical_refs.insert(reference.clone());
    }
    if added_entries {
        r.revision += 1;
        state.2.store(true, Ordering::Release);
        state.1.send_replace(r.revision);
    }
    Ok(())
}

pub fn install(lua: &Lua, mare: &Table) -> mlua::Result<()> {
    let state_val = State::default();
    lua.set_app_data(state_val.clone());
    let has_entries = Arc::clone(&state_val.2);
    let r_json = Arc::clone(&state_val.0);
    let r_keys = Arc::clone(&state_val.0);
    let r_str = Arc::clone(&state_val.0);
    let r_bytes = Arc::clone(&state_val.0);
    let r_stream = Arc::clone(&state_val.0);
    let revisions = state_val.1.clone();
    let projector = mare_shared::wire_projection::WireProjector::new(
        has_entries,
        Arc::new(move |value| {
            let Some(r) = snapshot_if_nonempty(&r_json) else { return };
            JsonProjector::from_registry(r).project_json(value);
        }),
        Arc::new(move |input| match snapshot_if_nonempty(&r_str) {
            Some(r) => r.project(input),
            None => input.to_owned(),
        }),
        Arc::new(move |bytes| match snapshot_if_nonempty(&r_bytes) {
            Some(r) => r.project_bytes(bytes),
            None => bytes.to_vec(),
        }),
        Arc::new(move || Box::new(stream::ByteStream::new(Arc::clone(&r_stream)))),
    )
    .with_revision(Arc::new(move || *revisions.borrow()))
    .with_key_check(Arc::new(move |value| {
        let Some(r) = snapshot_if_nonempty(&r_keys) else { return Ok(()) };
        JsonProjector::from_registry(r).check_json_keys(value)
    }));
    mare_shared::wire_projection::install(lua, projector);
    let api = lua.create_table()?;
    reg::set_sync_fn(lua, &api, "mare.projection", "register", |lua, value: String| {
        if value.is_empty() || value.contains(PREFIX) || PREFIX.contains(&value) {
            return Err(error("PROJECTION_INVALID: value must be nonempty UTF-8 without reserved-reference overlap"));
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
    })?;
    lua_walk::install(lua, &api)?;
    json::install(lua, &api)?;
    reg::set_sync_fn(lua, &api, "mare.projection", "revision", |lua, ()| {
        Ok(state(lua).0.lock().map_err(|_| error("projection registry unavailable"))?.revision)
    })?;
    // Includes revoked tombstones: output from a cancelled task can still arrive afterwards.
    reg::set_sync_fn(lua, &api, "mare.projection", "active", |lua, ()| {
        Ok(!state(lua).0.lock().map_err(|_| error("projection registry unavailable"))?.entries.is_empty())
    })?;
    reg::set_sync_fn(lua, &api, "mare.projection", "contains", |lua, v: Value| lua_walk::contains_marker(lua, v))?;
    reg::set_sync_fn(lua, &api, "mare.projection", "subscribe", |lua, ()| {
        Ok(Changes {
            receiver: tokio::sync::Mutex::new(state(lua).1.subscribe()),
            closed: tokio_util::sync::CancellationToken::new(),
        })
    })?;
    stream::install(lua, &api)?;
    mare.set("projection", api)
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) fn register_userdata(lua: &Lua) -> mlua::Result<()> {
    reg::register_userdata::<Changes>(lua)?;
    reg::register_userdata::<Lease>(lua)?;
    reg::register_userdata::<stream::Stream>(lua)
}
