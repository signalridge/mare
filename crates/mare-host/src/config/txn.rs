//! The runtime config writer.
//!
//! Every runtime write (`mare.plugin`, `mare.config_clear`, RPC `options.set`) is a job submitted
//! to one host-owned queue and answered on a one-shot channel. A worker task runs the jobs one at a
//! time (`mare._config_run`, Lua: stage → owner apply → publish → settle | abort); a notifier task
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
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ReloadItem {
    name: String,
    pub(crate) committed_rev: u64,
    pub(crate) attempt: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum AttemptStatus {
    Pending,
    Running,
    Failed(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PendingPluginReload {
    committed_rev: u64,
    latest_attempt: u64,
    status: AttemptStatus,
}

enum ExecutionPlan {
    Run,
    Wait(Rc<tokio::sync::Notify>),
    Succeeded,
    Failed(String),
}

#[derive(Default)]
pub(crate) struct PendingReloads {
    next_rev: u64,
    next_attempt: u64,
    plugins: BTreeMap<String, PendingPluginReload>,
    locks: BTreeMap<String, Rc<tokio::sync::Mutex<()>>>,
    waiters: BTreeMap<String, Rc<tokio::sync::Notify>>,
}

impl PendingReloads {
    /// Per-plugin non-blocking lock used with `try_lock` so reentrant writes cannot deadlock.
    fn plugin_lock(&mut self, plugin: &str) -> Rc<tokio::sync::Mutex<()>> {
        self.locks.entry(plugin.to_string()).or_insert_with(|| Rc::new(tokio::sync::Mutex::new(()))).clone()
    }

    fn waiter(&mut self, plugin: &str) -> Rc<tokio::sync::Notify> {
        self.waiters.entry(plugin.to_string()).or_insert_with(|| Rc::new(tokio::sync::Notify::new())).clone()
    }

    fn notify(&self, plugin: &str) {
        if let Some(waiter) = self.waiters.get(plugin) {
            waiter.notify_waiters();
        }
    }

    /// Snapshot current `{ plugin -> committed_rev }` entries for external reload coordination.
    pub(crate) fn snapshot_revs(&self) -> BTreeMap<String, u64> {
        self.plugins.iter().map(|(k, v)| (k.clone(), v.committed_rev)).collect()
    }

    /// Record committed non-live plugin changes (`reload`, advancing `committed_rev`), live-drift
    /// reconciliation for non-live owners (`reconcile`, preserving existing `committed_rev`), and
    /// retries for any touched plugin with an unresolved pending reload.
    pub(crate) fn record_commit(
        &mut self,
        reload: &[String],
        reconcile: &[String],
        touched: &[String],
    ) -> Vec<ReloadItem> {
        let mut items = Vec::new();
        let mut scheduled = BTreeSet::new();
        for name in reload {
            if !scheduled.insert(name.clone()) {
                continue;
            }
            self.next_rev += 1;
            let committed_rev = self.next_rev;
            self.next_attempt += 1;
            let attempt = self.next_attempt;
            self.plugins.insert(
                name.clone(),
                PendingPluginReload { committed_rev, latest_attempt: attempt, status: AttemptStatus::Pending },
            );
            items.push(ReloadItem { name: name.clone(), committed_rev, attempt });
        }
        for name in reconcile {
            if !scheduled.insert(name.clone()) {
                continue;
            }
            self.next_attempt += 1;
            let attempt = self.next_attempt;
            if let Some(entry) = self.plugins.get_mut(name) {
                entry.latest_attempt = attempt;
                entry.status = AttemptStatus::Pending;
                items.push(ReloadItem { name: name.clone(), committed_rev: entry.committed_rev, attempt });
            } else {
                self.next_rev += 1;
                let committed_rev = self.next_rev;
                self.plugins.insert(
                    name.clone(),
                    PendingPluginReload { committed_rev, latest_attempt: attempt, status: AttemptStatus::Pending },
                );
                items.push(ReloadItem { name: name.clone(), committed_rev, attempt });
            }
        }
        for name in touched {
            if scheduled.contains(name) {
                continue;
            }
            if let Some(entry) = self.plugins.get_mut(name) {
                scheduled.insert(name.clone());
                self.next_attempt += 1;
                let attempt = self.next_attempt;
                entry.latest_attempt = attempt;
                entry.status = AttemptStatus::Pending;
                items.push(ReloadItem { name: name.clone(), committed_rev: entry.committed_rev, attempt });
            }
        }
        items
    }

    /// Decide whether `(committed_rev, attempt)` should execute reload now, wait on a pending/running
    /// successor, or answer immediately with the successor's settled outcome.
    fn plan_execution(&mut self, plugin: &str, committed_rev: u64, attempt: u64) -> ExecutionPlan {
        let Some((entry_rev, entry_attempt, status)) =
            self.plugins.get(plugin).map(|e| (e.committed_rev, e.latest_attempt, e.status.clone()))
        else {
            return ExecutionPlan::Succeeded;
        };
        if entry_rev == committed_rev && attempt >= entry_attempt {
            return ExecutionPlan::Run;
        }
        match status {
            AttemptStatus::Failed(err) => ExecutionPlan::Failed(err),
            AttemptStatus::Pending | AttemptStatus::Running => ExecutionPlan::Wait(self.waiter(plugin)),
        }
    }

    fn mark_running(&mut self, plugin: &str, committed_rev: u64, attempt: u64) {
        if let Some(entry) = self.plugins.get_mut(plugin)
            && entry.committed_rev == committed_rev
            && attempt >= entry.latest_attempt
        {
            entry.status = AttemptStatus::Running;
        }
    }

    /// Clear a pending reload only if no newer committed revision has superseded `committed_rev`.
    pub(crate) fn mark_succeeded(&mut self, plugin: &str, committed_rev: u64) {
        if self.plugins.get(plugin).is_some_and(|entry| entry.committed_rev == committed_rev) {
            self.plugins.remove(plugin);
            self.notify(plugin);
        }
    }

    /// Record a reload failure only if it belongs to the latest revision and attempt for `plugin`.
    pub(crate) fn mark_failed(&mut self, plugin: &str, committed_rev: u64, attempt: u64, err: &str) {
        if let Some(entry) = self.plugins.get_mut(plugin)
            && entry.committed_rev == committed_rev
            && attempt >= entry.latest_attempt
        {
            entry.status = AttemptStatus::Failed(err.to_owned());
            self.notify(plugin);
        }
    }

    /// If a notifier batch is dropped or panics while still owning `(committed_rev, attempt)`,
    /// settle any uncompleted `Pending`/`Running` attempt to `Failed` and wake waiting stale tasks.
    fn mark_incomplete_failed(&mut self, plugin: &str, committed_rev: u64, attempt: u64, err: &str) {
        if let Some(entry) = self.plugins.get_mut(plugin)
            && entry.committed_rev == committed_rev
            && entry.latest_attempt == attempt
            && matches!(entry.status, AttemptStatus::Pending | AttemptStatus::Running)
        {
            entry.status = AttemptStatus::Failed(err.to_owned());
            self.notify(plugin);
        }
    }
}

/// Ownership guard created immediately at `record_commit()` so dropping/panicking at any point
/// (queue drop, `option/changed` yield, mid-batch panic, or reload cancellation) settles every
/// remaining `Pending`/`Running` attempt in the batch and wakes waiting tasks.
struct PendingBatchGuard {
    pending: Rc<RefCell<PendingReloads>>,
    items: Vec<ReloadItem>,
}

impl PendingBatchGuard {
    fn new(pending: Rc<RefCell<PendingReloads>>, items: Vec<ReloadItem>) -> Self {
        Self { pending, items }
    }
}

impl Drop for PendingBatchGuard {
    fn drop(&mut self) {
        let mut pending = self.pending.borrow_mut();
        for item in &self.items {
            pending.mark_incomplete_failed(
                &item.name,
                item.committed_rev,
                item.attempt,
                "plugin reload aborted before completion",
            );
        }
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

/// Fail-closed sanitization across pattern-matched credentials, `wire_projection`, and ALL
/// `sensitive = true` values (materialized config, schema defaults, and uncommitted candidates).
pub(crate) fn sanitize_config_error(
    lua: &mlua::Lua,
    k: &mare_kernel::Kernel,
    plugin: Option<&str>,
    candidate: Option<&Value>,
    msg: &str,
) -> String {
    let mut out = mare_shared::redact::redact_str(msg);
    out = mare_shared::wire_projection::project_str(lua, &out);
    let Ok(kcfg_lua) = mare_shared::lua::json_to_lua(lua, &k.config()) else {
        return fail_closed_summary(plugin);
    };
    let Ok(plugin_schemas_opt) = mare_shared::lua::core::config::plugin_schemas(lua) else {
        return fail_closed_summary(plugin);
    };
    let plugin_schemas_val = plugin_schemas_opt.map(Value::Table).unwrap_or(Value::Nil);
    let candidate_val = candidate.cloned().unwrap_or(Value::Nil);

    let collect_fn: mlua::Result<mlua::Function> = lua
        .load(
            r#"
            local kcfg, plugin_schemas, candidate, plugin_name = ...
            local is_sens = mare and mare.config_is_sensitive
            local config_redact = mare and mare.config_redact
            if type(is_sens) ~= "function" or type(config_redact) ~= "function" then
                error("mare config redactor unavailable")
            end
            local secrets, seen = {}, {}
            local unsafe_any = false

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

            local function record(_path, val)
                if val == nil or (mare and val == mare.null) then return end
                if type(val) == "string" then
                    if #val >= 4 then
                        secrets[#secrets + 1] = val
                    elseif val ~= "" then
                        unsafe_any = true
                    end
                else
                    unsafe_any = true
                end
            end

            local function walk_leaf(path, val)
                if type(val) == "table" then
                    if seen[val] then return end
                    seen[val] = true
                    for lk, lv in pairs(val) do
                        walk_leaf(path .. "." .. tostring(lk), lv)
                    end
                    return
                end
                record(path, val)
            end

            local function walk(prefix, tbl, force_sens)
                if type(tbl) ~= "table" or seen[tbl] then return end
                seen[tbl] = true
                for key, val in pairs(tbl) do
                    local path = prefix ~= "" and (prefix .. "." .. tostring(key)) or tostring(key)
                    if type(val) == "table" then
                        if table_is_sensitive(path, force_sens) then
                            walk_leaf(path, val)
                        else
                            walk(path, val, false)
                        end
                    elseif leaf_is_sensitive(path, val, force_sens) then
                        record(path, val)
                    end
                end
            end

            local function walk_schema(prefix, entry, parent_sens)
                if type(entry) ~= "table" then return end
                local sens = parent_sens or (entry.sensitive == true)
                if entry.default ~= nil then
                    if type(entry.default) == "table" then
                        if table_is_sensitive(prefix, sens) then
                            walk_leaf(prefix, entry.default)
                        else
                            walk(prefix, entry.default, false)
                        end
                    elseif leaf_is_sensitive(prefix, entry.default, sens) then
                        record(prefix, entry.default)
                    end
                end
                if type(entry.fields) == "table" then
                    for fk, fv in pairs(entry.fields) do
                        walk_schema(prefix .. "." .. tostring(fk), fv, sens)
                    end
                end
                if type(entry.variants) == "table" then
                    for _, vv in ipairs(entry.variants) do
                        walk_schema(prefix, vv, sens)
                    end
                end
            end

            if type(candidate) == "table" then
                if type(candidate.ops) == "table" then
                    for _, op in ipairs(candidate.ops) do
                        if type(op) == "table" and type(op.path) == "string" then
                            if op.patch ~= nil then
                                if type(op.patch) == "table" then
                                    if table_is_sensitive(op.path, false) then
                                        walk_leaf(op.path, op.patch)
                                    else
                                        walk(op.path, op.patch, false)
                                    end
                                elseif leaf_is_sensitive(op.path, op.patch, false) then
                                    record(op.path, op.patch)
                                end
                            end
                        end
                    end
                else
                    for path, val in pairs(candidate) do
                        if type(path) == "string" then
                            if val ~= nil then
                                if type(val) == "table" then
                                    if table_is_sensitive(path, false) then
                                        walk_leaf(path, val)
                                    else
                                        walk(path, val, false)
                                    end
                                elseif leaf_is_sensitive(path, val, false) then
                                    record(path, val)
                                end
                            end
                        end
                    end
                end
            end

            if type(kcfg) == "table" then walk("", kcfg, false) end
            if type(mare.config) == "table" then walk("", mare.config, false) end
            if type(plugin_schemas) == "table" then
                for pname, schema in pairs(plugin_schemas) do
                    if type(schema) == "table" then
                        for key, entry in pairs(schema) do
                            walk_schema("plugins." .. tostring(pname) .. "." .. tostring(key), entry, false)
                        end
                    end
                end
            end
            if type(mare.options) == "table" then
                for opt_name, def in pairs(mare.options) do
                    walk_schema(tostring(opt_name), def, false)
                end
            end

            return secrets, unsafe_any
            "#,
        )
        .set_name("@core/txn_collect_sensitive")
        .into_function();

    let Ok(func) = collect_fn else {
        return fail_closed_summary(plugin);
    };
    let Ok((mut secrets, unsafe_any)) = func.call::<(Vec<String>, bool)>((kcfg_lua, plugin_schemas_val, candidate_val))
    else {
        return fail_closed_summary(plugin);
    };

    if unsafe_any {
        return safe_sensitive_summary(plugin);
    }

    secrets.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    secrets.dedup();
    for secret in secrets {
        if secret.len() >= 4 && out.contains(&secret) {
            out = out.replace(&secret, "[REDACTED]");
        }
    }
    out
}

/// Announcements of one finished write (or of a direct core option write), then its answer.
struct Notice {
    notices: Vec<Table>,
    reload: Vec<ReloadItem>,
    guard: Option<PendingBatchGuard>,
    reply: Option<(Reply, Vec<Value>)>,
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
        let _ = self.0.send(Notice { notices: vec![notice], reload: vec![], guard: None, reply: None });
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
    let _batch_guard = n.guard;
    for t in n.notices {
        k.emit("option/changed", MultiValue::from_vec(vec![Value::Table(t)])).await;
    }
    let mut failed_plugins: Vec<String> = Vec::new();
    let mut failed_messages: Vec<String> = Vec::new();
    for item in &n.reload {
        let name = &item.name;
        loop {
            let plan = pending.borrow_mut().plan_execution(name, item.committed_rev, item.attempt);
            match plan {
                ExecutionPlan::Succeeded => break,
                ExecutionPlan::Failed(prev_err) => {
                    failed_plugins.push(name.clone());
                    let msg = if prev_err.starts_with(&format!("plugin {name} reload failed")) {
                        prev_err
                    } else {
                        format!("plugin {name} reload failed: {prev_err}")
                    };
                    failed_messages.push(msg);
                    break;
                }
                ExecutionPlan::Wait(waiter) => {
                    waiter.notified().await;
                }
                ExecutionPlan::Run => {
                    let lock = pending.borrow_mut().plugin_lock(name);
                    let Ok(_guard) = lock.try_lock() else {
                        let busy_err = "reload already in progress; retry afterwards";
                        pending.borrow_mut().mark_failed(name, item.committed_rev, item.attempt, busy_err);
                        failed_plugins.push(name.clone());
                        failed_messages.push(format!("plugin {name} reload failed: {busy_err}"));
                        break;
                    };
                    pending.borrow_mut().mark_running(name, item.committed_rev, item.attempt);
                    let definitions = k.def_names();
                    let cfg = k.config();
                    let enabled = cfg
                        .get(mare_shared::PLUGINS_KEY)
                        .and_then(|p| p.get(name))
                        .and_then(|p| p.get("enabled"))
                        .and_then(|v| v.as_bool())
                        != Some(false);
                    if k.plugin_active(name) || (enabled && definitions.iter().any(|d| d == name)) {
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
                                    None
                                }
                            }
                            Err(e) => Some(e.to_string()),
                        };
                        if let Some(err) = err {
                            let redacted = sanitize_config_error(&lua, &k, Some(name), None, &err);
                            pending.borrow_mut().mark_failed(name, item.committed_rev, item.attempt, &redacted);
                            failed_plugins.push(name.clone());
                            let msg = if redacted.starts_with(&format!("plugin {name} reload failed")) {
                                redacted.clone()
                            } else {
                                format!("plugin {name} reload failed: {redacted}")
                            };
                            failed_messages.push(msg);
                            if n.reply.is_none() {
                                k.add_problem(format!(
                                    "plugin {name} reload after a runtime option write failed: {redacted}"
                                ));
                            }
                        } else {
                            pending.borrow_mut().mark_succeeded(name, item.committed_rev);
                        }
                    } else {
                        pending.borrow_mut().mark_succeeded(name, item.committed_rev);
                    }
                    break;
                }
            }
        }
    }
    if let Some((reply, values)) = n.reply {
        if !failed_plugins.is_empty() {
            failed_plugins.sort();
            failed_plugins.dedup();
            let mut unconfirmed: Vec<String> = Vec::new();
            let mut prefix_msg: Option<String> = None;
            if values.first().is_some_and(Value::is_nil) {
                if let Some(Value::String(s)) = values.get(1)
                    && let Ok(text) = s.to_str()
                {
                    prefix_msg = Some(sanitize_config_error(&lua, &k, None, None, &text));
                }
                if let Some(Value::Table(info)) = values.get(2)
                    && let Ok(Some(list)) = info.get::<Option<Vec<String>>>("unconfirmed")
                {
                    unconfirmed = list;
                }
            }
            let combined = match prefix_msg {
                Some(prev) => format!("{prev}; {}", failed_messages.join("; ")),
                None => failed_messages.join("; "),
            };
            let _ = reply.send(reload_failure(&lua, &combined, &failed_plugins, &unconfirmed));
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
            lua.create_async_function(move |lua, job: Value| {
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
                    let _ = jobs_tx.send(Job { job, reply: tx });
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
    tokio::task::spawn_local(async move {
        let mut next = 0u64;
        while let Some(Job { job, reply }) = rx.recv().await {
            if reply.is_closed() {
                continue; // the caller was cancelled before its write started
            }
            let Some(h) = host.upgrade() else { break };
            let lua = h.lua().clone();
            let k = h.kernel.clone();
            drop(h);
            next += 1;
            running.set(next);
            let job_snapshot = job.clone();
            // fetched every time: a config reload reinstalls the config layer
            let run = mare_shared::lua::core::config::config_run(&lua);
            let result: mlua::Result<Table> = match run {
                Ok(run) => txn_scope::scope(next, run.call_async::<Table>(job)).await,
                Err(e) => Err(e),
            };
            running.set(0);
            let mut outcome = match result {
                Ok(r) => match answer(&lua, &r) {
                    Ok(x) => x,
                    Err(e) => {
                        let safe = sanitize_config_error(&lua, &k, None, Some(&job_snapshot), &e.to_string());
                        AnswerOutcome::err(failure(&lua, &safe))
                    }
                },
                Err(e) => {
                    let safe = sanitize_config_error(&lua, &k, None, Some(&job_snapshot), &e.to_string());
                    AnswerOutcome::err(failure(&lua, &safe))
                }
            };
            if let Some(Value::String(s)) = outcome.values.get(1)
                && outcome.values.first().is_some_and(Value::is_nil)
                && let Ok(text) = s.to_str()
            {
                let safe = sanitize_config_error(&lua, &k, None, Some(&job_snapshot), &text);
                if safe != text.as_ref()
                    && let Ok(safe_str) = lua.create_string(&safe)
                {
                    outcome.values[1] = Value::String(safe_str);
                }
            }
            let reload_items = if outcome.committed {
                pending.borrow_mut().record_commit(&outcome.reload, &outcome.reconcile, &outcome.touched)
            } else {
                Vec::new()
            };
            if outcome.notices.is_empty() && reload_items.is_empty() {
                let _ = reply.send(outcome.values);
            } else {
                let guard =
                    (!reload_items.is_empty()).then(|| PendingBatchGuard::new(pending.clone(), reload_items.clone()));
                let _ = notifier.0.send(Notice {
                    notices: outcome.notices,
                    reload: reload_items,
                    guard,
                    reply: Some((reply, outcome.values)),
                });
            }
        }
    });
}

fn failure(lua: &mlua::Lua, msg: &str) -> Vec<Value> {
    vec![Value::Nil, lua.create_string(msg).map(Value::String).unwrap_or(Value::Nil)]
}

fn reload_failure(lua: &mlua::Lua, msg: &str, plugins: &[String], unconfirmed: &[String]) -> Vec<Value> {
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
            if !unconfirmed.is_empty() {
                let unconfirmed_tbl = lua.create_table()?;
                for (idx, key) in unconfirmed.iter().enumerate() {
                    unconfirmed_tbl.raw_set(idx + 1, key.as_str())?;
                }
                t.set("unconfirmed", unconfirmed_tbl)?;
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
        lua.create_async_function(move |lua, path: String| {
            let k = k.clone();
            async move { Ok(k.bail("option/current", payload(&lua, &path, Value::Nil)?).await) }
        })?,
    )?;
    // the owner applies one leaf and may refuse it (an error: a failed save)
    let k = kernel.clone();
    mare_shared::lua::core::config::set_option_apply(
        lua,
        lua.create_async_function(move |lua, (path, value, restore): (String, Value, Option<bool>)| {
            let k = k.clone();
            async move {
                let p = payload(&lua, &path, value)?;
                if let (Some(true), Some(Value::Table(t))) = (restore, p.iter().next()) {
                    t.set("restore", true)?;
                }
                k.emit_checked("option/apply", p).await
            }
        })?,
    )?;
    // can `value` go into the kernel's config copy? (checked while staging, so publishing cannot fail)
    mare_shared::lua::core::config::set_config_convertible(
        lua,
        lua.create_function(|lua, value: Value| match mare_shared::lua::config_to_json(lua, value) {
            Ok(_) => Ok((true, Value::Nil)),
            Err(e) => Ok((false, Value::String(lua.create_string(e.to_string())?))),
        })?,
    )?;
    // the running plugin's own `cfg` table, nil if not running
    let k = kernel.clone();
    mare_shared::lua::core::config::set_plugin_running(
        lua,
        lua.create_function(move |_, name: String| Ok(k.plugin_cfg(&name)))?,
    )?;
    // the value `name` runs with for option `key` when its committed value is `value` (`present`
    // false: absent): the declared default with it merged in, as at startup
    let k = kernel.clone();
    mare_shared::lua::core::config::set_plugin_effective(
        lua,
        lua.create_function(move |lua, (name, key, present, value): (String, String, bool, Value)| {
            let committed = if present { Some(mare_shared::lua::config_to_json(lua, value)?) } else { None };
            match k.plugin_option_effective(&name, &key, committed)? {
                Some(v) => mare_shared::lua::config_to_lua(lua, &v),
                None => Ok(Value::Nil),
            }
        })?,
    )?;
    // the kernel's config copy of `plugins.<name>.<key>` (absent: removed); `json` is converted in
    // the staging step, so this never fails at the publish point
    let k = kernel.clone();
    let weak_host = Arc::downgrade(host);
    mare_shared::lua::core::config::set_plugin_kernel_sync(
        lua,
        lua.create_function(move |lua, (name, key, value): (String, String, Value)| {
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

        let rel_fail = reload_failure(&lua, "plugin statusline reload failed: boom", &["statusline".into()], &[]);
        assert!(rel_fail[0].is_nil());
        assert_eq!(rel_fail[1].as_string().unwrap().to_str().unwrap(), "plugin statusline reload failed: boom");
        let info = rel_fail[2].as_table().unwrap();
        assert_eq!(info.get::<String>("kind").unwrap(), "reload_failed");
        assert!(info.get::<bool>("committed").unwrap());
        assert_eq!(info.get::<Vec<String>>("plugins").unwrap(), vec!["statusline"]);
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
    fn pending_reloads_tracks_revisions_and_blocks_stale_completions() {
        let mut pending = PendingReloads::default();

        // 1. Initial non-live change schedules rev 1 / attempt 1.
        let r1 = pending.record_commit(&["coldplug".into()], &[], &["coldplug".into()]);
        assert_eq!(r1, vec![ReloadItem { name: "coldplug".into(), committed_rev: 1, attempt: 1 }]);
        assert!(matches!(pending.plan_execution("coldplug", 1, 1), ExecutionPlan::Run));
        pending.mark_running("coldplug", 1, 1);
        pending.mark_failed("coldplug", 1, 1, "rejected");
        assert_eq!(
            pending.plugins.get("coldplug"),
            Some(&PendingPluginReload {
                committed_rev: 1,
                latest_attempt: 1,
                status: AttemptStatus::Failed("rejected".into()),
            })
        );

        // 2. Same-value retry with owner reconciliation (`reconcile`) keeps `committed_rev = 1` and bumps attempt.
        let r2 = pending.record_commit(&[], &["coldplug".into()], &["coldplug".into()]);
        assert_eq!(r2, vec![ReloadItem { name: "coldplug".into(), committed_rev: 1, attempt: 2 }]);
        assert!(
            matches!(pending.plan_execution("coldplug", 1, 1), ExecutionPlan::Wait(_)),
            "superseded attempt 1 must wait while successor attempt 2 is pending"
        );
        assert!(matches!(pending.plan_execution("coldplug", 1, 2), ExecutionPlan::Run));

        // Stale attempt 1 failure cannot overwrite attempt 2 once attempt 2 fails or succeeds.
        pending.mark_running("coldplug", 1, 2);
        pending.mark_failed("coldplug", 1, 2, "still rejected");
        pending.mark_failed("coldplug", 1, 1, "stale err");
        assert_eq!(pending.plugins["coldplug"].status, AttemptStatus::Failed("still rejected".into()));
        assert!(
            matches!(pending.plan_execution("coldplug", 1, 1), ExecutionPlan::Failed(ref m) if m == "still rejected")
        );

        // 3. A newer committed change advances `committed_rev` to 2; older rev 1 waits on rev 2 and cannot clear it.
        let r3 = pending.record_commit(&["coldplug".into()], &[], &["coldplug".into()]);
        assert_eq!(r3, vec![ReloadItem { name: "coldplug".into(), committed_rev: 2, attempt: 3 }]);
        assert!(matches!(pending.plan_execution("coldplug", 1, 2), ExecutionPlan::Wait(_)));
        assert!(matches!(pending.plan_execution("coldplug", 2, 3), ExecutionPlan::Run));
        pending.mark_succeeded("coldplug", 1);
        assert!(pending.plugins.contains_key("coldplug"), "older rev 1 must not clear rev 2");
        pending.mark_failed("coldplug", 1, 2, "stale fail");
        assert_eq!(pending.plugins["coldplug"].status, AttemptStatus::Pending);

        // 4. Matching rev 2 success clears pending state; stale attempt sees Succeeded, late rev 1 cannot resurrect it.
        pending.mark_succeeded("coldplug", 2);
        assert!(!pending.plugins.contains_key("coldplug"));
        assert!(matches!(pending.plan_execution("coldplug", 2, 3), ExecutionPlan::Succeeded));
        assert!(matches!(pending.plan_execution("coldplug", 1, 1), ExecutionPlan::Succeeded));
        pending.mark_failed("coldplug", 1, 1, "late");
        assert!(!pending.plugins.contains_key("coldplug"));
    }

    #[tokio::test]
    async fn pending_batch_guard_aborted_pre_lock_wakes_stale_waiters() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let pending = Rc::new(RefCell::new(PendingReloads::default()));
                let r1 = pending.borrow_mut().record_commit(&["coldplug".into()], &[], &["coldplug".into()]);
                let _r2_items = pending.borrow_mut().record_commit(&["coldplug".into()], &[], &["coldplug".into()]);
                let r2_guard = PendingBatchGuard::new(pending.clone(), _r2_items);

                let waiter = match pending.borrow_mut().plan_execution("coldplug", r1[0].committed_rev, r1[0].attempt) {
                    ExecutionPlan::Wait(w) => w,
                    _ => panic!("stale r1 must wait while r2 is pending before lock"),
                };
                let stale_task = tokio::task::spawn_local({
                    let pending = pending.clone();
                    async move {
                        waiter.notified().await;
                        pending.borrow_mut().plan_execution("coldplug", r1[0].committed_rev, r1[0].attempt)
                    }
                });

                // Simulate successor abort/drop while still Pending before lock/reload ever runs.
                let successor_task = tokio::task::spawn_local(async move {
                    let _guard = r2_guard;
                    std::future::pending::<()>().await;
                });
                tokio::task::yield_now().await;
                successor_task.abort();
                let _ = successor_task.await;

                let woke = tokio::time::timeout(std::time::Duration::from_secs(2), stale_task)
                    .await
                    .expect("stale waiter must wake when successor drops pre-lock")
                    .unwrap();
                assert!(
                    matches!(woke, ExecutionPlan::Failed(ref msg) if msg.contains("aborted")),
                    "stale waiter must observe failed outcome"
                );
            })
            .await;
    }

    #[tokio::test]
    async fn pending_batch_guard_mid_batch_drop_settles_remaining_items() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let pending = Rc::new(RefCell::new(PendingReloads::default()));
                let prior_b = pending.borrow_mut().record_commit(&["plug_b".into()], &[], &["plug_b".into()]);
                let items = pending.borrow_mut().record_commit(
                    &["plug_a".into(), "plug_b".into()],
                    &[],
                    &["plug_a".into(), "plug_b".into()],
                );
                let guard = PendingBatchGuard::new(pending.clone(), items.clone());

                let waiter_b =
                    match pending.borrow_mut().plan_execution("plug_b", prior_b[0].committed_rev, prior_b[0].attempt) {
                        ExecutionPlan::Wait(w) => w,
                        _ => panic!("prior plug_b must wait on multi-plugin batch"),
                    };
                let stale_b = tokio::task::spawn_local({
                    let pending = pending.clone();
                    async move {
                        waiter_b.notified().await;
                        pending.borrow_mut().plan_execution("plug_b", prior_b[0].committed_rev, prior_b[0].attempt)
                    }
                });

                tokio::task::yield_now().await;
                // First item succeeds, then batch drops/panics before second item `plug_b` even runs.
                pending.borrow_mut().mark_succeeded(&items[0].name, items[0].committed_rev);
                drop(guard);

                assert!(!pending.borrow().plugins.contains_key("plug_a"), "already settled plug_a must stay cleared");
                let woke = tokio::time::timeout(std::time::Duration::from_secs(2), stale_b)
                    .await
                    .expect("plug_b waiter must wake on mid-batch guard drop")
                    .unwrap();
                assert!(matches!(woke, ExecutionPlan::Failed(_)));
                assert!(matches!(
                    pending.borrow().plugins.get("plug_b").map(|e| &e.status),
                    Some(AttemptStatus::Failed(_))
                ));
            })
            .await;
    }
}
