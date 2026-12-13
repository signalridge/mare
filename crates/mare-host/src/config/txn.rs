//! The runtime config writer.
//!
//! Every runtime write (`mare.plugin`, `mare.config_clear`, RPC `options.set`) is a job submitted
//! to one host-owned queue and answered on a one-shot channel. A worker task runs the jobs one at a
//! time (`mare._config_run`, Lua: stage & validate → owner apply → publish); a notifier task
//! announces `option/changed` — the only place it is emitted — and then answers. Nothing is held
//! by the caller, so a caller that is cancelled only drops its reply channel. The core never
//! branches on a plugin's name.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use std::sync::{Arc, Weak};

use mlua::{MultiValue, Table, Value};
use tokio::sync::{mpsc, oneshot};

use crate::Host;
use mare_shared::txn_scope;

/// What a job's caller gets back: `true`, or `nil, message, info`.
type Reply = oneshot::Sender<Vec<Value>>;

struct Job {
    job: Value,
    reply: Reply,
    options_txn: Option<(u64, u64)>,
}

#[derive(Default)]
pub(crate) struct PendingReloads {
    plugins: BTreeSet<String>,
    busy_superseded: BTreeSet<String>,
    locks: BTreeMap<String, Rc<tokio::sync::Mutex<()>>>,
}

impl PendingReloads {
    /// Per-plugin non-blocking lock used with `try_lock` so reentrant writes cannot deadlock.
    fn plugin_lock(&mut self, plugin: &str) -> Rc<tokio::sync::Mutex<()>> {
        self.locks.entry(plugin.to_string()).or_insert_with(|| Rc::new(tokio::sync::Mutex::new(()))).clone()
    }

    /// Snapshot plugins with an unresolved failed/pending option reload for `/reload`.
    pub(crate) fn snapshot_pending(&self) -> BTreeSet<String> {
        self.plugins.clone()
    }

    /// Record committed non-live plugin changes (`reload`), live-drift reconciliation (`reconcile`),
    /// and retries for any touched plugin with an unresolved pending reload.
    pub(crate) fn record_commit(&mut self, reload: &[String], reconcile: &[String], touched: &[String]) -> Vec<String> {
        let mut items = Vec::new();
        let mut scheduled = BTreeSet::new();
        for name in reload.iter().chain(reconcile.iter()) {
            self.plugins.insert(name.clone());
            if scheduled.insert(name.clone()) {
                items.push(name.clone());
            }
        }
        for name in touched {
            if self.plugins.contains(name) && scheduled.insert(name.clone()) {
                items.push(name.clone());
            }
        }
        items
    }

    /// Clear a plugin's pending reload once it has applied/settled cleanly, unless a newer commit
    /// hit a busy reload lock while this reload was in progress.
    pub(crate) fn mark_succeeded(&mut self, plugin: &str) {
        if !self.busy_superseded.remove(plugin) {
            self.plugins.remove(plugin);
        }
    }

    /// Record an unresolved reload failure for `plugin`.
    pub(crate) fn mark_failed(&mut self, plugin: &str) {
        self.plugins.insert(plugin.to_owned());
    }

    fn begin_reload(&mut self, plugin: &str) {
        self.busy_superseded.remove(plugin);
    }

    fn mark_busy(&mut self, plugin: &str) {
        self.plugins.insert(plugin.to_owned());
        self.busy_superseded.insert(plugin.to_owned());
    }
}

fn safe_sensitive_summary(plugin: Option<&str>) -> String {
    match plugin {
        Some(name) => format!("plugin {name} reload failed (details omitted: sensitive configuration is set)"),
        None => "configuration error (details omitted: sensitive configuration is set)".to_string(),
    }
}

fn fail_closed_summary(plugin: Option<&str>) -> String {
    match plugin {
        Some(name) => format!("plugin {name} reload failed (error details omitted)"),
        None => "configuration error (error details omitted)".to_string(),
    }
}

