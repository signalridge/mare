//! Non-yielding baseline snapshot cut, registry, and paged `baseline.read` lifecycle (`SPEC §5.8.3`).

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use mare_protocol::{BaselineReadStale, BaselineSnapshotParams, SubscribeMode};
use mlua::{Function, LuaSerdeExt, Value};
use serde_json::Value as Json;
use tokio::sync::Notify;
use tokio::time::Instant;

use crate::Kernel;
use crate::dispatch::tap::{BaselineAnchor, ReliableFilter, SessionTarget, SubscribeCursorOutcome};

/// Idle expiry for an unread baseline (`SPEC §5.8.3`, fv2:176).
pub const BASELINE_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// Maximum encoded page payload returned by one `baseline.read` call, keeping JSON-RPC responses
/// well within single-message frame limits (`PEER_MAX_LINE`).
pub const BASELINE_PAGE_MAX_BYTES: usize = 512 * 1024;

/// A connection's live permission to page a baseline from this kernel's effective config.
pub type BaselineAccess = Arc<dyn Fn(&Json) -> bool + Send + Sync>;

struct BaselinePart {
    page: Function,
    release: Option<Function>,
    done: bool,
}

pub(crate) struct BaselineEntry {
    baseline_id: String,
    owner_ctx: u64,
    target: SessionTarget,
    session_epoch: String,
    parts: BTreeMap<String, BaselinePart>,
    last_touched: Instant,
    access: BaselineAccess,
}

fn release_parts(parts: impl IntoIterator<Item = BaselinePart>) {
    for part in parts {
        if let Some(release) = part.release {
            let _ = release.call::<()>(());
        }
    }
}

impl BaselineEntry {
    fn release_hooks(self) {
        release_parts(self.parts.into_values());
    }
}

#[derive(Default)]
pub(crate) struct BaselineRegistry {
    next_id: u64,
    by_id: HashMap<String, BaselineEntry>,
    active_by_conn_session: HashMap<(u64, SessionTarget), String>,
}

impl BaselineRegistry {
    fn next_baseline_id(&mut self, session_epoch: &str) -> String {
        self.next_id += 1;
        format!("bl-{session_epoch}-{}", self.next_id)
    }

    fn remove_by_id(&mut self, baseline_id: &str) -> Option<BaselineEntry> {
        let entry = self.by_id.remove(baseline_id)?;
        let key = (entry.owner_ctx, entry.target.clone());
        if self.active_by_conn_session.get(&key).is_some_and(|id| id == baseline_id) {
            self.active_by_conn_session.remove(&key);
        }
        Some(entry)
    }