#[derive(Clone, Copy)]
pub(crate) enum SensitiveCandidate<'a> {
    Job(&'a Value),
    Options(&'a Value),
}

#[derive(Clone, Debug)]
struct UnsafeLeaf {
    path: String,
    literal: String,
    is_string: bool,
}

type SensitiveSnapshot = std::result::Result<(Vec<String>, Vec<UnsafeLeaf>), ()>;

fn collect_sensitive_snapshot(
    lua: &mlua::Lua,
    k: &mare_kernel::Kernel,
    candidate: Option<SensitiveCandidate<'_>>,
) -> SensitiveSnapshot {
    let Ok(kcfg_lua) = mare_shared::lua::json_to_lua(lua, &k.config()) else {
        return Err(());
    };
    let Ok(plugin_schemas_opt) = mare_shared::lua::core::config::plugin_schemas(lua) else {
        return Err(());
    };
    let plugin_schemas_val = plugin_schemas_opt.map(Value::Table).unwrap_or(Value::Nil);
    let (candidate_val, is_job) = match candidate {
        Some(SensitiveCandidate::Job(v)) => (v.clone(), true),
        Some(SensitiveCandidate::Options(v)) => (v.clone(), false),
        None => (Value::Nil, false),
    };

    let collect_fn: mlua::Result<mlua::Function> = lua
        .load(
            r#"
            local kcfg, plugin_schemas, candidate, is_job, json_null = ...
            local is_sens = mare and mare.config_is_sensitive
            local config_redact = mare and mare.config_redact
            if type(is_sens) ~= "function" or type(config_redact) ~= "function" then
                error("mare config redactor unavailable")
            end
            local MAX_DEPTH = 64
            local secrets, unsafe_leaves, unsafe_seen = {}, {}, {}
            local visiting_walk, visiting_leaf, visiting_schema = {}, {}, {}

            local function leaf_is_sensitive(path, val, force_sens)
                if force_sens then
                    return true
                end
                local _, red = config_redact(path, val)
                return red == true
            end

            local function table_is_sensitive(path, force_sens)
                if force_sens or is_sens(path) then
                    return true
                end
                local _, red = config_redact(path, {})
                return red == true
            end

            local function add_unsafe(path, literal, is_str)
                local p = tostring(path or "")
                local lit = tostring(literal or "")
                local key = p .. "\0" .. (is_str and "1" or "0") .. "\0" .. lit
                if not unsafe_seen[key] then
                    unsafe_seen[key] = true
                    unsafe_leaves[#unsafe_leaves + 1] = { p, lit, is_str }
                end
            end

            local function record(path, val)
                if val == nil or val == json_null or (mare and val == mare.null) then return end
                local t = type(val)
                if t == "string" then
                    if #val >= 4 then
                        secrets[#secrets + 1] = val
                    elseif val ~= "" then
                        add_unsafe(path, val, true)
                    end
                elseif t == "number" or t == "boolean" then
                    add_unsafe(path, tostring(val), false)
                else
                    add_unsafe(path, "", false)
                end
            end

            local function walk_leaf(path, val, depth)
                if depth > MAX_DEPTH then
                    add_unsafe(path, "", false)
                    return
                end
                if type(val) == "table" then
                    if visiting_leaf[val] then return end
                    visiting_leaf[val] = true
                    for lk, lv in pairs(val) do
                        walk_leaf(path .. "." .. tostring(lk), lv, depth + 1)
                    end
                    visiting_leaf[val] = nil
                    return
                end
                record(path, val)
            end

            local function walk(prefix, tbl, force_sens, depth)
                if depth > MAX_DEPTH then
                    add_unsafe(prefix, "", false)
                    return
                end
                if type(tbl) ~= "table" or visiting_walk[tbl] then return end
                visiting_walk[tbl] = true
                for key, val in pairs(tbl) do
                    local path = prefix ~= "" and (prefix .. "." .. tostring(key)) or tostring(key)
                    if type(val) == "table" then
                        if table_is_sensitive(path, force_sens) then
                            walk_leaf(path, val, depth + 1)
                        else
                            walk(path, val, false, depth + 1)
                        end
                    elseif leaf_is_sensitive(path, val, force_sens) then
                        record(path, val)
                    end
                end
                visiting_walk[tbl] = nil
            end

            local function walk_schema(prefix, entry, parent_sens, depth)
                if depth > MAX_DEPTH then
                    add_unsafe(prefix, "", false)
                    return
                end
                if type(entry) ~= "table" or visiting_schema[entry] then return end
                visiting_schema[entry] = true
                local sens = parent_sens or (entry.sensitive == true)
                if entry.default ~= nil then
                    if type(entry.default) == "table" then
                        if table_is_sensitive(prefix, sens) then
                            walk_leaf(prefix, entry.default, depth + 1)
                        else
                            walk(prefix, entry.default, false, depth + 1)
                        end
                    elseif leaf_is_sensitive(prefix, entry.default, sens) then
                        record(prefix, entry.default)
                    end
                end
                if type(entry.fields) == "table" then
                    for fk, fv in pairs(entry.fields) do
                        walk_schema(prefix .. "." .. tostring(fk), fv, sens, depth + 1)
                    end
                end
                if type(entry.variants) == "table" then
                    for _, vv in ipairs(entry.variants) do
                        walk_schema(prefix, vv, sens, depth + 1)
                    end
                end
                visiting_schema[entry] = nil
            end

            local function walk_candidate_kv(path, val)
                if val == nil then return end
                if type(val) == "table" then
                    if table_is_sensitive(path, false) then
                        walk_leaf(path, val, 1)
                    else
                        walk(path, val, false, 1)
                    end
                elseif leaf_is_sensitive(path, val, false) then
                    record(path, val)
                end
            end

            if type(candidate) == "table" then
                if is_job then
                    if type(candidate.ops) == "table" then
                        for _, op in ipairs(candidate.ops) do
                            if type(op) == "table" and type(op.path) == "string" then
                                walk_candidate_kv(op.path, op.patch)
                            end
                        end
                    end
                    for k, v in pairs(candidate) do
                        if type(k) == "string" and k ~= "ops" and k ~= "at" then
                            walk_candidate_kv(k, v)
                        end
                    end
                else
                    for path, val in pairs(candidate) do
                        if type(path) == "string" then
                            walk_candidate_kv(path, val)
                        end
                    end
                end
            end

            if type(kcfg) == "table" then walk("", kcfg, false, 1) end
            if type(mare.config) == "table" then walk("", mare.config, false, 1) end
            if type(plugin_schemas) == "table" then
                for pname, schema in pairs(plugin_schemas) do
                    if type(schema) == "table" then
                        for key, entry in pairs(schema) do
                            walk_schema("plugins." .. tostring(pname) .. "." .. tostring(key), entry, false, 1)
                        end
                    end
                end
            end
            if type(mare.options) == "table" then
                for opt_name, def in pairs(mare.options) do
                    walk_schema(tostring(opt_name), def, false, 1)
                end
            end

            return secrets, unsafe_leaves
            "#,
        )
        .set_name("@core/txn_collect_sensitive")
        .into_function();

    let Ok(func) = collect_fn else {
        return Err(());
    };
    let Ok((secrets, raw_unsafe)) =
        func.call::<(Vec<String>, Table)>((kcfg_lua, plugin_schemas_val, candidate_val, is_job, Value::NULL))
    else {
        return Err(());
    };
    let mut unsafe_leaves = Vec::new();
    for entry in raw_unsafe.sequence_values::<Table>() {
        let Ok(row) = entry else {
            return Err(());
        };
        let (Ok(path), Ok(literal), Ok(is_string)) = (row.get::<String>(1), row.get::<String>(2), row.get::<bool>(3))
        else {
            return Err(());
        };
        unsafe_leaves.push(UnsafeLeaf { path, literal, is_string });
    }
    Ok((secrets, unsafe_leaves))
}

fn path_overlaps(a: &str, b: &str) -> bool {
    a == b
        || a.strip_prefix(b).is_some_and(|rest| rest.starts_with('.'))
        || b.strip_prefix(a).is_some_and(|rest| rest.starts_with('.'))
}

/// Returns `Some(plugin_name)` iff `path` is a 3+-segment plugin option (`plugins.<plugin>.<rest>`)
/// with non-empty `<plugin>` and `<rest>`. Two-segment `plugins.<mgr_key>` paths return `None`.
fn plugin_option_owner(path: &str) -> Option<&str> {
    let rest = path.strip_prefix("plugins.")?;
    let (pname, sub) = rest.split_once('.')?;
    (!pname.is_empty() && !sub.is_empty()).then_some(pname)
}

fn contains_token(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    haystack.match_indices(needle).any(|(idx, _)| {
        let before_ok = haystack[..idx].chars().next_back().is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_');
        let after_idx = idx + needle.len();
        let after_ok = haystack[after_idx..].chars().next().is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_');
        before_ok && after_ok
    })
}

const MAX_TRAVERSAL_DEPTH: usize = 64;

fn walk_candidate_table(
    prefix: &str,
    tbl: &Table,
    depth: usize,
    seen: &mut BTreeSet<usize>,
    paths: &mut Vec<String>,
) -> std::result::Result<(), ()> {
    if depth > MAX_TRAVERSAL_DEPTH {
        return Err(());
    }
    let ptr = tbl.to_pointer() as usize;
    if !seen.insert(ptr) {
        return Err(());
    }
    let mut has_entries = false;
    let mut has_int = false;
    let mut has_str = false;
    for pair in tbl.pairs::<Value, Value>() {
        let (k, v) = pair.map_err(|_| ())?;
        has_entries = true;
        match k {
            Value::Integer(_) => {
                if has_str || prefix.is_empty() {
                    return Err(());
                }
                has_int = true;
            }
            Value::String(ks) => {
                if has_int {
                    return Err(());
                }
                has_str = true;
                let key = ks.to_str().map_err(|_| ())?;
                let next = if prefix.is_empty() { key.to_string() } else { format!("{prefix}.{key}") };
                match v {
                    Value::Table(sub) => walk_candidate_table(&next, &sub, depth + 1, seen, paths)?,
                    _ => paths.push(next),
                }
            }
            _ => return Err(()),
        }
    }
    if (!has_entries || has_int) && !prefix.is_empty() {
        paths.push(prefix.to_string());
    }
    seen.remove(&ptr);
    Ok(())
}

fn candidate_paths(candidate: SensitiveCandidate<'_>) -> Option<Vec<String>> {
    let mut seen = BTreeSet::new();
    let mut paths = Vec::new();
    match candidate {
        SensitiveCandidate::Job(val) => {
            let Value::Table(tbl) = val else {
                return None;
            };
            for pair in tbl.pairs::<Value, Value>() {
                let Ok((Value::String(ks), _)) = pair else {
                    return None;
                };
                let Ok(key) = ks.to_str() else {
                    return None;
                };
                if key != "ops" && key != "at" {
                    return None;
                }
            }
            let Value::Table(ops_tbl) = tbl.get::<Option<Value>>("ops").ok().flatten()? else {
                return None;
            };
            seen.insert(tbl.to_pointer() as usize);
            seen.insert(ops_tbl.to_pointer() as usize);
            for item in ops_tbl.sequence_values::<Value>() {
                let Value::Table(op) = item.ok()? else {
                    return None;
                };
                let op_path = op.get::<String>("path").ok()?;
                match op.get::<Option<Value>>("patch").ok().flatten() {
                    Some(Value::Table(patch_tbl)) => {
                        walk_candidate_table(&op_path, &patch_tbl, 1, &mut seen, &mut paths).ok()?;
                    }
                    _ => paths.push(op_path),
                }
            }
        }
        SensitiveCandidate::Options(val) => {
            let Value::Table(tbl) = val else {
                return None;
            };
            walk_candidate_table("", tbl, 1, &mut seen, &mut paths).ok()?;
        }
    }
    Some(paths)
}

fn unsafe_leaves_affect_candidate(unsafe_leaves: &[UnsafeLeaf], candidate: Option<SensitiveCandidate<'_>>) -> bool {
    if unsafe_leaves.is_empty() {
        return false;
    }
    if unsafe_leaves.iter().any(|leaf| leaf.path.is_empty() || (!leaf.is_string && leaf.literal.is_empty())) {
        return true;
    }
    let Some(candidate_val) = candidate else {
        return true;
    };
    let Some(cpaths) = candidate_paths(candidate_val) else {
        return true;
    };
    let mut touched_plugins = BTreeSet::new();
    let mut touches_non_plugin = false;
    for cp in &cpaths {
        if let Some(pname) = plugin_option_owner(cp) {
            touched_plugins.insert(pname);
        } else {
            touches_non_plugin = true;
        }
    }
    unsafe_leaves.iter().any(|leaf| {
        if let Some(pname) = plugin_option_owner(&leaf.path) {
            cpaths.iter().any(|cp| path_overlaps(&leaf.path, cp)) || touched_plugins.contains(pname)
        } else {
            touches_non_plugin || cpaths.iter().any(|cp| path_overlaps(&leaf.path, cp))
        }
    })
}

fn sanitize_with_snapshots(
    lua: &mlua::Lua,
    plugin: Option<&str>,
    candidate: Option<SensitiveCandidate<'_>>,
    snapshots: &[&SensitiveSnapshot],
    msg: &str,
) -> String {
    let mut out = mare_shared::redact::redact_str(msg);
    out = mare_shared::wire_projection::project_str(lua, &out);
    let mut secrets = Vec::new();
    let mut unsafe_leaves = Vec::new();
    for snap in snapshots {
        let Ok((items, snap_unsafe)) = snap else {
            return fail_closed_summary(plugin);
        };
        secrets.extend(items.iter().cloned());
        unsafe_leaves.extend(snap_unsafe.iter().cloned());
    }

    if unsafe_leaves.iter().any(|leaf| leaf.path.is_empty() || (!leaf.is_string && leaf.literal.is_empty())) {
        return safe_sensitive_summary(plugin);
    }

    secrets.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    secrets.dedup();
    for secret in secrets {
        if secret.len() >= 4 && out.contains(&secret) {
            out = out.replace(&secret, "[REDACTED]");
        }
    }

    let trigger_safe_summary = if plugin.is_some() {
        !unsafe_leaves.is_empty()
    } else {
        unsafe_leaves_affect_candidate(&unsafe_leaves, candidate)
            || unsafe_leaves.iter().any(|leaf| {
                if leaf.is_string {
                    !leaf.literal.is_empty() && out.contains(&leaf.literal)
                } else {
                    contains_token(&out, &leaf.literal)
                }
            })
    };
    if trigger_safe_summary {
        return safe_sensitive_summary(plugin);
    }

    out
}

/// Fail-closed sanitization across pattern-matched credentials, `wire_projection`, and ALL
/// `sensitive = true` values (materialized config, schema defaults, and uncommitted candidates).
pub(crate) fn sanitize_config_error(
    lua: &mlua::Lua,
    k: &mare_kernel::Kernel,
    plugin: Option<&str>,
    candidate: Option<SensitiveCandidate<'_>>,
    msg: &str,
) -> String {
    let snap = collect_sensitive_snapshot(lua, k, candidate);
    sanitize_with_snapshots(lua, plugin, candidate, &[&snap], msg)
}

/// Announcements of one finished write (or of a direct core option write), then its answer.
struct Notice {
    notices: Vec<Table>,
    reload: Vec<String>,
    pre_sensitive: Option<SensitiveSnapshot>,
    reply: Option<(Reply, Vec<Value>)>,
    options_txn: Option<(u64, u64)>,
}

fn payload(lua: &mlua::Lua, path: &str, value: Value) -> mlua::Result<MultiValue> {
    let t = lua.create_table()?;
    t.set("name", path)?;
    t.set("value", value)?;
    Ok(MultiValue::from_vec(vec![Value::Table(t)]))
}

/// The notifier queue, shared with `mare.o.x = v`'s announcement (`runtime.rs`).
#[derive(Clone)]
pub(super) struct Notifier(mpsc::UnboundedSender<Notice>);

impl Notifier {
    /// Announce `{ name, value }` (already redacted by the caller) without an answer.
    pub(super) fn announce(&self, notice: Table) {
        let _ = self.0.send(Notice {
            notices: vec![notice],
            reload: vec![],
            pre_sensitive: None,
            reply: None,
            options_txn: None,
        });
    }
}

fn start_notifier(host: Weak<Host>, pending: Rc<RefCell<PendingReloads>>) -> Notifier {
    let (tx, mut rx) = mpsc::unbounded_channel::<Notice>();
    tokio::task::spawn_local(async move {
        while let Some(n) = rx.recv().await {
            let Some(h) = host.upgrade() else { break };
            let lua = h.lua().clone();
            let k = h.kernel.clone();
            drop(h);
            // each batch in its own task, started in order: the notifier never waits on a
            // listener, so a listener that writes config and waits for it does not wait on the
            // notifier (its write's announcements start while the outer listener waits)
            tokio::task::spawn_local(announce(lua, k, pending.clone(), n));
        }
    });
    Notifier(tx)
}

/// Emit `option/changed`, reload affected plugins, and answer the writer (truthfully returning any
/// structured reload error without rolling back the committed plugin config).
async fn announce(lua: mlua::Lua, k: mare_kernel::Kernel, pending: Rc<RefCell<PendingReloads>>, n: Notice) {
    let pre_sensitive = n.pre_sensitive;
    let has_reply = n.reply.is_some();
    let notices = n.notices;
    let reload = n.reload;
    let (mut failed_plugins, failed_messages) = txn_scope::scope_options_txn(n.options_txn, async {
        for t in notices {
            k.emit("option/changed", MultiValue::from_vec(vec![Value::Table(t)])).await;
        }
        let mut failed_plugins: Vec<String> = Vec::new();
        let mut failed_messages: Vec<String> = Vec::new();
        for name in &reload {
            let lock = pending.borrow_mut().plugin_lock(name);
            let Ok(_guard) = lock.try_lock() else {
                let busy_err = "reload already in progress; retry afterwards";
                pending.borrow_mut().mark_busy(name);
                failed_plugins.push(name.clone());
                failed_messages.push(format!("plugin {name} reload failed: {busy_err}"));
                continue;
            };
            pending.borrow_mut().begin_reload(name);
            let definitions = k.def_names();
            let cfg = k.config();
            let enabled = cfg
                .get(mare_shared::PLUGINS_KEY)
                .and_then(|p| p.get(name))
                .and_then(|p| p.get("enabled"))
                .and_then(|v| v.as_bool())
                != Some(false);
            if k.plugin_active(name) || (enabled && definitions.iter().any(|d| d == name)) {
                // Snapshot sensitive config BEFORE reload_report().await so concurrent writes
                // during async suspension cannot strip secrets that were active at reload time.
                let pre_reload_sensitive = collect_sensitive_snapshot(&lua, &k, None);
                let err = match k.reload_report(Some(name)).await {
                    Ok(report) => {
                        if !report.failures.is_empty() {
                            Some(report.failures.join("; "))
                        } else if report.failed_plugins.iter().any(|p| p == name)
                            || report.restored.iter().any(|r| r == name)
                            || report.kept.iter().any(|k| k == name)
                        {
                            Some(format!("plugin {name} did not reload"))
                        } else {
                            let post_enabled = k
                                .config()
                                .get(mare_shared::PLUGINS_KEY)
                                .and_then(|p| p.get(name))
                                .and_then(|p| p.get("enabled"))
                                .and_then(|v| v.as_bool())
                                != Some(false);
                            let post_known = k.def_names().iter().any(|d| d == name);
                            let settled = report.applied.iter().any(|a| a == name)
                                || report.started.iter().any(|s| s == name)
                                || ((!post_enabled || !post_known) && !k.plugin_active(name));
                            if settled {
                                None
                            } else if let Some(pending_note) = report
                                .pending
                                .iter()
                                .find(|entry| entry.as_str() == name || entry.starts_with(&format!("{name} ")))
                            {
                                Some(format!("plugin {name} is still pending: {pending_note}"))
                            } else {
                                Some(format!("plugin {name} did not apply"))
                            }
                        }
                    }
                    Err(e) => Some(e.to_string()),
                };
                if let Some(err) = err {
                    let post_reload_sensitive = collect_sensitive_snapshot(&lua, &k, None);
                    let mut snaps = Vec::with_capacity(3);
                    if let Some(ref pre_commit) = pre_sensitive {
                        snaps.push(pre_commit);
                    }
                    snaps.push(&pre_reload_sensitive);
                    snaps.push(&post_reload_sensitive);
                    let redacted = sanitize_with_snapshots(&lua, Some(name), None, &snaps, &err);
                    tracing::warn!("plugin {name} reload after runtime option write failed: {redacted}");
                    pending.borrow_mut().mark_failed(name);
                    failed_plugins.push(name.clone());
                    let msg = if redacted.starts_with(&format!("plugin {name} reload failed")) {
                        redacted.clone()
                    } else {
                        format!("plugin {name} reload failed: {redacted}")
                    };
                    failed_messages.push(msg);
                    if !has_reply {
                        k.add_problem(format!("plugin {name} reload after a runtime option write failed: {redacted}"));
                    }
                } else {
                    pending.borrow_mut().mark_succeeded(name);
                }
            } else {
                pending.borrow_mut().mark_succeeded(name);
            }
        }
        (failed_plugins, failed_messages)
    })
    .await;
    if let Some((reply, values)) = n.reply {
        if !failed_plugins.is_empty() {
            failed_plugins.sort();
            failed_plugins.dedup();
            let mut prefix_msg: Option<String> = None;
            if values.first().is_some_and(Value::is_nil)
                && let Some(Value::String(s)) = values.get(1)
                && let Ok(text) = s.to_str()
            {
                prefix_msg = Some(sanitize_config_error(&lua, &k, None, None, &text));
            }
            let combined = match prefix_msg {
                Some(prev) => format!("{prev}; {}", failed_messages.join("; ")),
                None => failed_messages.join("; "),
            };
            let prev_info = values.get(2).and_then(Value::as_table);
            let _ = reply.send(reload_failure(&lua, &combined, &failed_plugins, prev_info));
        } else {
            let _ = reply.send(values);
        }
    }
}

pub(super) fn install(host: &Arc<Host>, lua: &mlua::Lua) -> mlua::Result<Notifier> {
    let pending = host.pending_option_reloads.clone();
    let notifier = start_notifier(Arc::downgrade(host), pending.clone());
    let (jobs_tx, jobs_rx) = mpsc::unbounded_channel::<Job>();
    // the number of the transaction the worker is running (0: idle)
    let running = Rc::new(Cell::new(0u64));
    let worker_rx = Rc::new(RefCell::new(Some(jobs_rx)));
    {
        let (running, worker_rx, notifier, host) = (running.clone(), worker_rx, notifier.clone(), Arc::downgrade(host));
        mare_shared::lua::core::config::set_config_submit(
            lua,
            mare_shared::lua::reg::internal_async_fn(lua, move |lua, job: Value| {
                let (running, worker_rx, notifier, host, jobs_tx, pending) = (
                    running.clone(),
                    worker_rx.clone(),
                    notifier.clone(),
                    host.clone(),
                    jobs_tx.clone(),
                    pending.clone(),
                );
                async move {
                    // a write from inside an owner's `option/apply` of the running write would wait
                    // on itself: refused at once (an expired number — that write already ended —
                    // queues normally)
                    if txn_scope::current().is_some_and(|id| id == running.get()) {
                        return Ok(MultiValue::from_vec(vec![
                            Value::Nil,
                            Value::String(lua.create_string(
                                "config write inside option/apply of the same write; do it from option/changed or after the write returns",
                            )?),
                        ]));
                    }
                    // the worker starts with the first job (inside the local task set by then)
                    if let Some(rx) = worker_rx.borrow_mut().take() {
                        start_worker(host, rx, running.clone(), notifier, pending);
                    }
                    let (tx, rx) = oneshot::channel();
                    let options_txn = txn_scope::current_options_txn();
                    let _ = jobs_tx.send(Job { job, reply: tx, options_txn });
                    match rx.await {
                        Ok(values) => Ok(MultiValue::from_vec(values)),
                        Err(_) => Err(mlua::Error::runtime("the config writer stopped")),
                    }
                }
            })?,
        )?;
    }
    install_primitives(host, lua)?;
    Ok(notifier)
}

fn start_worker(
    host: Weak<Host>,
    mut rx: mpsc::UnboundedReceiver<Job>,
    running: Rc<Cell<u64>>,
    notifier: Notifier,
    pending: Rc<RefCell<PendingReloads>>,
) {
    struct ConfigTxnGuard {
        running: Rc<Cell<u64>>,
        kernel: mare_kernel::Kernel,
        seq: u64,
    }
    impl Drop for ConfigTxnGuard {
        fn drop(&mut self) {
            self.running.set(0);
            self.kernel.end_config_txn(self.seq);
        }
    }

    tokio::task::spawn_local(async move {
        let mut next = 0u64;
        while let Some(Job { job, reply, options_txn }) = rx.recv().await {
            if reply.is_closed() {
                continue; // the caller was cancelled before its write started
            }
            let Some(h) = host.upgrade() else { break };
            let lua = h.lua().clone();
            let k = h.kernel.clone();
            drop(h);
            next += 1;
            running.set(next);
            let tx_seq = k.begin_config_txn();
            let txn_guard = ConfigTxnGuard { running: running.clone(), kernel: k.clone(), seq: tx_seq };
            let job_snapshot = job.clone();
            // fetched every time: a config reload reinstalls the config layer
            let run = mare_shared::lua::core::config::config_run(&lua);
            let result: mlua::Result<Table> = match run {
                Ok(run) => {
                    txn_scope::scope_config_txn(
                        Some((k.id(), tx_seq)),
                        txn_scope::scope_options_txn(options_txn, txn_scope::scope(next, run.call_async::<Table>(job))),
                    )
                    .await
                }
                Err(e) => Err(e),
            };
            drop(txn_guard);
            let mut outcome = match result {
                Ok(r) => match answer(&lua, &r) {
                    Ok(x) => x,
                    Err(e) => {
                        let safe = sanitize_config_error(
                            &lua,
                            &k,
                            None,
                            Some(SensitiveCandidate::Job(&job_snapshot)),
                            &e.to_string(),
                        );
                        AnswerOutcome::err(failure(&lua, &safe))
                    }
                },
                Err(e) => {
                    let safe = sanitize_config_error(
                        &lua,
                        &k,
                        None,
                        Some(SensitiveCandidate::Job(&job_snapshot)),
                        &e.to_string(),
                    );
                    AnswerOutcome::err(failure(&lua, &safe))
                }
            };
            if let Some(Value::String(s)) = outcome.values.get(1)
                && outcome.values.first().is_some_and(Value::is_nil)
                && let Ok(text) = s.to_str()
            {
                let safe = sanitize_config_error(&lua, &k, None, Some(SensitiveCandidate::Job(&job_snapshot)), &text);
                tracing::warn!("runtime config write failed: {safe}");
                if safe != text.as_ref()
                    && let Ok(safe_str) = lua.create_string(&safe)
                {
                    outcome.values[1] = Value::String(safe_str);
                }
            } else if outcome.values.first().is_some_and(Value::is_nil) {
                tracing::warn!("runtime config write failed");
            }
            let reload_items = if outcome.committed {
                pending.borrow_mut().record_commit(&outcome.reload, &outcome.reconcile, &outcome.touched)
            } else {
                Vec::new()
            };
            if outcome.notices.is_empty() && reload_items.is_empty() {
                let _ = reply.send(outcome.values);
            } else {
                let pre_sensitive = (!reload_items.is_empty())
                    .then(|| collect_sensitive_snapshot(&lua, &k, Some(SensitiveCandidate::Job(&job_snapshot))));
                let _ = notifier.0.send(Notice {
                    notices: outcome.notices,
                    reload: reload_items,
                    pre_sensitive,
                    reply: Some((reply, outcome.values)),
                    options_txn,
                });
            }
        }
    });
}

fn failure(lua: &mlua::Lua, msg: &str) -> Vec<Value> {
    vec![Value::Nil, lua.create_string(msg).map(Value::String).unwrap_or(Value::Nil)]
}

fn reload_failure(lua: &mlua::Lua, msg: &str, plugins: &[String], prev_info: Option<&mlua::Table>) -> Vec<Value> {
    let msg_val = lua.create_string(msg).map(Value::String).unwrap_or(Value::Nil);
    let info = lua
        .create_table()
        .and_then(|t| {
            t.set("kind", "reload_failed")?;
            t.set("committed", true)?;
            let plugins_tbl = lua.create_table()?;
            for (idx, name) in plugins.iter().enumerate() {
                plugins_tbl.raw_set(idx + 1, name.as_str())?;
            }
            t.set("plugins", plugins_tbl)?;
            if let Some(prev) = prev_info {
                for key in ["applied", "not_applied"] {
                    if let Ok(val) = prev.raw_get::<Value>(key)
                        && !val.is_nil()
                    {
                        t.set(key, val)?;
                    }
                }
            }
            Ok(Value::Table(t))
        })
        .unwrap_or(Value::Nil);
    vec![Value::Nil, msg_val, info]
}

struct AnswerOutcome {
    values: Vec<Value>,
    notices: Vec<Table>,
    reload: Vec<String>,
    reconcile: Vec<String>,
    touched: Vec<String>,
    committed: bool,
}

impl AnswerOutcome {
    fn err(values: Vec<Value>) -> Self {
        Self { values, notices: vec![], reload: vec![], reconcile: vec![], touched: vec![], committed: false }
    }
}

/// `_config_run`'s result `{ ok, msg?, info?, notices?, reload?, reconcile?, touched? }` → the caller's answer,
/// the announcements, the plugins with committed config reloads, live-reconcile plugins, and touched plugins.
fn answer(lua: &mlua::Lua, r: &Table) -> mlua::Result<AnswerOutcome> {
    let notices: Vec<Table> = r.get::<Option<Vec<Table>>>("notices")?.unwrap_or_default();
    let reload: Vec<String> = r.get::<Option<Vec<String>>>("reload")?.unwrap_or_default();
    let reconcile: Vec<String> = r.get::<Option<Vec<String>>>("reconcile")?.unwrap_or_default();
    let touched: Vec<String> = r.get::<Option<Vec<String>>>("touched")?.unwrap_or_default();
    if r.get::<bool>("ok")? {
        return Ok(AnswerOutcome {
            values: vec![Value::Boolean(true)],
            notices,
            reload,
            reconcile,
            touched,
            committed: true,
        });
    }
    let msg: Value = r.get("msg")?;
    let info: Value = r.get("info")?;
    let committed = matches!(&info, Value::Table(t) if t.get::<Option<bool>>("committed").ok().flatten() == Some(true));
    let msg = if msg.is_nil() { Value::String(lua.create_string("config write failed")?) } else { msg };
    Ok(AnswerOutcome { values: vec![Value::Nil, msg, info], notices, reload, reconcile, touched, committed })
}

/// Primitives `config_txn.lua` uses inside a transaction.
fn install_primitives(host: &Arc<Host>, lua: &mlua::Lua) -> mlua::Result<()> {
    let kernel = host.kernel.clone();
    // the owner's live value of an option (`option/current`, bail): a service's state can differ
    // from the configured value (a policy set with `/approval`); nil when the owner keeps none.
    // `option/current` and `option/apply` carry real values, so they are declared `expose = "process"`:
    // no event stream, headless output or remote hook sees them
    let k = kernel.clone();
    mare_shared::lua::core::config::set_option_current(
        lua,
        mare_shared::lua::reg::internal_async_fn(lua, move |lua, path: String| {
            let k = k.clone();
            async move { Ok(k.bail("option/current", payload(&lua, &path, Value::Nil)?).await) }
        })?,
    )?;
    // the owner applies one leaf and may refuse it (an error: a failed save)
    let k = kernel.clone();
    mare_shared::lua::core::config::set_option_apply(
        lua,
        mare_shared::lua::reg::internal_async_fn(lua, move |lua, (path, value): (String, Value)| {
            let k = k.clone();
            async move { k.emit_checked("option/apply", payload(&lua, &path, value)?).await }
        })?,
    )?;
    // can `value` go into the kernel's config copy? (checked while staging, so publishing cannot fail)
    mare_shared::lua::core::config::set_config_convertible(
        lua,
        mare_shared::lua::reg::internal_sync_fn(lua, |lua, value: Value| {
            match mare_shared::lua::config_to_json(lua, value) {
                Ok(_) => Ok((true, Value::Nil)),
                Err(e) => Ok((false, Value::String(lua.create_string(e.to_string())?))),
            }
        })?,
    )?;
    // the running plugin's own `cfg` table, nil if not running
    let k = kernel.clone();
    mare_shared::lua::core::config::set_plugin_running(
        lua,
        mare_shared::lua::reg::internal_sync_fn(lua, move |_, name: String| Ok(k.plugin_cfg(&name)))?,
    )?;
    // the value `name` runs with for option `key` when its committed value is `value` (`present`
    // false: absent): the declared default with it merged in, as at startup
    let k = kernel.clone();
    mare_shared::lua::core::config::set_plugin_effective(
        lua,
        mare_shared::lua::reg::internal_sync_fn(
            lua,
            move |lua, (name, key, present, value): (String, String, bool, Value)| {
                let committed = if present { Some(mare_shared::lua::config_to_json(lua, value)?) } else { None };
                match k.plugin_option_effective(&name, &key, committed)? {
                    Some(v) => mare_shared::lua::config_to_lua(lua, &v),
                    None => Ok(Value::Nil),
                }
            },
        )?,
    )?;
    // the kernel's config copy of `plugins.<name>.<key>` (absent: removed); `json` is converted in
    // the staging step, so this never fails at the publish point
    let k = kernel.clone();
    let weak_host = Arc::downgrade(host);
    mare_shared::lua::core::config::set_plugin_kernel_sync(
        lua,
        mare_shared::lua::reg::internal_sync_fn(lua, move |lua, (name, key, value): (String, String, Value)| {
            let json = match value {
                Value::Nil => None,
                v => Some(mare_shared::lua::config_to_json(lua, v)?),
            };
            let mut cfg = k.config();
            if let Some(root) = cfg.as_object_mut() {
                let plugins = root.entry(mare_shared::PLUGINS_KEY).or_insert_with(|| serde_json::json!({}));
                let own = plugins
                    .as_object_mut()
                    .map(|p| p.entry(name.clone()).or_insert_with(|| serde_json::json!({})))
                    .and_then(|own| own.as_object_mut());
                if let Some(own) = own {
                    match json {
                        None => own.remove(&key),
                        Some(v) => own.insert(key, v),
                    };
                }
                if let Some(h) = weak_host.upgrade() {
                    super::commit_kernel_config(&h.kernel, &h.workspace, cfg);
                } else {
                    k.set_config(cfg);
                }
            }
            Ok(())
        })?,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failure_and_answer_helpers_format_ok_and_error_outcomes() {
        let lua = mlua::Lua::new();
        let vals = failure(&lua, "boom");
        assert!(vals[0].is_nil());
        assert_eq!(vals[1].as_string().unwrap().to_str().unwrap(), "boom");

        let ok_tbl = lua.create_table().unwrap();
        ok_tbl.set("ok", true).unwrap();
        let ok_outcome = answer(&lua, &ok_tbl).unwrap();
        assert_eq!(ok_outcome.values, vec![Value::Boolean(true)]);
        assert!(ok_outcome.notices.is_empty() && ok_outcome.reload.is_empty() && ok_outcome.committed);

        let err_tbl = lua.create_table().unwrap();
        err_tbl.set("ok", false).unwrap();
        let err_outcome = answer(&lua, &err_tbl).unwrap();
        assert!(err_outcome.values[0].is_nil());
        assert_eq!(err_outcome.values[1].as_string().unwrap().to_str().unwrap(), "config write failed");
        assert!(!err_outcome.committed);

        let with_reload = lua.create_table().unwrap();
        with_reload.set("ok", true).unwrap();
        let notice = lua.create_table().unwrap();
        notice.set("message", "n1").unwrap();
        with_reload.set("notices", lua.create_sequence_from([notice]).unwrap()).unwrap();
        with_reload.set("reload", lua.create_sequence_from(["statusline"]).unwrap()).unwrap();
        with_reload.set("reconcile", lua.create_sequence_from(["coldplug"]).unwrap()).unwrap();
        with_reload.set("touched", lua.create_sequence_from(["statusline"]).unwrap()).unwrap();
        let reload_outcome = answer(&lua, &with_reload).unwrap();
        assert_eq!(reload_outcome.notices.len(), 1);
        assert_eq!(reload_outcome.reload, vec!["statusline"]);
        assert_eq!(reload_outcome.reconcile, vec!["coldplug"]);
        assert_eq!(reload_outcome.touched, vec!["statusline"]);

        let rel_fail = reload_failure(&lua, "plugin statusline reload failed: boom", &["statusline".into()], None);
        assert!(rel_fail[0].is_nil());
        assert_eq!(rel_fail[1].as_string().unwrap().to_str().unwrap(), "plugin statusline reload failed: boom");
        let info = rel_fail[2].as_table().unwrap();
        assert_eq!(info.get::<String>("kind").unwrap(), "reload_failed");
        assert!(info.get::<bool>("committed").unwrap());
        assert_eq!(info.get::<Vec<String>>("plugins").unwrap(), vec!["statusline"]);

        let prev = lua.create_table().unwrap();
        prev.set("applied", lua.create_sequence_from(["plugins.statusline.a"]).unwrap()).unwrap();
        prev.set("not_applied", lua.create_sequence_from(["plugins.other.b"]).unwrap()).unwrap();
        let rel_fail_partial = reload_failure(&lua, "partial; boom", &["statusline".into()], Some(&prev));
        let partial_info = rel_fail_partial[2].as_table().unwrap();
        assert_eq!(partial_info.get::<Vec<String>>("applied").unwrap(), vec!["plugins.statusline.a"]);
        assert_eq!(partial_info.get::<Vec<String>>("not_applied").unwrap(), vec!["plugins.other.b"]);
    }

    #[test]
    fn sanitize_config_error_fails_closed_when_collector_is_unavailable() {
        let lua = mlua::Lua::new();
        let kernel = mare_kernel::Kernel::new(mlua::Lua::new(), serde_json::json!({})).unwrap();
        // `lua` has no `mare.config_is_sensitive`: must NOT return raw free text!
        let leaked = "raw plugin failure quoting topsecret-sentinel";
        let out = sanitize_config_error(&lua, &kernel, Some("coldplug"), None, leaked);
        assert!(!out.contains("topsecret-sentinel"), "fail-closed summary must omit raw free text: {out}");
        assert_eq!(out, "plugin coldplug reload failed (error details omitted)");

        let precommit_out = sanitize_config_error(&lua, &kernel, None, None, leaked);
        assert!(!precommit_out.contains("topsecret-sentinel"), "{precommit_out}");
        assert_eq!(precommit_out, "configuration error (error details omitted)");
    }

    #[test]
    fn pending_reloads_tracks_unresolved_plugins_and_clears_on_success() {
        let mut pending = PendingReloads::default();

        // 1. Non-live change marks plugin pending.
        let r1 = pending.record_commit(&["coldplug".into()], &[], &["coldplug".into()]);
        assert_eq!(r1, vec!["coldplug"]);
        assert!(pending.snapshot_pending().contains("coldplug"));

        // 2. Failure keeps it pending; touching it on a later commit schedules retry.
        pending.mark_failed("coldplug");
        assert!(pending.snapshot_pending().contains("coldplug"));
        let r2 = pending.record_commit(&[], &[], &["coldplug".into()]);
        assert_eq!(r2, vec!["coldplug"]);

        // 3. Success clears pending state; subsequent no-op touch does not reschedule.
        pending.mark_succeeded("coldplug");
        assert!(!pending.snapshot_pending().contains("coldplug"));
        let r3 = pending.record_commit(&[], &[], &["coldplug".into()]);
        assert!(r3.is_empty());
    }

    #[tokio::test]
    async fn sanitize_with_snapshots_protects_pre_reload_secret_after_overwrite() {
        tokio::task::LocalSet::new()
            .run_until(async {
                struct TempDir(std::path::PathBuf);
                impl Drop for TempDir {
                    fn drop(&mut self) {
                        let _ = std::fs::remove_dir_all(&self.0);
                    }
                }
                let dir = TempDir(std::env::temp_dir().join(format!("mare-txn-snap-test-{}", std::process::id())));
                let _ = std::fs::remove_dir_all(&dir.0);
                let cfg_dir = dir.0.join("config");
                std::fs::create_dir_all(cfg_dir.join("plugins")).unwrap();
                std::fs::write(
                    cfg_dir.join("plugins/coldplug.lua"),
                    r#"return {
                        name = "coldplug",
                        config_schema = {
                            opaque_handle = { type = "string", sensitive = true, desc = "opaque" },
                        },
                        apply = function() end,
                    }"#,
                )
                .unwrap();
                std::fs::write(
                    cfg_dir.join("init.lua"),
                    "mare.setup { model = 'faux/echo', plugins = { coldplug = { opaque_handle = 'pre-reload-secret-99' } } }\n",
                )
                .unwrap();
                let prev_home = std::env::var_os("MARE_HOME");
                unsafe { std::env::set_var("MARE_HOME", &dir.0) };

                let host = crate::Host::new(crate::HostOptions {
                    cwd: dir.0.clone(),
                    mode: mare_plugin::Mode::Print,
                    config: serde_json::json!({}),
                    load_init: true,
                    project_trusted: false,
                    args: serde_json::json!({ "no_session": true }),
                    no_user_plugins: false,
                })
                .await
                .unwrap();

                let lua = host.lua().clone();
                let pre_snap = collect_sensitive_snapshot(&lua, &host.kernel, None);
                // Overwrite live config with a different value (simulating concurrent write during async reload).
                let mut next_cfg = host.kernel.config();
                next_cfg["plugins"]["coldplug"]["opaque_handle"] = serde_json::json!("post-reload-new-safe-val");
                host.kernel.set_config(next_cfg);
                let post_snap = collect_sensitive_snapshot(&lua, &host.kernel, None);

                let sanitized = sanitize_with_snapshots(
                    &lua,
                    Some("coldplug"),
                    None,
                    &[&pre_snap, &post_snap],
                    "coldplug rejected pre-reload-secret-99",
                );
                assert!(
                    !sanitized.contains("pre-reload-secret-99"),
                    "pre-reload secret overwritten during await must still be redacted: {sanitized}"
                );
                assert!(sanitized.contains("[REDACTED]"), "{sanitized}");

                // Short pre-reload secret overwritten to a long value must still trigger safe summary.
                let mut short_cfg = host.kernel.config();
                short_cfg["plugins"]["coldplug"]["opaque_handle"] = serde_json::json!("x9");
                host.kernel.set_config(short_cfg);
                let pre_short = collect_sensitive_snapshot(&lua, &host.kernel, None);
                let mut long_cfg = host.kernel.config();
                long_cfg["plugins"]["coldplug"]["opaque_handle"] = serde_json::json!("replaced-long-value");
                host.kernel.set_config(long_cfg);
                let post_long = collect_sensitive_snapshot(&lua, &host.kernel, None);
                let short_sanitized =
                    sanitize_with_snapshots(&lua, Some("coldplug"), None, &[&pre_short, &post_long], "raw leak x9");
                assert!(!short_sanitized.contains("x9"), "{short_sanitized}");
                assert!(short_sanitized.contains("sensitive configuration is set"), "{short_sanitized}");

                host.shutdown().await;
                match prev_home {
                    Some(v) => unsafe { std::env::set_var("MARE_HOME", v) },
                    None => unsafe { std::env::remove_var("MARE_HOME") },
                }
            })
            .await;
    }

    #[tokio::test]
    async fn sanitize_config_error_scopes_non_string_sensitive_paths_on_precommit() {
        tokio::task::LocalSet::new()
            .run_until(async {
                struct TempDir(std::path::PathBuf);
                impl Drop for TempDir {
                    fn drop(&mut self) {
                        let _ = std::fs::remove_dir_all(&self.0);
                    }
                }
                let dir =
                    TempDir(std::env::temp_dir().join(format!("mare-txn-precommit-scope-{}", std::process::id())));
                let _ = std::fs::remove_dir_all(&dir.0);
                let cfg_dir = dir.0.join("config");
                std::fs::create_dir_all(cfg_dir.join("plugins")).unwrap();
                std::fs::write(
                    cfg_dir.join("plugins/veto.lua"),
                    r#"return {
                        name = "veto",
                        config_schema = { mode = { type = "string", default = "ok" } },
                        apply = function() end,
                    }"#,
                )
                .unwrap();
                std::fs::write(
                    cfg_dir.join("init.lua"),
                    r#"
local shared_tbl = { pin = 73, flag = false }
mare.setup {
    model = 'faux/echo',
    providers = { custom = { secret = 42, tag = 'sk' } },
    plugins = {
        plugins = { watch_ms = 0 },
        other_non_sens = shared_tbl,
        secret_alias = { cred = shared_tbl },
    },
}
mare.config_sensitive('plugins.plugins.watch_ms')
mare.config_sensitive('providers.custom.secret')
mare.config_sensitive('providers.custom.tag')
mare.config_sensitive('plugins.secret_alias.cred')
"#,
                )
                .unwrap();
                let prev_home = std::env::var_os("MARE_HOME");
                unsafe { std::env::set_var("MARE_HOME", &dir.0) };

                let host = crate::Host::new(crate::HostOptions {
                    cwd: dir.0.clone(),
                    mode: mare_plugin::Mode::Print,
                    config: serde_json::json!({}),
                    load_init: true,
                    project_trusted: false,
                    args: serde_json::json!({ "no_session": true }),
                    no_user_plugins: false,
                })
                .await
                .unwrap();
                let lua = host.lua().clone();
                let safe_summary = "configuration error (details omitted: sensitive configuration is set)";

                // 1. Pre-commit candidate touching an unrelated plugin (`veto`) must NOT be masked by
                //    unrelated non-string/short sensitive values when the message does not leak them.
                let job_cand = mare_shared::lua::json_to_lua(
                    &lua,
                    &serde_json::json!({
                        "ops": [{ "path": "plugins.veto.mode", "kind": "set", "patch": "no" }]
                    }),
                )
                .unwrap();
                assert_eq!(
                    sanitize_config_error(
                        &lua,
                        &host.kernel,
                        None,
                        Some(SensitiveCandidate::Job(&job_cand)),
                        "veto refuses"
                    ),
                    "veto refuses"
                );

                // Nested object candidate (`SensitiveCandidate::Options`) + `Value::NULL` clearing op.
                let nested_cand = mare_shared::lua::json_to_lua(
                    &lua,
                    &serde_json::json!({ "plugins": { "veto": { "mode": "no" } } }),
                )
                .unwrap();
                assert_eq!(
                    sanitize_config_error(
                        &lua,
                        &host.kernel,
                        None,
                        Some(SensitiveCandidate::Options(&nested_cand)),
                        "veto refuses",
                    ),
                    "veto refuses"
                );
                let null_job = mare_shared::lua::json_to_lua_with_null(
                    &lua,
                    &serde_json::json!({
                        "ops": [{ "path": "plugins.veto.mode", "kind": "clear", "patch": null }]
                    }),
                )
                .unwrap();
                assert_eq!(
                    sanitize_config_error(
                        &lua,
                        &host.kernel,
                        None,
                        Some(SensitiveCandidate::Job(&null_job)),
                        "veto refuses",
                    ),
                    "veto refuses"
                );

                // 2. Cross-plugin / provider / aliased-table literal leaks MUST trigger safe summary even
                //    when the candidate only touches `plugins.veto.mode`:
                //    - non-string (`0`, `42`, `false`) via token boundary
                //    - `<4`-byte string (`"sk"`) via substring match
                //    - aliased table (`shared_tbl`) still walked under `plugins.secret_alias.cred` (`73`, `false`)
                for leaking in [
                    "watch_ms=0 rejected",
                    "custom provider pin 42 failed",
                    "token sk rejected",
                    "alias secret pin=73",
                    "alias flag is false",
                ] {
                    assert_eq!(
                        sanitize_config_error(
                            &lua,
                            &host.kernel,
                            None,
                            Some(SensitiveCandidate::Job(&job_cand)),
                            leaking
                        ),
                        safe_summary,
                        "expected safe summary for out-of-scope leak `{leaking}`"
                    );
                }
                // Boundary check: unrelated identifier/number substrings (`timeout=10`, `false_positive`)
                // must NOT false-trigger numeric/boolean token matching.
                assert_eq!(
                    sanitize_config_error(
                        &lua,
                        &host.kernel,
                        None,
                        Some(SensitiveCandidate::Job(&job_cand)),
                        "timeout=10 and false_positive",
                    ),
                    "timeout=10 and false_positive"
                );

                // 3. Two-segment `plugins.<mgr>` (`plugins.timeout`) must set `touches_non_plugin = true`,
                //    so core/provider unsafe paths (`providers.custom.secret`) trigger safe summary.
                let mgr_cand = mare_shared::lua::json_to_lua(
                    &lua,
                    &serde_json::json!({ "plugins.timeout": 9, "plugins.veto.mode": "no" }),
                )
                .unwrap();
                assert_eq!(
                    sanitize_config_error(
                        &lua,
                        &host.kernel,
                        None,
                        Some(SensitiveCandidate::Options(&mgr_cand)),
                        "veto refuses",
                    ),
                    safe_summary
                );

                // 4. `SensitiveCandidate::Options` must NOT sniff `candidate.ops` and drop sibling keys.
                let ops_named_opt = mare_shared::lua::json_to_lua(
                    &lua,
                    &serde_json::json!({
                        "ops": [{ "path": "plugins.veto.mode" }],
                        "plugins.plugins.watch_ms": 1,
                    }),
                )
                .unwrap();
                assert_eq!(
                    sanitize_config_error(
                        &lua,
                        &host.kernel,
                        None,
                        Some(SensitiveCandidate::Options(&ops_named_opt)),
                        "touched sibling plugins plugin without leaking literal",
                    ),
                    safe_summary
                );

                // 5. Same-plugin job candidate or `None` candidate fails closed regardless of literal in msg.
                let same_plugin_cand = mare_shared::lua::json_to_lua(
                    &lua,
                    &serde_json::json!({
                        "ops": [{ "path": "plugins.plugins.watch_ms", "kind": "set", "patch": 1 }]
                    }),
                )
                .unwrap();
                assert_eq!(
                    sanitize_config_error(
                        &lua,
                        &host.kernel,
                        None,
                        Some(SensitiveCandidate::Job(&same_plugin_cand)),
                        "generic error",
                    ),
                    safe_summary
                );
                assert_eq!(sanitize_config_error(&lua, &host.kernel, None, None, "generic error"), safe_summary);

                host.shutdown().await;
                match prev_home {
                    Some(v) => unsafe { std::env::set_var("MARE_HOME", v) },
                    None => unsafe { std::env::remove_var("MARE_HOME") },
                }
            })
            .await;
    }

    #[tokio::test]
    async fn collect_sensitive_snapshot_handles_shared_lua_table_aliases_cycles_and_depth_limit() {
        tokio::task::LocalSet::new()
            .run_until(async {
                struct TempDir(std::path::PathBuf);
                impl Drop for TempDir {
                    fn drop(&mut self) {
                        let _ = std::fs::remove_dir_all(&self.0);
                    }
                }
                let dir = TempDir(std::env::temp_dir().join(format!("mare-txn-alias-cycle-{}", std::process::id())));
                let _ = std::fs::remove_dir_all(&dir.0);
                std::fs::create_dir_all(dir.0.join("config")).unwrap();
                let prev_home = std::env::var_os("MARE_HOME");
                unsafe { std::env::set_var("MARE_HOME", &dir.0) };

                let host = crate::Host::new(crate::HostOptions {
                    cwd: dir.0.clone(),
                    mode: mare_plugin::Mode::Print,
                    config: serde_json::json!({ "model": "faux/echo" }),
                    load_init: false,
                    project_trusted: false,
                    args: serde_json::json!({ "no_session": true }),
                    no_user_plugins: false,
                })
                .await
                .unwrap();

                // Reset Kernel JSON snapshot so only Lua table pointers (`mare.config` / `mare.options`)
                // back the sensitive inventory in this test.
                host.kernel.set_config(serde_json::json!({}));
                let lua = host.lua().clone();

                // 1. True Lua pointer alias (`rawequal` == true): `mare.config.non_sens_alias` is visited
                //    in non-sensitive `walk()` BEFORE `mare.options.sens_alias_opt` in `walk_schema()`.
                let same_ptr: bool = lua
                    .load(
                        r#"
                        local shared = { pin = 73, tok = "aliased-long-secret-99" }
                        mare.config.non_sens_alias = shared
                        mare.options.sens_alias_opt = { type = "table", sensitive = true, default = shared }
                        return rawequal(mare.config.non_sens_alias, mare.options.sens_alias_opt.default)
                    "#,
                    )
                    .eval()
                    .unwrap();
                assert!(same_ptr, "expected true shared Lua table pointer identity");

                let snap = collect_sensitive_snapshot(&lua, &host.kernel, None);
                let job_cand = mare_shared::lua::json_to_lua(
                    &lua,
                    &serde_json::json!({
                        "ops": [{ "path": "plugins.veto.mode", "kind": "set", "patch": "no" }]
                    }),
                )
                .unwrap();
                let scrubbed = sanitize_with_snapshots(
                    &lua,
                    None,
                    Some(SensitiveCandidate::Job(&job_cand)),
                    &[&snap],
                    "leaked aliased-long-secret-99",
                );
                assert!(!scrubbed.contains("aliased-long-secret-99"), "{scrubbed}");
                assert!(scrubbed.contains("[REDACTED]"), "{scrubbed}");

                let pin_leaked = sanitize_with_snapshots(
                    &lua,
                    None,
                    Some(SensitiveCandidate::Job(&job_cand)),
                    &[&snap],
                    "leaked pin=73",
                );
                assert_eq!(pin_leaked, "configuration error (details omitted: sensitive configuration is set)");

                // 2. Cyclic Lua table under sensitive path terminates cleanly and captures non-string leaf.
                lua.load(
                    r#"
                    local cyc = { code = 88 }
                    cyc.self = cyc
                    mare.options.sens_alias_opt = nil
                    mare.config.non_sens_alias = nil
                    mare.config.plugins = { cyc_plug = cyc }
                    mare.config_sensitive("plugins.cyc_plug")
                "#,
                )
                .exec()
                .unwrap();
                let cyc_snap = collect_sensitive_snapshot(&lua, &host.kernel, None);
                let cyc_msg = sanitize_with_snapshots(
                    &lua,
                    None,
                    Some(SensitiveCandidate::Job(&job_cand)),
                    &[&cyc_snap],
                    "got code 88",
                );
                assert_eq!(cyc_msg, "configuration error (details omitted: sensitive configuration is set)");

                // 3. Rust `walk_candidate_table()` depth > 64 fails closed when an unsafe leaf exists.
                let deep_cand: mlua::Value = lua
                    .load(
                        r#"
                        local t = { leaf = 1 }
                        for i = 1, 66 do t = { ["k" .. i] = t } end
                        return { plugins = { veto = t } }
                    "#,
                    )
                    .eval()
                    .unwrap();
                assert_eq!(
                    sanitize_with_snapshots(
                        &lua,
                        None,
                        Some(SensitiveCandidate::Options(&deep_cand)),
                        &[&cyc_snap],
                        "veto refuses",
                    ),
                    "configuration error (details omitted: sensitive configuration is set)"
                );

                // 4. Lua traversal depth > 64 records an empty-literal unsafe leaf and fails closed up front
                //    even when the candidate is clean and unrelated.
                lua.load(
                    r#"
                    local d = { v = 1 }
                    for i = 1, 66 do d = { ["n" .. i] = d } end
                    mare.config.plugins = { deep_plug = d }
                "#,
                )
                .exec()
                .unwrap();
                let deep_lua_snap = collect_sensitive_snapshot(&lua, &host.kernel, None);
                assert_eq!(
                    sanitize_with_snapshots(
                        &lua,
                        None,
                        Some(SensitiveCandidate::Job(&job_cand)),
                        &[&deep_lua_snap],
                        "veto refuses",
                    ),
                    "configuration error (details omitted: sensitive configuration is set)"
                );

                host.shutdown().await;
                match prev_home {
                    Some(v) => unsafe { std::env::set_var("MARE_HOME", v) },
                    None => unsafe { std::env::remove_var("MARE_HOME") },
                }
            })
            .await;
    }
}