    fn install(
        &mut self,
        entry: BaselineEntry,
        now: Instant,
        current_epoch_for: impl Fn(&SessionTarget) -> Option<String>,
    ) -> Vec<BaselineEntry> {
        let mut stale = Vec::new();
        let stale_ids: Vec<String> = self
            .by_id
            .iter()
            .filter(|(_, existing)| {
                now.saturating_duration_since(existing.last_touched) >= BASELINE_IDLE_TIMEOUT
                    || current_epoch_for(&existing.target).as_deref() != Some(existing.session_epoch.as_str())
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in stale_ids {
            if let Some(removed) = self.remove_by_id(&id) {
                stale.push(removed);
            }
        }
        let key = (entry.owner_ctx, entry.target.clone());
        if let Some(old_id) = self.active_by_conn_session.insert(key, entry.baseline_id.clone())
            && let Some(old) = self.by_id.remove(&old_id)
        {
            stale.push(old);
        }
        self.by_id.insert(entry.baseline_id.clone(), entry);
        stale
    }

    fn remove_owner(&mut self, owner_ctx: u64) -> Vec<BaselineEntry> {
        let ids: Vec<String> =
            self.by_id.iter().filter(|(_, e)| e.owner_ctx == owner_ctx).map(|(id, _)| id.clone()).collect();
        ids.into_iter().filter_map(|id| self.remove_by_id(&id)).collect()
    }

    fn remove_unauthorized(&mut self, config: &Json) -> Vec<BaselineEntry> {
        let ids: Vec<String> =
            self.by_id.iter().filter(|(_, e)| !(e.access)(config)).map(|(id, _)| id.clone()).collect();
        ids.into_iter().filter_map(|id| self.remove_by_id(&id)).collect()
    }

    fn drain_all(&mut self) -> Vec<BaselineEntry> {
        self.active_by_conn_session.clear();
        self.by_id.drain().map(|(_, e)| e).collect()
    }
}

#[derive(Default)]
struct CutParts {
    part_names: Vec<String>,
    parts: BTreeMap<String, BaselinePart>,
    retained: BTreeMap<String, Json>,
}

impl Kernel {
    /// Discover `(service, method)` pairs declared with `expose = "spi"`, `baseline = true` on
    /// currently mounted services, in deterministic order.
    pub fn baseline_spi_methods(&self) -> Vec<(String, String)> {
        let st = self.st();
        let mut out: Vec<(String, String)> = st
            .services
            .iter()
            .filter(|(_, entry)| !entry.lifetime.is_cancelled())
            .flat_map(|(service, entry)| {
                entry
                    .contract
                    .methods
                    .iter()
                    .filter(|(_, spec)| spec.baseline)
                    .map(move |(method, _)| (service.clone(), method.clone()))
            })
            .collect();
        out.sort();
        out
    }

    /// Run all `baseline = true` SPI cut hooks synchronously (non-yielding on the Lua thread).
    fn run_baseline_spi_cuts(&self) -> mlua::Result<CutParts> {
        let spi_methods = self.baseline_spi_methods();
        let mut invocations: Vec<(mlua::Table, Function)> = Vec::with_capacity(spi_methods.len());
        {
            let st = self.st();
            for (service, method) in &spi_methods {
                let Some(entry) = st.live_service(service) else { continue };
                let Value::Table(table) = entry.value.clone() else {
                    return Err(mlua::Error::runtime(format!("baseline service `{service}` must be a table")));
                };
                let func: Function = table
                    .get(method.as_str())
                    .map_err(|_| mlua::Error::runtime(format!("baseline SPI method `{service}.{method}` missing")))?;
                invocations.push((table, func));
            }
        }

        let mut part_names = Vec::new();
        let mut parts = BTreeMap::new();
        let mut retained = BTreeMap::new();

        for (table, func) in invocations {
            // Synchronous `Function::call` as host (`authority::as_host`): Lua yielding is refused,
            // and peer-initiated `events.subscribe` cuts are authorized at the protocol boundary.
            let res: Value = mare_shared::authority::as_host(|| func.call((table, Value::Nil)))?;
            let Value::Table(res_table) = res else {
                continue;
            };
            if let Some(ret) = res_table.get::<Option<Value>>("retained")?
                && !ret.is_nil()
                && let Json::Object(map) = mare_shared::lua::lua_to_json(self.lua(), ret)?
            {
                for (k, v) in map {
                    retained.insert(k, v);
                }
            }
            if let Some(part_list) = res_table.get::<Option<mlua::Table>>("parts")? {
                for item in part_list.sequence_values::<mlua::Table>() {
                    let item = item?;
                    let name: String = item.get("name")?;
                    let page: Function = item.get("page")?;
                    let release: Option<Function> = item.get("release")?;
                    if !parts.contains_key(&name) {
                        part_names.push(name.clone());
                    }
                    if let Some(replaced) = parts.insert(name, BaselinePart { page, release, done: false }) {
                        release_parts([replaced]);
                    }
                }
            }
        }

        Ok(CutParts { part_names, parts, retained })
    }

    fn build_snapshot(
        &self,
        owner_ctx: u64,
        target: SessionTarget,
        anchor: BaselineAnchor,
        cut: CutParts,
        extra_retained: BTreeMap<String, Json>,
        page_access: Option<BaselineAccess>,
    ) -> BaselineSnapshotParams {
        let mut retained = BTreeMap::new();
        retained.insert("events".to_string(), Json::Object(anchor.retained.into_iter().collect()));
        for (k, v) in cut.retained {
            retained.insert(k, v);
        }
        for (k, v) in extra_retained {
            retained.insert(k, v);
        }

        let mut part_names = cut.part_names;
        let baseline_id = if let Some(access) = page_access.filter(|access| access(&self.config())) {
            let now = Instant::now();
            let mut reg = self.0.baselines.lock().unwrap_or_else(|e| e.into_inner());
            let baseline_id = reg.next_baseline_id(&anchor.session_epoch);
            let entry = BaselineEntry {
                baseline_id: baseline_id.clone(),
                owner_ctx,
                target,
                session_epoch: anchor.session_epoch.clone(),
                parts: cut.parts,
                last_touched: now,
                access,
            };
            let released = reg.install(entry, now, |t| self.0.event_log.current_epoch_for_target(t));
            drop(reg);
            for old in released {
                old.release_hooks();
            }
            Some(baseline_id)
        } else {
            let old = {
                let mut reg = self.0.baselines.lock().unwrap_or_else(|e| e.into_inner());
                let id = reg.active_by_conn_session.get(&(owner_ctx, target)).cloned();
                id.and_then(|id| reg.remove_by_id(&id))
            };
            if let Some(old) = old {
                old.release_hooks();
            }
            release_parts(cut.parts.into_values());
            part_names.clear();
            None
        };

        BaselineSnapshotParams {
            session_id: anchor.session_id,
            session_epoch: anchor.session_epoch,
            seq: anchor.seq,
            baseline_id,
            retained,
            parts: part_names,
        }
    }

    /// Atomically subscribe a cursor; when entering `Baseline`, cut SPI parts + event log `seq = S`
    /// in one non-yielding step on the Lua thread and register the new active baseline.
    #[allow(clippy::too_many_arguments)]
    pub fn subscribe_with_baseline(
        &self,
        owner_ctx: u64,
        target: SessionTarget,
        requested_epoch: Option<&str>,
        last_seq: Option<u64>,
        live_only: bool,
        wants: ReliableFilter,
        wake: Option<std::sync::Arc<Notify>>,
        retain_filter: &dyn Fn(&str) -> bool,
        extra_retained: BTreeMap<String, Json>,
        include_state: bool,
        page_access: Option<BaselineAccess>,
    ) -> mlua::Result<(SubscribeCursorOutcome, Option<BaselineSnapshotParams>)> {
        let needs_baseline = self.0.event_log.will_need_baseline(&target, requested_epoch, last_seq, live_only);
        if !needs_baseline {
            let outcome = self.0.event_log.subscribe_cursor(target, requested_epoch, last_seq, live_only, wants, wake);
            self.taps_changed();
            return Ok((outcome, None));
        }

        let cut = if include_state { self.run_baseline_spi_cuts()? } else { CutParts::default() };
        let (outcome, session_id, events_retained) = self.0.event_log.subscribe_cursor_with_retained(
            target.clone(),
            requested_epoch,
            last_seq,
            live_only,
            wants,
            wake,
            retain_filter,
        );
        self.taps_changed();
        if outcome.mode != SubscribeMode::Baseline {
            release_parts(cut.parts.into_values());
            return Ok((outcome, None));
        }
        let anchor = BaselineAnchor {
            session_id,
            session_epoch: outcome.session_epoch.clone(),
            seq: outcome.seq.saturating_sub(1),
            retained: events_retained,
        };
        let snapshot = self.build_snapshot(owner_ctx, target, anchor, cut, extra_retained, page_access);
        Ok((outcome, Some(snapshot)))
    }

    /// Re-cut a new baseline and atomically re-anchor an evicted live cursor to `S' + 1`.
    #[allow(clippy::too_many_arguments)]
    pub fn reanchor_with_baseline(
        &self,
        owner_ctx: u64,
        target: SessionTarget,
        cursor_id: u64,
        retain_filter: &dyn Fn(&str) -> bool,
        extra_retained: BTreeMap<String, Json>,
        include_state: bool,
        page_access: Option<BaselineAccess>,
    ) -> mlua::Result<Option<BaselineSnapshotParams>> {
        if self.0.event_log.current_epoch_for_target(&target).is_none() {
            self.0.event_log.advance_cursor_to_tail(cursor_id);
            return Ok(None);
        }
        let cut = if include_state { self.run_baseline_spi_cuts()? } else { CutParts::default() };
        let Some(anchor) = self.0.event_log.reanchor_cursor_at_tail(cursor_id, retain_filter) else {
            release_parts(cut.parts.into_values());
            return Ok(None);
        };
        Ok(Some(self.build_snapshot(owner_ctx, target, anchor, cut, extra_retained, page_access)))
    }

    /// Core read path shared by JSON and Lua exports: returns `Ok(None)` when stale, or
    /// `Ok(Some((lua_result, next_cursor)))` after enforcing page bounds and lifecycle release.
    fn baseline_read_raw(
        &self,
        service: &str,
        owner_ctx: u64,
        baseline_id: &str,
        part: &str,
        cursor: Option<&str>,
    ) -> mlua::Result<Option<Value>> {
        if baseline_id.is_empty() || part.is_empty() {
            return Err(mlua::Error::external(mare_shared::errors::Coded {
                code: "invalid_arguments",
                message: "baseline_id and part must be non-empty strings".to_string(),
            }));
        }
        let config = self.config();
        let now = Instant::now();
        let page_fn = {
            let mut reg = self.0.baselines.lock().unwrap_or_else(|e| e.into_inner());
            let Some(entry) = reg.by_id.get(baseline_id) else {
                return Ok(None);
            };
            if entry.owner_ctx != owner_ctx {
                return Ok(None);
            }
            let expired = now.saturating_duration_since(entry.last_touched) >= BASELINE_IDLE_TIMEOUT;
            let current_epoch = self.0.event_log.current_epoch_for_target(&entry.target);
            let epoch_changed = current_epoch.as_deref() != Some(entry.session_epoch.as_str());
            let unauthorized = !(entry.access)(&config);
            if expired || epoch_changed || unauthorized {
                let removed = reg.remove_by_id(baseline_id);
                drop(reg);
                if let Some(removed) = removed {
                    removed.release_hooks();
                }
                return Ok(None);
            }
            let Some(part_entry) = entry.parts.get(part) else {
                return Err(mlua::Error::external(mare_shared::errors::Coded {
                    code: "baseline.unknown_part",
                    message: format!("unknown baseline part `{part}`"),
                }));
            };
            if part_entry.done {
                return Ok(None);
            }
            let page = part_entry.page.clone();
            if let Some(entry_mut) = reg.by_id.get_mut(baseline_id) {
                entry_mut.last_touched = now;
            }
            page
        };

        let cursor_arg = match cursor {
            Some(c) => Value::String(self.lua().create_string(c)?),
            None => Value::Nil,
        };
        let res: Value = page_fn.call((cursor_arg, BASELINE_PAGE_MAX_BYTES))?;
        // The page is still owned by the baseline until the exported value has passed the
        // same strict encoding and result contract as the RPC boundary.
        self.validate_result(service, "read", res.clone())
            .map_err(|msg| mlua::Error::external(super::service_error::ServiceCallError::Result(msg)))?;
        let next_cursor = match &res {
            Value::Table(t) => t.get::<Option<String>>("next_cursor")?,
            _ => None,
        };

        if next_cursor.is_none() {
            let mut release_to_run = None;
            let mut full_entry_to_release = None;
            {
                let mut reg = self.0.baselines.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(entry) = reg.by_id.get_mut(baseline_id) {
                    if let Some(part_entry) = entry.parts.get_mut(part) {
                        part_entry.done = true;
                        release_to_run = part_entry.release.take();
                    }
                    if entry.parts.values().all(|p| p.done) {
                        full_entry_to_release = reg.remove_by_id(baseline_id);
                    }
                }
            }
            if let Some(rel) = release_to_run {
                let _ = rel.call::<()>(());
            }
            if let Some(entry) = full_entry_to_release {
                entry.release_hooks();
            }
        }
        Ok(Some(res))
    }

    pub fn release_baselines_for_owner(&self, owner_ctx: u64) {
        let removed = self.0.baselines.lock().unwrap_or_else(|e| e.into_inner()).remove_owner(owner_ctx);
        for entry in removed {
            entry.release_hooks();
        }
    }

    pub fn owns_baseline(&self, owner_ctx: u64, baseline_id: &str) -> bool {
        self.0
            .baselines
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .by_id
            .get(baseline_id)
            .is_some_and(|entry| entry.owner_ctx == owner_ctx)
    }

    pub(crate) fn release_unauthorized_baselines(&self, config: &Json) {
        let removed = self.0.baselines.lock().unwrap_or_else(|e| e.into_inner()).remove_unauthorized(config);
        for entry in removed {
            entry.release_hooks();
        }
    }

    pub fn release_all_baselines(&self) {
        let removed = self.0.baselines.lock().unwrap_or_else(|e| e.into_inner()).drain_all();
        for entry in removed {
            entry.release_hooks();
        }
    }

    /// Expose `baseline_read(baseline_id, part, cursor)` to the built-in `baseline` plugin via
    /// `host_internal`, returning `{ "status": "stale" }` if released, superseded, expired
    /// (idle >= 60 s), or belonging to another session epoch.
    pub(crate) fn baseline_read_lua(
        &self,
        lua: &mlua::Lua,
        service: &str,
        owner_ctx: u64,
        args: mlua::MultiValue,
    ) -> mlua::Result<mlua::MultiValue> {
        let mut iter = args.into_iter();
        let baseline_id = match iter.next() {
            Some(Value::String(s)) => s.to_str()?.to_string(),
            _ => {
                return Err(mlua::Error::external(mare_shared::errors::Coded {
                    code: "invalid_arguments",
                    message: "baseline_id must be a string".to_string(),
                }));
            }
        };
        let part = match iter.next() {
            Some(Value::String(s)) => s.to_str()?.to_string(),
            _ => {
                return Err(mlua::Error::external(mare_shared::errors::Coded {
                    code: "invalid_arguments",
                    message: "part must be a string".to_string(),
                }));
            }
        };
        let cursor = match iter.next() {
            Some(Value::String(s)) => Some(s.to_str()?.to_string()),
            Some(Value::Nil) | None => None,
            _ => {
                return Err(mlua::Error::external(mare_shared::errors::Coded {
                    code: "invalid_arguments",
                    message: "cursor must be a string or nil".to_string(),
                }));
            }
        };
        let value = match self.baseline_read_raw(service, owner_ctx, &baseline_id, &part, cursor.as_deref())? {
            None => lua.to_value(&BaselineReadStale::stale())?,
            Some(res) => res,
        };
        Ok(mlua::MultiValue::from_vec(vec![value]))
    }
}
