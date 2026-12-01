//! Host-provided `options` service (`ctx.options:get`, `ctx.options:set`) and shared
//! option-reading / transactional-writing coordinator used by both Lua plugins and RPC
//! (`options.get`, `options.set`, `config.describe`).

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;

use anyhow::{Context, Result};
use mlua::{Function, MultiValue, Table, Value};
use serde_json::{Map, Value as J, json};

use mare_kernel::Kernel;
use mare_shared::lua::{json_to_lua, json_to_lua_with_null, lua_to_json};
use mare_shared::{
    APPROVALS_SERVICE_NAME, LLM_SERVICE_NAME, LLM_SET_EFFORT_METHOD, LLM_SET_MODEL_METHOD, OPTIONS_SERVICE_NAME,
};

/// Options backed by a service contract operation: `(option_key, service_name, method_name)`.
pub fn service_backed_options() -> &'static [(&'static str, &'static str, &'static str)] {
    &[("model", LLM_SERVICE_NAME, LLM_SET_MODEL_METHOD), ("effort", LLM_SERVICE_NAME, LLM_SET_EFFORT_METHOD)]
}

/// Apply runtime default overrides (service-backed `model`/`effort` and plain options) to a newly
/// created session runtime without persisting them to disk.
pub async fn apply_runtime_defaults(
    host: &crate::Host,
    session_id: &str,
    model: Option<J>,
    effort: Option<J>,
    options: Map<String, J>,
) {
    let call_host_service = |service: &'static str, method: &'static str, args: Vec<J>| async move {
        let mut mv = MultiValue::new();
        for arg in args {
            mv.push_back(json_to_lua(host.lua(), &arg)?);
        }
        host.call_service(service, method, mv).await.map(|_| ())
    };
    if let Some(model) = model
        && let Err(e) =
            call_host_service(LLM_SERVICE_NAME, LLM_SET_MODEL_METHOD, vec![model, json!({ "save": false })]).await
    {
        tracing::warn!("applying runtime default model to new session `{session_id}` failed: {e}");
    }
    if let Some(effort) = effort
        && let Err(e) =
            call_host_service(LLM_SERVICE_NAME, LLM_SET_EFFORT_METHOD, vec![effort, json!({ "save": false })]).await
    {
        tracing::warn!("applying runtime default effort to new session `{session_id}` failed: {e}");
    }
    for (k, v) in options {
        let mut single = Map::new();
        single.insert(k.clone(), v);
        if let Err(err) = set_with_service_caller(
            &host.kernel,
            &single,
            false,
            |service, method, value| call_host_service(service, method, vec![value]),
            |e: &anyhow::Error| e.to_string(),
        )
        .await
        {
            let msg = match err {
                SetError::InvalidArguments(m) => m,
                SetError::ReloadFailed { message, .. } => message,
                SetError::Internal(e) | SetError::Service(e) => e.to_string(),
            };
            tracing::warn!("applying runtime default option `{k}` to new session `{session_id}` failed: {msg}");
        }
    }
}

/// Outcome of `committed` in [`ReloadFailedData`]: `true` when the whole batch was committed,
/// or the exact list of committed option keys when earlier writes in a mixed batch were rolled back.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(untagged)]
pub enum CommittedOutcome {
    All(bool),
    Keys(Vec<String>),
}

/// Machine-readable `data` payload for `options.reload_failed`.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct ReloadFailedData {
    pub kind: &'static str,
    pub committed: CommittedOutcome,
    pub plugins: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rolled_back: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unconfirmed: Option<Vec<String>>,
}

/// Errors produced by [`set_with_service_caller`].
pub enum SetError<E> {
    /// Validation or owner refusal (already redacted for safe external reporting).
    InvalidArguments(String),
    /// Post-commit plugin reload failure (committed plugin options are retained; any earlier
    /// non-plugin operations in a mixed batch are compensated or reported in `data`).
    ReloadFailed { message: String, data: Box<ReloadFailedData> },
    /// Unexpected internal error.
    Internal(anyhow::Error),
    /// Error returned by the backing service operation (e.g. `llm.set_model` / `llm.set_effort`).
    Service(E),
}

/// Partitioned writes committed by [`set_with_service_caller`], returned so callers such as RPC
/// can sync session-spawn base config without duplicating option parsing.
pub struct SetOutcome {
    pub generic: Map<String, J>,
    pub plugin_writes: BTreeMap<String, Map<String, J>>,
}

/// Read effective options (or option descriptors when `describe` is true) with live service
/// overrides (`llm` model/effort, `approvals` policy/constraints) and shared sensitive redaction.
pub async fn get(kernel: &Kernel, keys: Option<Vec<String>>, describe: bool) -> Result<J> {
    let lua = kernel.lua();
    let resolve_key = mare_shared::lua::core::config::resolve_config_key_fn(lua)?;
    let f: Function = lua
        .load(
            r#"
            local keys, describe, llm, approvals, resolve_key = ...
            local overrides = {}
            if approvals then
                overrides["plugins.approvals.policy"] = approvals:policy()
                overrides.approval_constraints = {
                    policies = approvals:inheritance(),
                    review_all = approvals:review_required(),
                }
            end
            if llm then
                local m = llm:current()
                if m and m.ref ~= nil then overrides.model = m.ref end
                local eff = llm:raw_effort()
                if eff ~= nil then overrides.effort = eff end
            end
            if describe then
                return mare.config_describe(keys, { overrides = overrides })
            end
            local out = {}
            local function put(k, v)
                local safe = mare.config_redact(k, v)
                if safe ~= nil then out[k] = safe end
            end
            if type(keys) == "table" and #keys > 0 then
                for _, k in ipairs(keys) do
                    local v = resolve_key(k, overrides)
                    put(k, v)
                end
            else
                for k, v in pairs(mare.config or {}) do
                    put(k, v)
                end
                for k, v in pairs(overrides) do
                    put(k, v)
                end
            end
            return out
        "#,
        )
        .set_name("@core/options_get")
        .into_function()?;
    let keys_lua = match keys {
        Some(k) => json_to_lua(lua, &json!(k))?,
        None => Value::Nil,
    };
    let llm_val =
        crate::ui_wait::service_table_for_kernel(kernel, LLM_SERVICE_NAME).map(Value::Table).unwrap_or(Value::Nil);
    let approvals_val = crate::ui_wait::service_table_for_kernel(kernel, APPROVALS_SERVICE_NAME)
        .map(Value::Table)
        .unwrap_or(Value::Nil);
    let v: Value = f.call_async((keys_lua, describe, llm_val, approvals_val, resolve_key)).await?;
    Ok(lua_to_json(lua, v)?)
}

/// Read config warnings with shared secret redaction.
pub async fn redacted_warnings(kernel: &Kernel) -> Result<Vec<String>> {
    let lua = kernel.lua();
    let warnings_fn: Function = lua
        .load("return (mare.config_warnings and mare.config_warnings()) or {}")
        .set_name("@core/options_warnings")
        .into_function()?;
    let warnings_val: Value = warnings_fn.call_async(()).await?;
    let warnings = match lua_to_json(lua, warnings_val)? {
        J::Array(items) => items.into_iter().filter_map(|v| v.as_str().map(mare_shared::redact::redact_str)).collect(),
        _ => vec![],
    };
    Ok(warnings)
}

/// Dry-run validation for `model` / `effort` when `validate_only = true`, matching `llm.set_model`
/// and `llm.select_effort` admission rules without mutating state.
async fn precheck_llm_options(
    kernel: &Kernel,
    model_ref: Option<&str>,
    effort: Option<&str>,
) -> std::result::Result<(), String> {
    let lua = kernel.lua();
    let Some(llm_tbl) = crate::ui_wait::service_table_for_kernel(kernel, LLM_SERVICE_NAME) else {
        return Err("service `llm` is not available".into());
    };
    let check_fn: Function = lua
        .load(
            r#"
            local llm, model_ref, effort = ...
            local target
            if model_ref ~= nil then
                local m = llm:resolve(model_ref)
                if not m then
                    return "unknown model: " .. tostring(model_ref)
                end
                local desc, err = llm:capabilities(m)
                if not desc then
                    return tostring(err or ("model unavailable: " .. tostring(model_ref)))
                end
                target = m
            end
            if effort ~= nil then
                local m = target or llm:current()
                if not m then
                    return "no model selected"
                end
                local opts = llm:effort_options(m)
                if not opts then
                    return tostring(m.ref) .. " has no effort parameter"
                end
                local known = {
                    none = true, minimal = true, low = true, medium = true, high = true, xhigh = true, max = true,
                }
                local ok = known[effort] == true
                if not ok then
                    for _, item in ipairs(opts) do
                        if item == effort then
                            ok = true
                            break
                        end
                    end
                end
                if not ok then
                    return "unknown effort: " .. tostring(effort)
                end
            end
            return nil
            "#,
        )
        .set_name("@core/options_precheck_llm")
        .into_function()
        .map_err(|e| e.to_string())?;
    let err: Option<String> = check_fn
        .call_async((Value::Table(llm_tbl), model_ref.map(|s| s.to_owned()), effort.map(|s| s.to_owned())))
        .await
        .map_err(|e| e.to_string())?;
    match err {
        Some(msg) => Err(msg),
        None => Ok(()),
    }
}

#[derive(Clone)]
struct ModelEffortSnapshot {
    canonical_ref: String,
    session_effort: Option<J>,
    mem_remembered_effort: Option<J>,
    disk_remembered_effort: Option<J>,
}

/// Snapshot the exact underlying per-model storage state (`state.params[ref].effort`, in-memory
/// `state.remembered[ref].effort`, and persisted `state.json` `model_params[ref].effort`)
/// without going through resolved/clamped `resolve_params`.
async fn snapshot_model_effort_storage(kernel: &Kernel, model_ref: &str) -> Result<Option<ModelEffortSnapshot>> {
    let lua = kernel.lua();
    let Some(llm_tbl) = crate::ui_wait::service_table_for_kernel(kernel, LLM_SERVICE_NAME) else {
        return Ok(None);
    };
    let probe_fn: Function = lua
        .load(
            r#"
            local llm, ref = ...
            local m = type(llm.resolve) == "function" and llm:resolve(ref) or nil
            local canonical = (type(m) == "table" and type(m.ref) == "string" and m.ref) or ref
            local sel = type(llm.get_selection) == "function" and llm:get_selection() or nil
            local sess = type(sel) == "table"
                and type(sel.params) == "table"
                and type(sel.params[canonical]) == "table"
                and sel.params[canonical].effort
                or nil
            local mem_res = type(m) == "table"
                and type(llm.resolve_params) == "function"
                and llm:resolve_params(m, { only = { effort = true }, remembered_only = true })
                or nil
            local mem_rem = type(mem_res) == "table"
                and type(mem_res.wanted) == "table"
                and mem_res.wanted.effort
                or nil
            if type(mare.state) ~= "table" or type(mare.state.read) ~= "function" then
                error("mare.state.read unavailable")
            end
            local st, st_err = mare.state.read()
            if type(st) ~= "table" then
                error("state.read failed: " .. tostring(st_err or ("expected table, got " .. type(st))))
            end
            local disk_rem = type(st.model_params) == "table"
                and type(st.model_params[canonical]) == "table"
                and st.model_params[canonical].effort
                or nil
            return canonical, sess, mem_rem, disk_rem
            "#,
        )
        .set_name("@core/options_probe_model_effort")
        .into_function()?;
    let (canonical, sess_val, mem_rem_val, disk_rem_val): (String, Value, Value, Value) =
        probe_fn.call_async((Value::Table(llm_tbl), model_ref)).await?;
    let to_opt = |v: Value| -> Result<Option<J>> {
        match v {
            Value::Nil => Ok(None),
            other => Ok(Some(mare_shared::lua::lua_to_json(lua, other)?)),
        }
    };
    Ok(Some(ModelEffortSnapshot {
        canonical_ref: canonical,
        session_effort: to_opt(sess_val)?,
        mem_remembered_effort: to_opt(mem_rem_val)?,
        disk_remembered_effort: to_opt(disk_rem_val)?,
    }))
}

/// Restore exact per-model persisted `state.json` `model_params`, in-memory `state.remembered`,
/// and `state.params[canonical_ref]` explicitly for `snap.canonical_ref` without wiping unrelated
/// `state.scoped_params` / `state.scoped_cleared`.
async fn restore_model_effort_storage(kernel: &Kernel, snap: &ModelEffortSnapshot) -> Result<()> {
    let lua = kernel.lua();
    let Some(llm_tbl) = crate::ui_wait::service_table_for_kernel(kernel, LLM_SERVICE_NAME) else {
        anyhow::bail!("llm service unavailable for effort rollback");
    };
    let restore_fn: Function = lua
        .load(
            r#"
            local llm, canonical, sess, mem_rem, disk_rem = ...
            if type(llm.remember_param) ~= "function" then
                error("llm.remember_param unavailable for effort rollback")
            end
            llm:remember_param(canonical, "effort", disk_rem, { strict = true })
            if mem_rem ~= disk_rem then
                llm:remember_param(canonical, "effort", mem_rem, { memory_only = true })
            end
            if sess ~= nil then
                if type(llm.restore_selection) ~= "function" then
                    error("llm.restore_selection unavailable for effort rollback")
                end
                llm:restore_selection({ effort = sess, target_model = canonical })
            else
                if type(llm.reset_session_effort) ~= "function" then
                    error("llm.reset_session_effort unavailable for effort rollback")
                end
                llm:reset_session_effort({ model = canonical, keep_scopes = true })
            end
            "#,
        )
        .set_name("@core/options_restore_model_effort")
        .into_function()?;
    let to_lua = |opt: &Option<J>| -> Result<Value> {
        match opt {
            Some(v) => Ok(json_to_lua(lua, v)?),
            None => Ok(Value::Nil),
        }
    };
    let sess_lua = to_lua(&snap.session_effort)?;
    let mem_rem_lua = to_lua(&snap.mem_remembered_effort)?;
    let disk_rem_lua = to_lua(&snap.disk_remembered_effort)?;
    restore_fn
        .call_async::<()>((Value::Table(llm_tbl), snap.canonical_ref.as_str(), sess_lua, mem_rem_lua, disk_rem_lua))
        .await?;
    Ok(())
}

/// Reset transient and remembered effort back to unset on rollback when `effort` had no prior value.
async fn reset_unset_effort(kernel: &Kernel, model_ref: Option<&str>) -> Result<()> {
    let lua = kernel.lua();
    let Some(llm_tbl) = crate::ui_wait::service_table_for_kernel(kernel, LLM_SERVICE_NAME) else {
        anyhow::bail!("llm service unavailable for effort rollback");
    };
    let reset_fn: Function = lua
        .load(
            r#"
            local llm, model_ref = ...
            if type(llm.reset_session_effort) ~= "function" then
                error("llm.reset_session_effort unavailable for effort rollback")
            end
            llm:reset_session_effort({ model = model_ref, keep_scopes = true })
            if model_ref ~= nil then
                if type(llm.remember_param) ~= "function" then
                    error("llm.remember_param unavailable for effort rollback")
                end
                llm:remember_param(model_ref, "effort", nil, { strict = true })
            end
            "#,
        )
        .set_name("@core/options_reset_effort")
        .into_function()?;
    reset_fn.call_async::<()>((Value::Table(llm_tbl), model_ref.map(|s| s.to_owned()))).await?;
    Ok(())
}

fn append_compensation_notes(
    mut msg: String,
    unconfirmed: &BTreeSet<String>,
    uncompensated: &BTreeSet<String>,
) -> String {
    if !unconfirmed.is_empty() {
        let list: Vec<&str> = unconfirmed.iter().map(String::as_str).collect();
        msg = format!("{msg}; rollback unconfirmed: {}", list.join(", "));
    }
    if !uncompensated.is_empty() {
        let list: Vec<&str> = uncompensated.iter().map(String::as_str).collect();
        msg = format!("{msg}; uncompensated: {}", list.join(", "));
    }
    msg
}

/// Validate (and, unless `validate_only`, transactionally commit with full rollback) a batch of
/// option updates. `service_set` executes service-backed options (`model`, `effort`).
pub async fn set_with_service_caller<E, F, Fut>(
    kernel: &Kernel,
    values: &Map<String, J>,
    validate_only: bool,
    mut service_set: F,
    format_service_error: fn(&E) -> String,
) -> std::result::Result<SetOutcome, SetError<E>>
where
    F: FnMut(&'static str, &'static str, J) -> Fut,
    Fut: Future<Output = std::result::Result<(), E>>,
{
    let lua = kernel.lua();
    let internal = |e: anyhow::Error| SetError::Internal(e);
    let candidate_lua = json_to_lua_with_null(lua, &J::Object(values.clone())).map_err(|e| internal(e.into()))?;
    let invalid = |m: String| {
        SetError::InvalidArguments(super::txn::sanitize_config_error(
            lua,
            kernel,
            None,
            Some(super::txn::SensitiveCandidate::Options(&candidate_lua)),
            &m,
        ))
    };

    if values.contains_key("approval_constraints") {
        return Err(invalid("approval_constraints is read-only".into()));
    }

    let mut plugin_writes: BTreeMap<String, Map<String, J>> = BTreeMap::new();
    let mut manager_writes: BTreeMap<String, J> = BTreeMap::new();
    let mut plugin_value_keys: BTreeSet<String> = BTreeSet::new();
    let mut dotted: BTreeSet<String> = BTreeSet::new();
    let mut generic = Map::new();
    let is_manager_option: Function = lua
        .load(
            r#"local key = ...
            local def = mare.options and mare.options.plugins
            return type(def) == "table" and type(def.default) == "table" and def.default[key] ~= nil"#,
        )
        .set_name("@core/options_is_manager")
        .into_function()
        .map_err(|e| internal(e.into()))?;

    for (k, v) in values {
        if matches!(k.as_str(), "model" | "effort") {
            continue;
        }
        // the root `plugins` table would replace every plugin's committed options and skip their
        // owners' apply: a plugin option is written as `plugins.<plugin>.<option>`
        if k == mare_shared::PLUGINS_KEY {
            return Err(invalid(
                "set a plugin option as plugins.<plugin>.<option>, not the whole plugins table".into(),
            ));
        }
        let Some(rest) = k.strip_prefix("plugins.") else {
            generic.insert(k.clone(), v.clone());
            continue;
        };
        if !rest.contains('.') && is_manager_option.call::<bool>(rest).map_err(|e| internal(e.into()))? {
            manager_writes.insert(rest.to_string(), v.clone());
            continue;
        }
        let mut parts = rest.split('.');
        let (Some(plugin), Some(first)) = (parts.next(), parts.next()) else {
            return Err(invalid(format!("option `{k}`: name a plugin option as plugins.<plugin>.<option>")));
        };
        let deeper: Vec<&str> = rest.split('.').skip(2).collect();
        if !deeper.is_empty() {
            dotted.insert(format!("plugins.{plugin}.{first}"));
        }
        let mut value = v.clone();
        for part in deeper.into_iter().rev() {
            value = json!({ part: value });
        }
        let own = plugin_writes.entry(plugin.to_string()).or_default();
        merge_leaves(own, first, value);
        plugin_value_keys.insert(k.clone());
    }

    if let Some(name) = manager_writes.keys().find(|name| plugin_writes.contains_key(*name)) {
        return Err(invalid(format!("plugin manager option `{name}` cannot also be a plugin name in one batch")));
    }

    if let Some(v) = values.get("model")
        && !v.is_string()
    {
        return Err(invalid("option `model` expects a string".into()));
    }
    if let Some(v) = values.get("effort")
        && !v.is_string()
    {
        return Err(invalid("option `effort` expects a string".into()));
    }

    let problems: Vec<String> = {
        let f = mare_shared::lua::core::config::validate_options_fn(lua).map_err(|e| internal(e.into()))?;
        let mut all = generic.clone();
        if !plugin_writes.is_empty() || !manager_writes.is_empty() {
            let mut plugins: Map<String, J> =
                plugin_writes.iter().map(|(key, value)| (key.clone(), J::Object(value.clone()))).collect();
            plugins.extend(manager_writes.iter().map(|(key, value)| (key.clone(), value.clone())));
            all.insert(mare_shared::PLUGINS_KEY.into(), J::Object(plugins));
        }
        let t = json_to_lua_with_null(lua, &J::Object(all)).map_err(|e| internal(e.into()))?;
        f.call_async(t).await.map_err(|e| internal(e.into()))?
    };
    if !problems.is_empty() {
        return Err(invalid(problems.join("; ")));
    }

    if validate_only {
        if values.contains_key("model") || values.contains_key("effort") {
            precheck_llm_options(
                kernel,
                values.get("model").and_then(J::as_str),
                values.get("effort").and_then(J::as_str),
            )
            .await
            .map_err(invalid)?;
        }
        return Ok(SetOutcome { generic, plugin_writes });
    }

    struct OptionsBatchGuard<'a> {
        kernel: &'a Kernel,
        seq: u64,
    }
    impl Drop for OptionsBatchGuard<'_> {
        fn drop(&mut self) {
            self.kernel.end_options_batch(self.seq);
        }
    }

    let touches_llm = values.contains_key("model") || values.contains_key("effort");
    let touches_core_or_llm = touches_llm || !generic.is_empty() || !manager_writes.is_empty();
    let mutates_config = !generic.is_empty() || !manager_writes.is_empty() || !plugin_writes.is_empty();
    if mutates_config && mare_shared::lua::core::config::is_staging(lua).map_err(|e| internal(e.into()))? {
        return Err(invalid("option update unavailable during config reload; retry afterwards".into()));
    }

    if touches_core_or_llm {
        let in_active_options_batch = mare_shared::txn_scope::current_options_txn()
            .is_some_and(|(kid, seq)| kid == kernel.id() && seq != 0 && seq == kernel.active_options_batch());
        if in_active_options_batch {
            return Err(invalid("nested options.set is not permitted".into()));
        }
        let in_active_config_txn = mare_shared::txn_scope::current_config_txn()
            .is_some_and(|(kid, seq)| kid == kernel.id() && seq != 0 && seq == kernel.active_config_txn());
        if in_active_config_txn {
            return Err(invalid(
                "options.set inside option/apply of an active config write is not permitted; do it from option/changed or after the write returns"
                    .into(),
            ));
        }
    }
    // Pure `plugin_writes` batches carry no host/core rollback state and use `config_txn.lua` /
    // `PendingReloads` directly (which explicitly allow overlapping supersession & nested fail-fast).
    let _options_write_guard =
        if touches_core_or_llm { Some(kernel.options_write_gate().lock_owned().await) } else { None };
    // Declared after `_options_write_guard` so `end_options_batch` runs before the mutex guard drops.
    let batch_guard = touches_core_or_llm.then(|| OptionsBatchGuard { kernel, seq: kernel.begin_options_batch() });

    let run_tx = async {
        if mutates_config && mare_shared::lua::core::config::is_staging(lua).map_err(|e| internal(e.into()))? {
            return Err(invalid("option update unavailable during config reload; retry afterwards".into()));
        }

        let config_write_fn = if plugin_writes.is_empty() {
            None
        } else {
            match mare_shared::lua::core::config::opt_config_write_fn(lua).map_err(|e| internal(e.into()))? {
                Some(f) => Some(f),
                None => {
                    return Err(invalid("option update unavailable during config reload; retry afterwards".into()));
                }
            }
        };

        let previous = get(kernel, Some(vec!["model".into(), "effort".into()]), false).await.map_err(internal)?;
        let state_path = touches_llm.then(mare_shared::paths::state_file);
        let prev_state_bytes = state_path.as_ref().and_then(|p| std::fs::read(p).ok());

        let deepcopy_fn = mare_shared::lua::core::config::deepcopy_fn(lua).map_err(|e| internal(e.into()))?;
        let state_tbl = mare_shared::lua::core::config::state(lua).map_err(|e| internal(e.into()))?;
        let sync_kernel_val = mare_shared::lua::core::config::opt_sync_kernel_option(lua)
            .map_err(|e| internal(e.into()))?
            .map(Value::Function)
            .unwrap_or(Value::Nil);
        let announce_fn =
            mare_shared::lua::core::config::opt_announce_option_changed(lua).map_err(|e| internal(e.into()))?;
        let build_payload_fn =
            mare_shared::lua::core::config::opt_build_option_changed_payload(lua).map_err(|e| internal(e.into()))?;
        let config_write_val = config_write_fn.map(Value::Function).unwrap_or(Value::Nil);
        let raw: Function = lua
            .load(
                r#"local deepcopy_fn, state_tbl, sync_kernel_fn, config_write_fn = ...
            local function restore_sources(internal, path, sources)
                internal.clear_sources(path)
                state_tbl.sources = state_tbl.sources or {}
                if type(sources) == "table" then
                    for sk, src in pairs(sources) do
                        state_tbl.sources[sk] = src
                    end
                end
            end
            return function(op, k, v, kernel_present, kernel_val, expected_seq)
                local internal = state_tbl.internal
                local C = internal and internal.C or mare.config
                local rb = state_tbl.runtime_base
                if op == "get" then
                    local sources = {}
                    if internal then
                        sources = internal.sources_at(k)
                    end
                    local base = nil
                    if rb ~= nil then
                        base = deepcopy_fn(rb[k])
                    end
                    return {
                        existed = C[k] ~= nil,
                        value = deepcopy_fn(C[k]),
                        sources = sources,
                        has_base = rb ~= nil and rb[k] ~= nil,
                        base = base,
                    }
                end
                if op == "get_manager" then
                    local path = "plugins." .. k
                    local had_plugins = type(C.plugins) == "table"
                    local existed = had_plugins and C.plugins[k] ~= nil
                    local value = nil
                    if existed then
                        value = deepcopy_fn(C.plugins[k])
                    end
                    local sources = {}
                    if internal then
                        sources = internal.sources_at(path)
                    end
                    return {
                        had_plugins = had_plugins,
                        existed = existed,
                        value = value,
                        sources = sources,
                    }
                end
                if op == "get_plugins_runtime_base" then
                    local base = nil
                    if rb ~= nil then
                        base = deepcopy_fn(rb.plugins)
                    end
                    return {
                        has_base = rb ~= nil and rb.plugins ~= nil,
                        base = base,
                    }
                end
                if op == "restore" then
                    local cur_seq = (state_tbl.write_seq and state_tbl.write_seq[k]) or 0
                    if cur_seq ~= expected_seq then
                        return false, "superseded by concurrent config write"
                    end
                    if v.existed then
                        C[k] = v.value
                    else
                        C[k] = nil
                    end
                    if internal then
                        restore_sources(internal, k, v.sources)
                    end
                    if state_tbl.runtime_base ~= nil then
                        if v.has_base then
                            state_tbl.runtime_base[k] = v.base
                        else
                            state_tbl.runtime_base[k] = nil
                        end
                    end
                    if sync_kernel_fn then
                        sync_kernel_fn(k, kernel_present, kernel_val)
                    end
                    return true, nil
                end
                if op == "restore_manager" then
                    local path = "plugins." .. k
                    local cur_seq = (state_tbl.write_seq and state_tbl.write_seq[path]) or 0
                    if cur_seq ~= expected_seq then
                        return false, "superseded by concurrent config write"
                    end
                    if v.existed then
                        if type(C.plugins) ~= "table" then
                            C.plugins = {}
                        end
                        C.plugins[k] = v.value
                    elseif type(C.plugins) == "table" then
                        C.plugins[k] = nil
                        if not v.had_plugins and next(C.plugins) == nil then
                            C.plugins = nil
                        end
                    end
                    if internal then
                        restore_sources(internal, path, v.sources)
                    end
                    if sync_kernel_fn then
                        sync_kernel_fn("plugins", C.plugins ~= nil, C.plugins)
                    end
                    return true, nil
                end
                if op == "restore_plugins_runtime_base" then
                    local cur_seq = (state_tbl.write_seq and state_tbl.write_seq.plugins) or 0
                    if cur_seq ~= expected_seq then
                        return false, nil
                    end
                    if state_tbl.runtime_base ~= nil then
                        if v.has_base then
                            state_tbl.runtime_base.plugins = v.base
                        else
                            state_tbl.runtime_base.plugins = nil
                        end
                    end
                    return true, nil
                end
                if op == "write_seq" then
                    return (state_tbl.write_seq and state_tbl.write_seq[k]) or 0
                end
                if op == "current_plugins" then
                    return C.plugins
                end
                if op == "plugin_writes" then
                    local ok, err = pcall(config_write_fn, k, v)
                    if not ok then
                        if type(err) == "table" and err.code == "options.reload_failed" then
                            return false, tostring(err.message or "plugin reload failed"), err.data
                        end
                        return false, tostring(err), nil
                    end
                    return true, nil, nil
                end
                local o = rawget(mare, "o")
                if op == "manager" then
                    o.plugins[k] = v
                    return (state_tbl.write_seq and state_tbl.write_seq["plugins." .. k]) or 0
                end
                if o then o[k] = v else mare.config[k] = v end
                return (state_tbl.write_seq and state_tbl.write_seq[k]) or 0
            end"#,
            )
            .set_name("@core/options_set")
            .call((deepcopy_fn, state_tbl, sync_kernel_val, config_write_val))
            .map_err(|e| internal(e.into()))?;

        enum Undo {
            Service(&'static str, &'static str, &'static str, J),
            ResetEffort(Option<String>),
            RestoreEffortStorage(ModelEffortSnapshot),
            RestoreModel { model: J, prior_effort: Option<ModelEffortSnapshot> },
            RestoreTargetEffort { snapshot: Option<ModelEffortSnapshot>, fallback_model: Option<String> },
            Option(String, Value, Option<J>, u64),
            PluginsRuntimeBase(Value, u64),
            ManagerOption(String, String, Value, u64),
        }

        fn run_sync_collecting_announcements(
            lua: &mlua::Lua,
            raw: &Function,
            op: &str,
            key: &str,
            val: Value,
        ) -> mlua::Result<(Vec<(String, Table)>, u64)> {
            struct Guard<'a>(&'a mlua::Lua);
            impl Drop for Guard<'_> {
                fn drop(&mut self) {
                    mare_shared::lua::core::config::clear_deferred_announcements(self.0);
                }
            }
            mare_shared::lua::core::config::begin_deferred_announcements(lua)?;
            let _guard = Guard(lua);
            let write_seq: u64 = raw.call((op, key, val))?;
            let notices = mare_shared::lua::core::config::take_deferred_announcements(lua)?;
            Ok((notices, write_seq))
        }

        let mut done: Vec<Undo> = vec![];
        let mut pending_announcements: Vec<(String, Table, u64)> = Vec::new();
        let mut uncompensated_keys: BTreeSet<String> = BTreeSet::new();
        let old_model = previous.get("model").filter(|old| !old.is_null()).cloned();
        let old_model_effort_snapshot = match old_model.as_ref().and_then(J::as_str) {
            Some(old_ref) if values.contains_key("model") || values.contains_key("effort") => {
                snapshot_model_effort_storage(kernel, old_ref).await.map_err(internal)?
            }
            _ => None,
        };
        let target_model_snapshot = match values.get("model").and_then(J::as_str) {
            Some(target_ref)
                if values.contains_key("effort") && Some(target_ref) != old_model.as_ref().and_then(J::as_str) =>
            {
                snapshot_model_effort_storage(kernel, target_ref).await.map_err(internal)?
            }
            _ => None,
        };

        let result: std::result::Result<(), SetError<E>> = async {
            // Model admission can compact or fail: it goes first, so nothing else is applied yet.
            if let Some(v) = values.get("model") {
                service_set(LLM_SERVICE_NAME, LLM_SET_MODEL_METHOD, v.clone()).await.map_err(SetError::Service)?;
                if let Some(ref old) = old_model {
                    done.push(Undo::RestoreModel {
                        model: old.clone(),
                        prior_effort: old_model_effort_snapshot.clone(),
                    });
                } else {
                    uncompensated_keys.insert("model".to_string());
                }
            }
            if let Some(v) = values.get("effort") {
                service_set(LLM_SERVICE_NAME, LLM_SET_EFFORT_METHOD, v.clone()).await.map_err(SetError::Service)?;
                if values.contains_key("model")
                    && values.get("model").and_then(J::as_str) != old_model.as_ref().and_then(J::as_str)
                {
                    let fallback_model = values.get("model").and_then(J::as_str).map(str::to_owned);
                    done.push(Undo::RestoreTargetEffort { snapshot: target_model_snapshot.clone(), fallback_model });
                } else if let Some(ref snap) = old_model_effort_snapshot {
                    done.push(Undo::RestoreEffortStorage(snap.clone()));
                } else if let Some(old) = previous.get("effort").filter(|old| !old.is_null()) {
                    done.push(Undo::Service("effort", LLM_SERVICE_NAME, LLM_SET_EFFORT_METHOD, old.clone()));
                } else {
                    let target_model = values
                        .get("model")
                        .and_then(J::as_str)
                        .or_else(|| previous.get("model").and_then(J::as_str))
                        .map(str::to_owned);
                    done.push(Undo::ResetEffort(target_model));
                }
            }
            for (k, v) in &generic {
                let old_kernel = kernel.config().get(k).cloned();
                let old: Value = raw.call(("get", k.as_str())).map_err(|e| internal(e.into()))?;
                let (notices, write_seq) = run_sync_collecting_announcements(
                    lua,
                    &raw,
                    "set",
                    k.as_str(),
                    json_to_lua_with_null(lua, v).map_err(|e| internal(e.into()))?,
                )
                .map_err(|e| internal(e.into()))?;
                pending_announcements.extend(notices.into_iter().map(|(nk, payload)| (nk, payload, write_seq)));
                done.push(Undo::Option(k.clone(), old, old_kernel, write_seq));
            }
            if !manager_writes.is_empty() {
                let rb_snap: Value = raw.call(("get_plugins_runtime_base",)).map_err(|e| internal(e.into()))?;
                let rb_undo_idx = done.len();
                done.push(Undo::PluginsRuntimeBase(rb_snap, 0));
                for (k, v) in &manager_writes {
                    let old: Value = raw.call(("get_manager", k.as_str())).map_err(|e| internal(e.into()))?;
                    let (notices, write_seq) = run_sync_collecting_announcements(
                        lua,
                        &raw,
                        "manager",
                        k.as_str(),
                        json_to_lua_with_null(lua, v).map_err(|e| internal(e.into()))?,
                    )
                    .map_err(|e| internal(e.into()))?;
                    let plugins_seq: u64 = raw.call(("write_seq", "plugins")).map_err(|e| internal(e.into()))?;
                    if let Some(Undo::PluginsRuntimeBase(_, seq)) = done.get_mut(rb_undo_idx) {
                        *seq = plugins_seq;
                    }
                    pending_announcements.extend(notices.into_iter().map(|(nk, payload)| (nk, payload, plugins_seq)));
                    done.push(Undo::ManagerOption(format!("plugins.{k}"), k.clone(), old, write_seq));
                }
            }
            if !plugin_writes.is_empty() {
                let batch =
                    json_to_lua_with_null(lua, &serde_json::to_value(&plugin_writes).map_err(|e| internal(e.into()))?)
                        .map_err(|e| internal(e.into()))?;
                let mut marks = Map::new();
                for path in &dotted {
                    let mut parts = path.splitn(3, '.').skip(1);
                    if let (Some(p), Some(k)) = (parts.next(), parts.next()) {
                        let own = marks.entry(p.to_string()).or_insert_with(|| json!({}));
                        own[k] = json!(true);
                    }
                }
                let marks = json_to_lua(lua, &J::Object(marks)).map_err(|e| internal(e.into()))?;
                let (ok, err, err_data): (bool, Option<String>, Value) =
                    raw.call_async(("plugin_writes", batch, marks)).await.map_err(|e| internal(e.into()))?;
                if !ok {
                    if let Value::Table(tbl) = err_data
                        && tbl.get::<Option<String>>("kind").ok().flatten().as_deref() == Some("reload_failed")
                    {
                        let mut plugins: Vec<String> = tbl
                            .get::<Option<Vec<String>>>("plugins")
                            .map_err(|e| internal(e.into()))?
                            .unwrap_or_default();
                        plugins.sort();
                        plugins.dedup();
                        let mut settle_unconfirmed: Vec<String> = tbl
                            .get::<Option<Vec<String>>>("unconfirmed")
                            .map_err(|e| internal(e.into()))?
                            .unwrap_or_default();
                        settle_unconfirmed.sort();
                        settle_unconfirmed.dedup();
                        let unconfirmed = (!settle_unconfirmed.is_empty()).then_some(settle_unconfirmed);
                        let summary_plugin = (plugins.len() == 1).then(|| plugins[0].as_str());
                        let message = super::txn::sanitize_config_error(
                            lua,
                            kernel,
                            summary_plugin,
                            Some(super::txn::SensitiveCandidate::Options(&candidate_lua)),
                            &err.unwrap_or_else(|| "plugin reload failed".into()),
                        );
                        return Err(SetError::ReloadFailed {
                            message,
                            data: Box::new(ReloadFailedData {
                                kind: "reload_failed",
                                committed: CommittedOutcome::All(true),
                                plugins,
                                rolled_back: None,
                                unconfirmed,
                            }),
                        });
                    }
                    return Err(invalid(err.unwrap_or_else(|| "config write failed".into())));
                }
            }
            Ok(())
        }
        .await;

        let rebuild_plugins_payload = |fallback: Table| -> std::result::Result<Table, SetError<E>> {
            if let Some(ref build) = build_payload_fn {
                let cur_plugins: Value = raw.call(("current_plugins",)).map_err(|e| internal(e.into()))?;
                build.call::<Table>(("plugins", cur_plugins)).map_err(|e| internal(e.into()))
            } else {
                Ok(fallback)
            }
        };

        if let Err(mut e) = result {
            let mut rolled_back_llm = false;
            let mut rolled_back: BTreeSet<String> = BTreeSet::new();
            let mut unconfirmed: BTreeSet<String> = BTreeSet::new();
            let mut superseded: BTreeSet<String> = BTreeSet::new();
            let mut rolled_back_llm_keys: Vec<String> = Vec::new();
            for undo in done.into_iter().rev() {
                let (key, restored, was_superseded): (String, Result<()>, bool) = match undo {
                    Undo::Service(key, service, method, old) => {
                        rolled_back_llm = true;
                        let r = service_set(service, method, old)
                            .await
                            .map_err(|err| anyhow::anyhow!("{}", format_service_error(&err)));
                        (key.to_string(), r, false)
                    }
                    Undo::ResetEffort(model_ref) => {
                        rolled_back_llm = true;
                        ("effort".to_string(), reset_unset_effort(kernel, model_ref.as_deref()).await, false)
                    }
                    Undo::RestoreEffortStorage(snap) => {
                        rolled_back_llm = true;
                        ("effort".to_string(), restore_model_effort_storage(kernel, &snap).await, false)
                    }
                    Undo::RestoreTargetEffort { snapshot, fallback_model } => {
                        rolled_back_llm = true;
                        let r = match snapshot {
                            Some(snap) => restore_model_effort_storage(kernel, &snap).await,
                            None => reset_unset_effort(kernel, fallback_model.as_deref()).await,
                        };
                        ("effort".to_string(), r, false)
                    }
                    Undo::RestoreModel { model, prior_effort } => {
                        rolled_back_llm = true;
                        let model_res = service_set(LLM_SERVICE_NAME, LLM_SET_MODEL_METHOD, model)
                            .await
                            .map_err(|err| anyhow::anyhow!("{}", format_service_error(&err)));
                        if model_res.is_ok()
                            && let Some(snap) = prior_effort
                            && let Err(err) = restore_model_effort_storage(kernel, &snap).await
                        {
                            tracing::warn!("options.set rollback effort restore failed: {err}");
                            rolled_back.remove("effort");
                            unconfirmed.insert("effort".to_string());
                        }
                        ("model".to_string(), model_res, false)
                    }
                    Undo::Option(k, old, old_kernel, expected_seq) => {
                        let (kernel_present, kernel_val) = match old_kernel {
                            Some(ref json_v) => {
                                (true, json_to_lua_with_null(lua, json_v).map_err(|e| internal(e.into()))?)
                            }
                            None => (false, Value::Nil),
                        };
                        match raw.call::<(bool, Option<String>)>((
                            "restore",
                            k.as_str(),
                            old,
                            kernel_present,
                            kernel_val,
                            expected_seq,
                        )) {
                            Ok((true, _)) => (k, Ok(()), false),
                            Ok((false, reason)) => (
                                k,
                                Err(anyhow::anyhow!("{}", reason.unwrap_or_else(|| "rollback refused".into()))),
                                true,
                            ),
                            Err(err) => (k, Err(err.into()), false),
                        }
                    }
                    Undo::PluginsRuntimeBase(rb_snap, expected_plugins_seq) => {
                        let _ = raw.call::<(bool, Option<String>)>((
                            "restore_plugins_runtime_base",
                            Value::Nil,
                            rb_snap,
                            Value::Nil,
                            Value::Nil,
                            expected_plugins_seq,
                        ));
                        continue;
                    }
                    Undo::ManagerOption(full_key, manager_key, old, expected_seq) => {
                        match raw.call::<(bool, Option<String>)>((
                            "restore_manager",
                            manager_key.as_str(),
                            old,
                            Value::Nil,
                            Value::Nil,
                            expected_seq,
                        )) {
                            Ok((true, _)) => (full_key, Ok(()), false),
                            Ok((false, reason)) => (
                                full_key,
                                Err(anyhow::anyhow!("{}", reason.unwrap_or_else(|| "rollback refused".into()))),
                                true,
                            ),
                            Err(err) => (full_key, Err(err.into()), false),
                        }
                    }
                };
                match restored {
                    Ok(()) => {
                        if rolled_back_llm && matches!(key.as_str(), "model" | "effort") {
                            rolled_back_llm_keys.push(key.clone());
                        }
                        rolled_back.insert(key);
                    }
                    Err(why) => {
                        tracing::warn!("options.set rollback failed: {why}");
                        if was_superseded {
                            superseded.insert(key.clone());
                        }
                        unconfirmed.insert(key);
                    }
                }
            }
            if rolled_back_llm && let Some(path) = state_path {
                let res = match prev_state_bytes {
                    Some(bytes) => std::fs::write(&path, bytes),
                    None => match std::fs::remove_file(&path) {
                        Ok(()) => Ok(()),
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
                        Err(err) => Err(err),
                    },
                };
                if let Err(why) = res {
                    tracing::warn!("options.set state.json rollback failed: {why}");
                    for key in rolled_back_llm_keys {
                        rolled_back.remove(&key);
                        unconfirmed.insert(key);
                    }
                }
            }
            if let Some(announce) = announce_fn {
                let mut emitted_plugins = false;
                let emit_plugins_unconfirmed =
                    unconfirmed.iter().any(|u| u.starts_with("plugins.") && !superseded.contains(u));
                for (key, payload, _expected_seq) in pending_announcements {
                    if key == "plugins" {
                        if !emitted_plugins && emit_plugins_unconfirmed {
                            emitted_plugins = true;
                            let rebuilt = rebuild_plugins_payload(payload)?;
                            announce.call::<()>(rebuilt).map_err(|e| internal(e.into()))?;
                        }
                    } else if unconfirmed.contains(&key) && !superseded.contains(&key) {
                        announce.call::<()>(payload).map_err(|e| internal(e.into()))?;
                    }
                }
            }
            match e {
                SetError::ReloadFailed { ref mut data, .. }
                    if !rolled_back.is_empty() || !unconfirmed.is_empty() || !uncompensated_keys.is_empty() =>
                {
                    if let Some(existing_unconfirmed) = data.unconfirmed.take() {
                        unconfirmed.extend(existing_unconfirmed);
                    }
                    let mut committed_keys = plugin_value_keys;
                    committed_keys.extend(uncompensated_keys);
                    data.committed = CommittedOutcome::Keys(committed_keys.into_iter().collect());
                    data.rolled_back = (!rolled_back.is_empty()).then(|| rolled_back.into_iter().collect());
                    data.unconfirmed = (!unconfirmed.is_empty()).then(|| unconfirmed.into_iter().collect());
                }
                SetError::InvalidArguments(ref mut msg)
                    if !unconfirmed.is_empty() || !uncompensated_keys.is_empty() =>
                {
                    *msg = append_compensation_notes(std::mem::take(msg), &unconfirmed, &uncompensated_keys);
                }
                SetError::Service(ref svc_err) if !unconfirmed.is_empty() || !uncompensated_keys.is_empty() => {
                    let safe_reason = super::txn::sanitize_config_error(
                        lua,
                        kernel,
                        None,
                        Some(super::txn::SensitiveCandidate::Options(&candidate_lua)),
                        &format_service_error(svc_err),
                    );
                    e = SetError::InvalidArguments(append_compensation_notes(
                        safe_reason,
                        &unconfirmed,
                        &uncompensated_keys,
                    ));
                }
                _ => {}
            }
            return Err(e);
        }

        if let Some(announce) = announce_fn {
            let last_plugins_idx = pending_announcements.iter().rposition(|(key, _, _)| key == "plugins");
            for (idx, (key, payload, expected_seq)) in pending_announcements.into_iter().enumerate() {
                if key == "plugins" {
                    if Some(idx) != last_plugins_idx {
                        continue;
                    }
                    let rebuilt = rebuild_plugins_payload(payload)?;
                    announce.call::<()>(rebuilt).map_err(|e| internal(e.into()))?;
                } else {
                    let cur_seq: u64 = raw.call(("write_seq", key.as_str())).map_err(|e| internal(e.into()))?;
                    if cur_seq != expected_seq {
                        continue;
                    }
                    announce.call::<()>(payload).map_err(|e| internal(e.into()))?;
                }
            }
        }

        Ok(SetOutcome { generic, plugin_writes })
    };

    if let Some(ref g) = batch_guard {
        mare_shared::txn_scope::scope_options_txn(Some((kernel.id(), g.seq)), run_tx).await
    } else {
        run_tx.await
    }
}

async fn call_host_service_set(
    kernel: &Kernel,
    caller_ctx: Option<Table>,
    service: &str,
    method: &str,
    value: J,
) -> mlua::Result<()> {
    let lua = kernel.lua();
    let svc_from_caller: Option<Table> = match caller_ctx {
        Some(ctx) => {
            if let Ok(get_fn) = ctx.get::<Function>("get") {
                match get_fn.call::<Value>((ctx, service))? {
                    Value::Table(t) => Some(t),
                    _ => None,
                }
            } else {
                None
            }
        }
        None => None,
    };
    let Some(svc) = svc_from_caller.or_else(|| match kernel.service(service) {
        Some(Value::Table(t)) => Some(t),
        _ => None,
    }) else {
        return Err(mlua::Error::runtime(format!("service `{service}` is not available")));
    };
    let func: Function = svc.get(method)?;
    let mut args = MultiValue::new();
    args.push_back(Value::Table(svc));
    args.push_back(json_to_lua(lua, &value)?);
    func.call_async::<MultiValue>(args).await?;
    Ok(())
}

/// Install the host-provided `options` service (`ctx.options:get`, `ctx.options:set`) through
/// `mare.Service` and its built-in contract (`types/mare/services/contracts/options.lua`).
pub(crate) fn install_service(kernel: &Kernel) -> Result<()> {
    let lua = kernel.lua();

    let k_get = kernel.clone();
    let get_fn = mare_shared::lua::reg::service_async_fn(
        lua,
        OPTIONS_SERVICE_NAME,
        "get",
        move |lua, (keys_val, opts_val): (Value, Option<Table>)| {
            let kernel = k_get.clone();
            async move {
                let keys: Option<Vec<String>> = match keys_val {
                    Value::Nil => None,
                    Value::Table(tbl) => {
                        let mut out = Vec::new();
                        for item in tbl.sequence_values::<String>() {
                            out.push(item?);
                        }
                        Some(out)
                    }
                    _ => return Err(mlua::Error::runtime("options:get: keys must be a list of strings or nil")),
                };
                let describe = match opts_val {
                    Some(opts) => opts.get::<Option<bool>>("describe")?.unwrap_or(false),
                    None => false,
                };
                let json = get(&kernel, keys, describe).await.map_err(|e| mlua::Error::runtime(format!("{e:#}")))?;
                json_to_lua(&lua, &json)
            }
        },
    )?;

    let k_set = kernel.clone();
    let set_fn = mare_shared::lua::reg::service_async_fn(
        lua,
        OPTIONS_SERVICE_NAME,
        "set",
        move |lua, (caller_ctx, values_val, opts_val): (Option<Table>, Value, Option<Table>)| {
            let kernel = k_set.clone();
            async move {
                let Value::Table(_) = values_val else {
                    return Ok((
                        false,
                        Value::String(lua.create_string("options:set: values must be a table")?),
                        Value::Nil,
                        Value::Nil,
                    ));
                };
                let J::Object(values) = lua_to_json(&lua, values_val)? else {
                    return Ok((
                        false,
                        Value::String(lua.create_string("options:set: values must be a key-value table")?),
                        Value::Nil,
                        Value::Nil,
                    ));
                };
                let validate_only = match opts_val {
                    Some(opts) => opts.get::<Option<bool>>("validate_only")?.unwrap_or(false),
                    None => false,
                };
                let res = set_with_service_caller(
                    &kernel,
                    &values,
                    validate_only,
                    |service, method, value| {
                        let k = kernel.clone();
                        let caller = caller_ctx.clone();
                        async move { call_host_service_set(&k, caller, service, method, value).await }
                    },
                    |e: &mlua::Error| e.to_string(),
                )
                .await;
                match res {
                    Ok(_) => Ok((true, Value::Nil, Value::Nil, Value::Nil)),
                    Err(SetError::InvalidArguments(msg)) => {
                        Ok((false, Value::String(lua.create_string(msg)?), Value::Nil, Value::Nil))
                    }
                    Err(SetError::ReloadFailed { message, data }) => {
                        let data_json =
                            serde_json::to_value(&*data).map_err(|e| mlua::Error::runtime(e.to_string()))?;
                        let data_lua = json_to_lua(&lua, &data_json)?;
                        Ok((
                            false,
                            Value::String(lua.create_string(message)?),
                            Value::String(lua.create_string("options.reload_failed")?),
                            data_lua,
                        ))
                    }
                    Err(SetError::Internal(err)) => {
                        let msg = mare_shared::redact::redact_str(&format!("{err:#}"));
                        Ok((false, Value::String(lua.create_string(msg)?), Value::Nil, Value::Nil))
                    }
                    Err(SetError::Service(err)) => {
                        let msg = mare_shared::redact::redact_str(&err.to_string());
                        Ok((false, Value::String(lua.create_string(msg)?), Value::Nil, Value::Nil))
                    }
                }
            }
        },
    )?;

    let methods: Table = lua
        .load(
            r#"local get_fn, set_fn = ...
            return {
                get = function(self, keys, opts)
                    return get_fn(keys, opts)
                end,
                set = function(self, values, opts)
                    local ok, err, code, data = set_fn(self.ctx, values, opts)
                    if not ok then
                        if code == "options.reload_failed" then
                            error({ code = code, message = tostring(err), data = data }, 0)
                        end
                        error({ code = "invalid_arguments", message = tostring(err) }, 0)
                    end
                end,
            }"#,
        )
        .set_name("@core/options_service_methods")
        .call((get_fn, set_fn))?;
    kernel.host_provide_service(OPTIONS_SERVICE_NAME, methods).context("installing host options service")?;
    Ok(())
}

/// Put `value` at `key` in `into`, merging objects leaf by leaf: `a.b.x` and `a.b.y` in one
/// request both land.
fn merge_leaves(into: &mut Map<String, J>, key: &str, value: J) {
    match (into.get_mut(key), value) {
        (Some(J::Object(existing)), J::Object(more)) => {
            for (k, v) in more {
                merge_leaves(existing, &k, v);
            }
        }
        (_, value) => {
            into.insert(key.to_string(), value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Host, HostOptions};

    #[tokio::test]
    async fn mixed_batch_reload_failure_reports_rolled_back_and_rollback_failed_keys() {
        tokio::task::LocalSet::new()
            .run_until(async {
                struct TempDir(std::path::PathBuf);
                impl Drop for TempDir {
                    fn drop(&mut self) {
                        let _ = std::fs::remove_dir_all(&self.0);
                    }
                }
                let dir = TempDir(std::env::temp_dir().join(format!("mare-opt-test-{}", std::process::id())));
                let _ = std::fs::remove_dir_all(&dir.0);
                let cfg_dir = dir.0.join("config");
                std::fs::create_dir_all(cfg_dir.join("plugins")).unwrap();
                std::fs::write(
                    cfg_dir.join("plugins/coldplug.lua"),
                    r#"return {
                        name = "coldplug",
                        config_schema = {
                            mode = { type = "string", default = "ok", desc = "reloads plugin" },
                        },
                        apply = function(_, cfg)
                            if cfg.mode == "boom" then error("rejected in apply") end
                        end,
                    }"#,
                )
                .unwrap();
                let prev_home = std::env::var_os("MARE_HOME");
                // SAFETY: single-threaded LocalSet test restoring MARE_HOME on drop.
                unsafe { std::env::set_var("MARE_HOME", &dir.0) };
                let host = Host::new(HostOptions {
                    cwd: dir.0.clone(),
                    mode: mare_plugin::Mode::Print,
                    config: json!({ "model": "faux/echo", "border": "rounded" }),
                    load_init: false,
                    project_trusted: false,
                    args: json!({ "no_session": true }),
                    no_user_plugins: false,
                })
                .await
                .unwrap();

                let lua = host.lua();
                // Install a minimal `llm` service so `previous` reports `model = "faux/echo"` and
                // forward/rollback `service_set` exercises real rollback ordering.
                let model_calls = std::rc::Rc::new(std::cell::Cell::new(0usize));
                let calls_ref = model_calls.clone();
                let values: Map<String, J> = serde_json::from_value(json!({
                    "model": "faux/echo2",
                    "border": "thick",
                    "plugins.coldplug.mode": "boom",
                }))
                .unwrap();

                let err = set_with_service_caller(
                    &host.kernel,
                    &values,
                    false,
                    move |_service, _method, _value| {
                        let n = calls_ref.get() + 1;
                        calls_ref.set(n);
                        async move { if n == 1 { Ok(()) } else { Err(anyhow::anyhow!("rollback refused")) } }
                    },
                    |e: &anyhow::Error| e.to_string(),
                )
                .await
                .err()
                .expect("post-commit reload failure must return Err");

                match err {
                    SetError::ReloadFailed { data, .. } => {
                        assert_eq!(
                            *data,
                            ReloadFailedData {
                                kind: "reload_failed",
                                committed: CommittedOutcome::Keys(vec!["plugins.coldplug.mode".into()]),
                                plugins: vec!["coldplug".into()],
                                rolled_back: Some(vec!["border".into()]),
                                unconfirmed: Some(vec!["model".into()]),
                            }
                        );
                    }
                    SetError::InvalidArguments(m) => panic!("unexpected InvalidArguments: {m}"),
                    SetError::Internal(e) | SetError::Service(e) => panic!("unexpected error: {e:#}"),
                }

                // Wait: verify `border` actually rolled back while `coldplug.mode` stayed committed.
                assert_eq!(lua.load("return mare.o.border").eval::<String>().unwrap(), "rounded");
                assert_eq!(host.kernel.config()["plugins"]["coldplug"]["mode"], "boom");

                host.shutdown().await;
                match prev_home {
                    Some(v) => unsafe { std::env::set_var("MARE_HOME", v) },
                    None => unsafe { std::env::remove_var("MARE_HOME") },
                }
            })
            .await;
    }

    #[tokio::test]
    async fn precommit_refusal_surfaces_host_rollback_unconfirmed_keys() {
        tokio::task::LocalSet::new()
            .run_until(async {
                struct TempDir(std::path::PathBuf);
                impl Drop for TempDir {
                    fn drop(&mut self) {
                        let _ = std::fs::remove_dir_all(&self.0);
                    }
                }
                let dir = TempDir(std::env::temp_dir().join(format!("mare-opt-precommit-test-{}", std::process::id())));
                let _ = std::fs::remove_dir_all(&dir.0);
                let cfg_dir = dir.0.join("config");
                std::fs::create_dir_all(cfg_dir.join("plugins")).unwrap();
                std::fs::write(
                    cfg_dir.join("plugins/coldplug.lua"),
                    r#"return {
                        name = "coldplug",
                        config_schema = {
                            opaque_handle = { type = "string", sensitive = true, desc = "opaque" },
                            live_flag = { type = "boolean", default = true, apply = "live", desc = "live switch" },
                        },
                        apply = function(ctx)
                            ctx:on("option/apply", function(ev)
                                if ev.name == "plugins.coldplug.live_flag" and ev.value == false and not ev.restore then
                                    error("coldplug owner refused")
                                end
                            end)
                        end,
                    }"#,
                )
                .unwrap();
                std::fs::write(cfg_dir.join("init.lua"), "mare.setup { model = 'faux/echo', border = 'rounded' }\n")
                    .unwrap();
                let prev_home = std::env::var_os("MARE_HOME");
                unsafe { std::env::set_var("MARE_HOME", &dir.0) };

                let host = Host::new(HostOptions {
                    cwd: dir.0.clone(),
                    mode: mare_plugin::Mode::Print,
                    config: json!({}),
                    load_init: true,
                    project_trusted: false,
                    args: json!({ "no_session": true }),
                    no_user_plugins: false,
                })
                .await
                .unwrap();

                // 1. Service refusal with sensitive candidate secret + Host model rollback failure.
                let svc_secret = "precommit-svc-sentinel-91";
                let calls = std::rc::Rc::new(std::cell::Cell::new(0usize));
                let calls_ref = calls.clone();
                let values: Map<String, J> = serde_json::from_value(json!({
                    "model": "faux/echo2",
                    "effort": "high",
                    "plugins.coldplug.opaque_handle": svc_secret,
                }))
                .unwrap();

                let svc_err = set_with_service_caller(
                    &host.kernel,
                    &values,
                    false,
                    move |_service, _method, _value| {
                        let n = calls_ref.get() + 1;
                        calls_ref.set(n);
                        async move {
                            match n {
                                1 => Ok(()),
                                2 => Err(anyhow::anyhow!("effort rejected for {svc_secret}")),
                                _ => Err(anyhow::anyhow!("rollback refused")),
                            }
                        }
                    },
                    |e: &anyhow::Error| e.to_string(),
                )
                .await
                .err()
                .expect("service refusal with rollback failure must return Err");

                match svc_err {
                    SetError::InvalidArguments(msg) => {
                        assert!(!msg.contains(svc_secret), "sensitive candidate secret must not leak: {msg}");
                        assert!(msg.contains("effort rejected for [REDACTED]"), "expected sanitized reason: {msg}");
                        assert!(
                            msg.contains("rollback unconfirmed: model"),
                            "expected unconfirmed rollback key: {msg}"
                        );
                    }
                    SetError::ReloadFailed { message, .. } => {
                        panic!("expected InvalidArguments, got ReloadFailed: {message}")
                    }
                    SetError::Internal(e) | SetError::Service(e) => {
                        panic!("expected InvalidArguments with rollback unconfirmed details, got: {e:#}")
                    }
                }

                // 2. Owner `InvalidArguments` refusal (`plugins.coldplug.live_flag`) + Host model rollback failure.
                let calls2 = std::rc::Rc::new(std::cell::Cell::new(0usize));
                let calls2_ref = calls2.clone();
                let owner_values: Map<String, J> = serde_json::from_value(json!({
                    "model": "faux/echo2",
                    "plugins.coldplug.live_flag": false,
                }))
                .unwrap();
                let owner_err = set_with_service_caller(
                    &host.kernel,
                    &owner_values,
                    false,
                    move |_service, _method, _value| {
                        let n = calls2_ref.get() + 1;
                        calls2_ref.set(n);
                        async move { if n == 1 { Ok(()) } else { Err(anyhow::anyhow!("rollback refused")) } }
                    },
                    |e: &anyhow::Error| e.to_string(),
                )
                .await
                .err()
                .expect("owner refusal with rollback failure must return Err");
                match owner_err {
                    SetError::InvalidArguments(msg) => {
                        assert!(msg.contains("coldplug owner refused"), "expected owner refusal reason: {msg}");
                        assert!(msg.contains("rollback unconfirmed: model"), "expected unconfirmed key: {msg}");
                    }
                    SetError::ReloadFailed { message, .. } => {
                        panic!("expected InvalidArguments, got ReloadFailed: {message}")
                    }
                    SetError::Internal(e) | SetError::Service(e) => panic!("unexpected error: {e:#}"),
                }

                // 3. Uncompensated prior model (`old_model == None`) surfaced on pre-commit refusal.
                let llm_tbl = crate::ui_wait::service_table_for_kernel(&host.kernel, LLM_SERVICE_NAME).unwrap();
                llm_tbl
                    .set(
                        "current",
                        mare_shared::lua::reg::test_sync_fn(host.lua(), |_, ()| Ok(mlua::Value::Nil)).unwrap(),
                    )
                    .unwrap();
                let mut no_model_cfg = host.kernel.config();
                if let Some(obj) = no_model_cfg.as_object_mut() {
                    obj.remove("model");
                }
                host.kernel.set_config(no_model_cfg);
                host.lua().load("mare.config.model = nil").exec().unwrap();
                let uncomp_values: Map<String, J> = serde_json::from_value(json!({
                    "model": "faux/echo2",
                    "plugins.coldplug.live_flag": false,
                }))
                .unwrap();
                let uncomp_err = set_with_service_caller(
                    &host.kernel,
                    &uncomp_values,
                    false,
                    |_service, _method, _value| async { Ok(()) },
                    |e: &anyhow::Error| e.to_string(),
                )
                .await
                .err()
                .expect("owner refusal after uncompensated model set must return Err");
                match uncomp_err {
                    SetError::InvalidArguments(msg) => {
                        assert!(msg.contains("coldplug owner refused"), "{msg}");
                        assert!(msg.contains("uncompensated: model"), "expected uncompensated key: {msg}");
                    }
                    SetError::ReloadFailed { message, .. } => {
                        panic!("expected InvalidArguments, got ReloadFailed: {message}")
                    }
                    SetError::Internal(e) | SetError::Service(e) => panic!("unexpected error: {e:#}"),
                }

                // 4. `snapshot_model_effort_storage` fails closed when `mare.state.read()` returns `(nil, err)`
                //    or when `mare.state.read` itself is missing.
                host.lua().load(r#"mare.state.read = function() return nil, "corrupt state.json" end"#).exec().unwrap();
                let snap_err = snapshot_model_effort_storage(&host.kernel, "faux/echo")
                    .await
                    .err()
                    .expect("corrupt state.read must fail closed");
                assert!(snap_err.to_string().contains("state.read failed"), "{snap_err:#}");
                host.lua().load("mare.state.read = nil").exec().unwrap();
                let missing_err = snapshot_model_effort_storage(&host.kernel, "faux/echo")
                    .await
                    .err()
                    .expect("missing mare.state.read must fail closed");
                assert!(missing_err.to_string().contains("mare.state.read unavailable"), "{missing_err:#}");

                host.shutdown().await;
                match prev_home {
                    Some(v) => unsafe { std::env::set_var("MARE_HOME", v) },
                    None => unsafe { std::env::remove_var("MARE_HOME") },
                }
            })
            .await;
    }

    #[tokio::test]
    async fn numeric_runtime_options_validate_integers_and_non_negative_bounds() {
        tokio::task::LocalSet::new()
            .run_until(async {
                struct TempDir(std::path::PathBuf);
                impl Drop for TempDir {
                    fn drop(&mut self) {
                        let _ = std::fs::remove_dir_all(&self.0);
                    }
                }
                let dir = TempDir(std::env::temp_dir().join(format!("mare-opt-num-test-{}", std::process::id())));
                let _ = std::fs::remove_dir_all(&dir.0);
                std::fs::create_dir_all(dir.0.join("config")).unwrap();
                let prev_home = std::env::var_os("MARE_HOME");
                unsafe { std::env::set_var("MARE_HOME", &dir.0) };

                let host = Host::new(HostOptions {
                    cwd: dir.0.clone(),
                    mode: mare_plugin::Mode::Print,
                    config: json!({ "model": "faux/echo" }),
                    load_init: false,
                    project_trusted: false,
                    args: json!({ "no_session": true }),
                    no_user_plugins: false,
                })
                .await
                .unwrap();

                let check = |key: &str, val: J| {
                    let mut values = Map::new();
                    values.insert(key.to_owned(), val);
                    let k = host.kernel.clone();
                    async move {
                        set_with_service_caller(
                            &k,
                            &values,
                            true,
                            |_svc, _m, _v| async { Ok::<(), anyhow::Error>(()) },
                            |e| e.to_string(),
                        )
                        .await
                    }
                };

                for int_key in [
                    "watchdog_ms",
                    "lua_memory_mb",
                    "policy_timeout_ms",
                    "shutdown_grace_ms",
                    "stall_ms",
                    "slow_callback_table_rows",
                ] {
                    assert!(check(int_key, json!(-1)).await.is_err(), "{int_key} must reject -1");
                    assert!(check(int_key, json!(1.5)).await.is_err(), "{int_key} must reject fractional 1.5");
                    assert!(check(int_key, json!(1000.0)).await.is_err(), "{int_key} must reject float 1000.0");
                    assert!(check(int_key, json!(1e20)).await.is_err(), "{int_key} must reject huge float 1e20");
                    assert!(check(int_key, json!(1e30)).await.is_err(), "{int_key} must reject huge float 1e30");
                    assert!(check(int_key, json!(0)).await.is_ok(), "{int_key} must accept 0");
                    assert!(check(int_key, json!(i64::MAX)).await.is_ok(), "{int_key} must accept i64::MAX");
                }
                for num_key in ["slow_callback_ms", "slow_callback_record_ms"] {
                    assert!(check(num_key, json!(-1)).await.is_err(), "{num_key} must reject -1");
                    assert!(check(num_key, json!(0)).await.is_ok(), "{num_key} must accept 0");
                    assert!(check(num_key, json!(12.5)).await.is_ok(), "{num_key} must accept fractional 12.5");
                    assert!(check(num_key, json!(1e30)).await.is_ok(), "{num_key} must not have an arbitrary cap");
                }

                // Runtime consumers consume accepted integers without silent fallback/disable.
                let mut set_vals = Map::new();
                set_vals.insert("stall_ms".into(), json!(0));
                set_vals.insert("shutdown_grace_ms".into(), json!(2500));
                assert!(
                    set_with_service_caller(
                        &host.kernel,
                        &set_vals,
                        false,
                        |_svc, _m, _v| async { Ok::<(), anyhow::Error>(()) },
                        |e| e.to_string(),
                    )
                    .await
                    .is_ok()
                );
                assert_eq!(host.kernel.stall_threshold(), None, "stall_ms=0 disables stall threshold");
                assert_eq!(host.shutdown_grace(), std::time::Duration::from_millis(2500));

                let mut max_vals = Map::new();
                max_vals.insert("stall_ms".into(), json!(i64::MAX));
                assert!(
                    set_with_service_caller(
                        &host.kernel,
                        &max_vals,
                        false,
                        |_svc, _m, _v| async { Ok::<(), anyhow::Error>(()) },
                        |e| e.to_string(),
                    )
                    .await
                    .is_ok()
                );
                assert_eq!(
                    host.kernel.stall_threshold(),
                    Some(std::time::Duration::from_millis(i64::MAX as u64)),
                    "stall_ms=i64::MAX must remain enabled"
                );

                host.shutdown().await;
                match prev_home {
                    Some(v) => unsafe { std::env::set_var("MARE_HOME", v) },
                    None => unsafe { std::env::remove_var("MARE_HOME") },
                }
            })
            .await;
    }

    #[tokio::test]
    async fn refused_batch_preserves_option_provenance_runtime_base_and_change_notifications() {
        tokio::task::LocalSet::new()
            .run_until(async {
                struct TempDir(std::path::PathBuf);
                impl Drop for TempDir {
                    fn drop(&mut self) {
                        let _ = std::fs::remove_dir_all(&self.0);
                    }
                }
                let dir = TempDir(std::env::temp_dir().join(format!("mare-opt-prov-test-{}", std::process::id())));
                let _ = std::fs::remove_dir_all(&dir.0);
                let cfg_dir = dir.0.join("config");
                std::fs::create_dir_all(cfg_dir.join("plugins")).unwrap();
                std::fs::write(
                    cfg_dir.join("plugins/coldplug.lua"),
                    r#"return {
                        name = "coldplug",
                        config_schema = {
                            live_flag = { type = "boolean", default = true, apply = "live", desc = "live switch" },
                        },
                        apply = function(ctx)
                            ctx:on("option/apply", function(ev)
                                if ev.name == "plugins.coldplug.live_flag" and ev.value == false and not ev.restore then
                                    error("coldplug owner refused")
                                end
                            end)
                        end,
                    }"#,
                )
                .unwrap();
                std::fs::write(
                    cfg_dir.join("init.lua"),
                    "mare.setup { model = 'faux/echo', border = 'rounded', plugins = { timeout = 120 } }\n",
                )
                .unwrap();
                let prev_home = std::env::var_os("MARE_HOME");
                unsafe { std::env::set_var("MARE_HOME", &dir.0) };

                let host = Host::new(HostOptions {
                    cwd: dir.0.clone(),
                    mode: mare_plugin::Mode::Print,
                    config: json!({}),
                    load_init: true,
                    project_trusted: false,
                    args: json!({ "no_session": true }),
                    no_user_plugins: false,
                })
                .await
                .unwrap();

                let (_h, mut ev_cursor) = host.kernel.open_headless_cursor(std::sync::Arc::new(|name| {
                    (name == "option/changed")
                        .then_some(mare_kernel::HeadlessSelection { required: true, selected: true })
                }));

                let lua = host.lua();
                let prior_border_src: String = lua.load("return mare.config_sources().border.layer").eval().unwrap();
                let prior_timeout_src: String =
                    lua.load("return mare.config_sources()['plugins.timeout'].layer").eval().unwrap();
                assert_eq!(prior_border_src, "user");
                assert_eq!(prior_timeout_src, "user");
                assert!(
                    lua.load("return mare.config_sources().policy_timeout_ms == nil").eval::<bool>().unwrap(),
                    "policy_timeout_ms starts at default without source entry"
                );
                let prior_kernel_timeout = host.kernel.config().get("policy_timeout_ms").cloned();

                // Refused batch writing generic options (`border`, previously-unset `policy_timeout_ms`) +
                // manager option (`plugins.timeout`) + refusing plugin option (`plugins.coldplug.live_flag`).
                let values: Map<String, J> = serde_json::from_value(json!({
                    "border": "thick",
                    "policy_timeout_ms": 1234,
                    "plugins.timeout": 60,
                    "plugins.coldplug.live_flag": false,
                }))
                .unwrap();
                let err = set_with_service_caller(
                    &host.kernel,
                    &values,
                    false,
                    |_svc, _m, _v| async { Ok::<(), anyhow::Error>(()) },
                    |e| e.to_string(),
                )
                .await
                .err()
                .expect("refused batch must fail");
                match err {
                    SetError::InvalidArguments(_) => {}
                    SetError::ReloadFailed { message, .. } => panic!("unexpected ReloadFailed: {message}"),
                    SetError::Internal(e) | SetError::Service(e) => panic!("unexpected error: {e:#}"),
                }

                // Let any queued option/changed announcements flush.
                for _ in 0..8 {
                    tokio::task::yield_now().await;
                }
                while let Some(rec) = ev_cursor.try_recv() {
                    if let mare_kernel::HeadlessRecord::Event(ev) = rec.record {
                        panic!("refused pre-commit batch must not emit option/changed: {:?}", ev.payload);
                    }
                }

                // Provenance (`mare.config_sources`), `runtime_base`, `mare.o`, and `kernel.config()` must be intact.
                assert_eq!(lua.load("return mare.o.border").eval::<String>().unwrap(), "rounded");
                assert_eq!(lua.load("return mare.config_sources().border.layer").eval::<String>().unwrap(), "user");
                assert_eq!(lua.load("return mare.o.plugins.timeout").eval::<i64>().unwrap(), 120);
                assert_eq!(
                    lua.load("return mare.config_sources()['plugins.timeout'].layer").eval::<String>().unwrap(),
                    "user"
                );
                assert_eq!(lua.load("return mare.o.policy_timeout_ms").eval::<i64>().unwrap(), 30000);
                assert!(
                    lua.load("return mare.config_sources().policy_timeout_ms == nil").eval::<bool>().unwrap(),
                    "refused batch must not leave runtime source on policy_timeout_ms: {:?}",
                    lua.load("return mare.config_sources().policy_timeout_ms").eval::<mlua::Value>().unwrap()
                );
                assert_eq!(
                    host.kernel.config().get("policy_timeout_ms").cloned(),
                    prior_kernel_timeout,
                    "refused batch must not leave null or stale policy_timeout_ms in kernel.config()"
                );
                let state_tbl = mare_shared::lua::core::config::state(lua).unwrap();
                let runtime_base: mlua::Value = state_tbl.raw_get("runtime_base").unwrap();
                if let mlua::Value::Table(rb) = runtime_base {
                    for k in ["border", "policy_timeout_ms", "plugins"] {
                        let v: mlua::Value = rb.raw_get(k).unwrap();
                        assert!(v.is_nil(), "refused batch must not leave stale runtime_base[{k}] = {v:?}");
                    }
                }

                // Positive control: valid batch updates provenance/runtime_base and emits option/changed after commit.
                let ok_values: Map<String, J> = serde_json::from_value(json!({
                    "border": "thick",
                    "policy_timeout_ms": 1234,
                    "plugins.timeout": 60,
                }))
                .unwrap();
                assert!(
                    set_with_service_caller(
                        &host.kernel,
                        &ok_values,
                        false,
                        |_svc, _m, _v| async { Ok::<(), anyhow::Error>(()) },
                        |e| e.to_string(),
                    )
                    .await
                    .is_ok()
                );
                for _ in 0..8 {
                    tokio::task::yield_now().await;
                }
                let mut changed_names = Vec::new();
                while let Some(rec) = ev_cursor.try_recv() {
                    if let mare_kernel::HeadlessRecord::Event(ev) = rec.record
                        && let Some(name) = ev.payload.get("name").and_then(J::as_str)
                    {
                        changed_names.push(name.to_owned());
                    }
                }
                assert!(changed_names.contains(&"border".to_owned()), "{changed_names:?}");
                assert!(changed_names.contains(&"policy_timeout_ms".to_owned()), "{changed_names:?}");
                assert!(changed_names.contains(&"plugins".to_owned()), "{changed_names:?}");
                assert_eq!(lua.load("return mare.config_sources().border.layer").eval::<String>().unwrap(), "runtime");
                assert_eq!(
                    lua.load("return mare.config_sources().policy_timeout_ms.layer").eval::<String>().unwrap(),
                    "runtime"
                );
                assert_eq!(
                    lua.load("return mare.config_sources()['plugins.timeout'].layer").eval::<String>().unwrap(),
                    "runtime"
                );

                host.shutdown().await;
                match prev_home {
                    Some(v) => unsafe { std::env::set_var("MARE_HOME", v) },
                    None => unsafe { std::env::remove_var("MARE_HOME") },
                }
            })
            .await;
    }

    #[tokio::test]
    async fn concurrent_options_set_and_reentrant_mare_o_preserve_announcements() {
        tokio::task::LocalSet::new()
            .run_until(async {
                struct TempDir(std::path::PathBuf);
                impl Drop for TempDir {
                    fn drop(&mut self) {
                        let _ = std::fs::remove_dir_all(&self.0);
                    }
                }
                let dir = TempDir(std::env::temp_dir().join(format!("mare-opt-conc-test-{}", std::process::id())));
                let _ = std::fs::remove_dir_all(&dir.0);
                let cfg_dir = dir.0.join("config");
                std::fs::create_dir_all(cfg_dir.join("plugins")).unwrap();
                std::fs::write(
                    cfg_dir.join("plugins/coldplug.lua"),
                    r#"return {
                        name = "coldplug",
                        config_schema = {
                            live_flag = { type = "boolean", default = true, apply = "live", desc = "live switch" },
                        },
                        apply = function(ctx)
                            ctx:on("option/apply", function(ev)
                                if ev.name == "plugins.coldplug.live_flag" and ev.value == false and not ev.restore then
                                    error("coldplug owner refused")
                                end
                            end)
                        end,
                    }"#,
                )
                .unwrap();
                std::fs::write(cfg_dir.join("init.lua"), "mare.setup { model = 'faux/echo', border = 'rounded' }\n")
                    .unwrap();
                let prev_home = std::env::var_os("MARE_HOME");
                unsafe { std::env::set_var("MARE_HOME", &dir.0) };

                let host = Host::new(HostOptions {
                    cwd: dir.0.clone(),
                    mode: mare_plugin::Mode::Print,
                    config: json!({}),
                    load_init: true,
                    project_trusted: false,
                    args: json!({ "no_session": true }),
                    no_user_plugins: false,
                })
                .await
                .unwrap();

                let (_h, mut ev_cursor) = host.kernel.open_headless_cursor(std::sync::Arc::new(|name| {
                    (name == "option/changed")
                        .then_some(mare_kernel::HeadlessSelection { required: true, selected: true })
                }));

                // Batch A commits `model` + `border` + `plugins.timeout`, suspending inside `service_set`.
                let entered = std::rc::Rc::new(tokio::sync::Notify::new());
                let release = std::rc::Rc::new(tokio::sync::Notify::new());
                let entered_a = entered.clone();
                let release_a = release.clone();
                let k_a = host.kernel.clone();
                let batch_a = tokio::task::spawn_local(async move {
                    let values: Map<String, J> = serde_json::from_value(json!({
                        "model": "faux/echo2",
                        "border": "thick",
                        "plugins.timeout": 60,
                    }))
                    .unwrap();
                    set_with_service_caller(
                        &k_a,
                        &values,
                        false,
                        move |_svc, _m, _v| {
                            let entered = entered_a.clone();
                            let release = release_a.clone();
                            async move {
                                entered.notify_one();
                                release.notified().await;
                                Ok::<(), anyhow::Error>(())
                            }
                        },
                        |e| e.to_string(),
                    )
                    .await
                });

                entered.notified().await;

                // While Batch A is awaiting `service_set`:
                // 1) Re-entrant `mare.o` write must emit `option/changed` immediately (never stolen by Batch A).
                host.lua().load("mare.o.stall_ms = 5000").exec().unwrap();
                for _ in 0..8 {
                    tokio::task::yield_now().await;
                }
                let mut reentrant_names = Vec::new();
                while let Some(rec) = ev_cursor.try_recv() {
                    if let mare_kernel::HeadlessRecord::Event(ev) = rec.record
                        && let Some(name) = ev.payload.get("name").and_then(J::as_str)
                    {
                        reentrant_names.push(name.to_owned());
                    }
                }
                assert_eq!(reentrant_names, vec!["stall_ms"], "re-entrant mare.o write must not be deferred");

                // 2) Concurrent Batch B is spawned concurrently; `options_write_gate` serializes it behind Batch A
                //    until Batch A releases, after which Batch B fails cleanly and emits ZERO option/changed notices.
                let k_b = host.kernel.clone();
                let batch_b = tokio::task::spawn_local(async move {
                    let values_b: Map<String, J> = serde_json::from_value(json!({
                        "policy_timeout_ms": 2222,
                        "plugins.coldplug.live_flag": false,
                    }))
                    .unwrap();
                    set_with_service_caller(
                        &k_b,
                        &values_b,
                        false,
                        |_svc, _m, _v| async { Ok::<(), anyhow::Error>(()) },
                        |e| e.to_string(),
                    )
                    .await
                });
                tokio::task::yield_now().await;
                assert!(!batch_b.is_finished(), "Batch B must serialize behind Batch A's options_write_gate");

                release.notify_one();
                assert!(batch_a.await.unwrap().is_ok());
                assert!(batch_b.await.unwrap().is_err());

                for _ in 0..8 {
                    tokio::task::yield_now().await;
                }
                let mut batch_a_names = Vec::new();
                while let Some(rec) = ev_cursor.try_recv() {
                    if let mare_kernel::HeadlessRecord::Event(ev) = rec.record
                        && let Some(name) = ev.payload.get("name").and_then(J::as_str)
                    {
                        batch_a_names.push(name.to_owned());
                    }
                }
                assert!(batch_a_names.contains(&"border".to_owned()), "{batch_a_names:?}");
                assert!(batch_a_names.contains(&"plugins".to_owned()), "{batch_a_names:?}");
                assert!(
                    !batch_a_names.contains(&"policy_timeout_ms".to_owned()),
                    "rolled-back Batch B option must not emit: {batch_a_names:?}"
                );

                // 3) Same-task re-entrant `options.set` inside `service_set` must fail instead of deadlocking.
                let k_re = host.kernel.clone();
                let reentrant_vals: Map<String, J> = serde_json::from_value(json!({ "model": "faux/echo" })).unwrap();
                let nested_err = set_with_service_caller(
                    &host.kernel,
                    &reentrant_vals,
                    false,
                    move |_svc, _m, _v| {
                        let k_inner = k_re.clone();
                        async move {
                            let inner: Map<String, J> = serde_json::from_value(json!({ "border": "rounded" })).unwrap();
                            match set_with_service_caller(
                                &k_inner,
                                &inner,
                                false,
                                |_s, _m, _v| async { Ok::<(), anyhow::Error>(()) },
                                |e| e.to_string(),
                            )
                            .await
                            {
                                Err(SetError::InvalidArguments(msg)) => Err(anyhow::anyhow!(msg)),
                                _ => Ok(()),
                            }
                        }
                    },
                    |e| e.to_string(),
                )
                .await
                .err()
                .expect("same-task re-entrant options.set must refuse");
                match nested_err {
                    SetError::InvalidArguments(msg) => {
                        assert!(msg.contains("nested options.set is not permitted"), "{msg}");
                    }
                    SetError::Service(e) => {
                        let msg = e.to_string();
                        assert!(msg.contains("nested options.set is not permitted"), "{msg}");
                    }
                    SetError::ReloadFailed { message, .. } => panic!("unexpected ReloadFailed: {message}"),
                    SetError::Internal(e) => panic!("unexpected error: {e:#}"),
                }

                host.shutdown().await;
                match prev_home {
                    Some(v) => unsafe { std::env::set_var("MARE_HOME", v) },
                    None => unsafe { std::env::remove_var("MARE_HOME") },
                }
            })
            .await;
    }

    #[tokio::test]
    async fn mixed_manager_and_plugin_success_emits_fresh_top_level_plugins_payload() {
        tokio::task::LocalSet::new()
            .run_until(async {
                struct TempDir(std::path::PathBuf);
                impl Drop for TempDir {
                    fn drop(&mut self) {
                        let _ = std::fs::remove_dir_all(&self.0);
                    }
                }
                let dir = TempDir(std::env::temp_dir().join(format!("mare-opt-mixed-ok-{}", std::process::id())));
                let _ = std::fs::remove_dir_all(&dir.0);
                let cfg_dir = dir.0.join("config");
                std::fs::create_dir_all(cfg_dir.join("plugins")).unwrap();
                std::fs::write(
                    cfg_dir.join("plugins/coldplug.lua"),
                    r#"return {
                        name = "coldplug",
                        config_schema = {
                            live_str = { type = "string", default = "init", apply = "live", desc = "live str" },
                        },
                        apply = function() end,
                    }"#,
                )
                .unwrap();
                std::fs::write(cfg_dir.join("init.lua"), "mare.setup { model = 'faux/echo' }\n").unwrap();
                let prev_home = std::env::var_os("MARE_HOME");
                unsafe { std::env::set_var("MARE_HOME", &dir.0) };

                let host = Host::new(HostOptions {
                    cwd: dir.0.clone(),
                    mode: mare_plugin::Mode::Print,
                    config: json!({}),
                    load_init: true,
                    project_trusted: false,
                    args: json!({ "no_session": true }),
                    no_user_plugins: false,
                })
                .await
                .unwrap();

                let (_h, mut ev_cursor) = host.kernel.open_headless_cursor(std::sync::Arc::new(|name| {
                    (name == "option/changed")
                        .then_some(mare_kernel::HeadlessSelection { required: true, selected: true })
                }));

                let values: Map<String, J> = serde_json::from_value(json!({
                    "plugins.timeout": 42,
                    "plugins.coldplug.live_str": "fresh-plugin",
                }))
                .unwrap();
                assert!(
                    set_with_service_caller(
                        &host.kernel,
                        &values,
                        false,
                        |_svc, _m, _v| async { Ok::<(), anyhow::Error>(()) },
                        |e| e.to_string(),
                    )
                    .await
                    .is_ok()
                );
                for _ in 0..8 {
                    tokio::task::yield_now().await;
                }
                let mut leaf_val = None;
                let mut plugins_payload = None;
                while let Some(rec) = ev_cursor.try_recv() {
                    if let mare_kernel::HeadlessRecord::Event(ev) = rec.record {
                        match ev.payload.get("name").and_then(J::as_str) {
                            Some("plugins.coldplug.live_str") => leaf_val = ev.payload.get("value").cloned(),
                            Some("plugins") => plugins_payload = ev.payload.get("value").cloned(),
                            _ => {}
                        }
                    }
                }
                assert_eq!(leaf_val, Some(json!("fresh-plugin")));
                let plugins_obj = plugins_payload.expect("expected top-level plugins option/changed");
                assert_eq!(plugins_obj["timeout"], json!(42));
                assert_eq!(
                    plugins_obj["coldplug"]["live_str"],
                    json!("fresh-plugin"),
                    "top-level plugins announcement must reflect post-plugin_writes C.plugins: {plugins_obj}"
                );

                host.shutdown().await;
                match prev_home {
                    Some(v) => unsafe { std::env::set_var("MARE_HOME", v) },
                    None => unsafe { std::env::remove_var("MARE_HOME") },
                }
            })
            .await;
    }

    #[tokio::test]
    async fn superseded_lua_write_during_plugin_writes_keeps_newer_state_on_rollback() {
        tokio::task::LocalSet::new()
            .run_until(async {
                struct TempDir(std::path::PathBuf);
                impl Drop for TempDir {
                    fn drop(&mut self) {
                        let _ = std::fs::remove_dir_all(&self.0);
                    }
                }
                let dir = TempDir(std::env::temp_dir().join(format!("mare-opt-superseded-{}", std::process::id())));
                let _ = std::fs::remove_dir_all(&dir.0);
                let cfg_dir = dir.0.join("config");
                std::fs::create_dir_all(cfg_dir.join("plugins")).unwrap();
                std::fs::write(
                    cfg_dir.join("plugins/coldplug.lua"),
                    r#"return {
                        name = "coldplug",
                        config_schema = {
                            live_flag = { type = "boolean", default = true, apply = "live", desc = "live switch" },
                        },
                        apply = function(ctx)
                            ctx:on("option/apply", function(ev)
                                if ev.name == "plugins.coldplug.live_flag" and ev.value == false and not ev.restore then
                                    mare.o.border = "lua-newer"
                                    mare.o.terminal.color = "truecolor"
                                    mare.o.plugins.timeout = 45
                                    error("coldplug owner refused after lua write")
                                end
                            end)
                        end,
                    }"#,
                )
                .unwrap();
                std::fs::write(
                    cfg_dir.join("init.lua"),
                    "mare.setup { model = 'faux/echo', border = 'rounded', terminal = { color = 'auto' }, plugins = { timeout = 120 } }\n",
                )
                .unwrap();
                let prev_home = std::env::var_os("MARE_HOME");
                unsafe { std::env::set_var("MARE_HOME", &dir.0) };

                let host = Host::new(HostOptions {
                    cwd: dir.0.clone(),
                    mode: mare_plugin::Mode::Print,
                    config: json!({}),
                    load_init: true,
                    project_trusted: false,
                    args: json!({ "no_session": true }),
                    no_user_plugins: false,
                })
                .await
                .unwrap();

                let (_h, mut ev_cursor) = host.kernel.open_headless_cursor(std::sync::Arc::new(|name| {
                    (name == "option/changed")
                        .then_some(mare_kernel::HeadlessSelection { required: true, selected: true })
                }));

                let values: Map<String, J> = serde_json::from_value(json!({
                    "border": "batch-old",
                    "terminal": { "color": "256" },
                    "plugins.timeout": 60,
                    "plugins.coldplug.live_flag": false,
                }))
                .unwrap();
                let err = set_with_service_caller(
                    &host.kernel,
                    &values,
                    false,
                    |_svc, _m, _v| async { Ok::<(), anyhow::Error>(()) },
                    |e| e.to_string(),
                )
                .await
                .err()
                .expect("refused batch must error");
                match err {
                    SetError::InvalidArguments(msg) => {
                        assert!(msg.contains("rollback unconfirmed:"), "{msg}");
                        assert!(msg.contains("border"), "{msg}");
                        assert!(msg.contains("terminal"), "{msg}");
                        assert!(msg.contains("plugins.timeout"), "{msg}");
                    }
                    SetError::ReloadFailed { message, .. } => panic!("unexpected ReloadFailed: {message}"),
                    SetError::Internal(e) | SetError::Service(e) => panic!("unexpected error: {e:#}"),
                }

                for _ in 0..8 {
                    tokio::task::yield_now().await;
                }
                let mut border_vals = Vec::new();
                let mut terminal_colors = Vec::new();
                let mut timeout_vals = Vec::new();
                while let Some(rec) = ev_cursor.try_recv() {
                    if let mare_kernel::HeadlessRecord::Event(ev) = rec.record {
                        match ev.payload.get("name").and_then(J::as_str) {
                            Some("border") => {
                                border_vals.push(ev.payload["value"].as_str().unwrap_or_default().to_owned());
                            }
                            Some("terminal") => {
                                terminal_colors
                                    .push(ev.payload["value"]["color"].as_str().unwrap_or_default().to_owned());
                            }
                            Some("plugins") => {
                                timeout_vals.push(ev.payload["value"]["timeout"].as_i64().unwrap_or(-1));
                            }
                            _ => {}
                        }
                    }
                }
                // Only Lua's newer writes must have been emitted (never Batch A's stale `batch-old` / `256` / `60`).
                assert_eq!(border_vals, vec!["lua-newer"]);
                assert_eq!(terminal_colors, vec!["truecolor"]);
                assert_eq!(timeout_vals, vec![45]);

                let lua = host.lua();
                assert_eq!(lua.load("return mare.o.border").eval::<String>().unwrap(), "lua-newer");
                assert_eq!(lua.load("return mare.o.terminal.color").eval::<String>().unwrap(), "truecolor");
                assert_eq!(lua.load("return mare.o.plugins.timeout").eval::<i64>().unwrap(), 45);
                assert_eq!(host.kernel.config()["border"], json!("lua-newer"));
                assert_eq!(host.kernel.config()["terminal"]["color"], json!("truecolor"));
                assert_eq!(host.kernel.config()["plugins"]["timeout"], json!(45));

                host.shutdown().await;
                match prev_home {
                    Some(v) => unsafe { std::env::set_var("MARE_HOME", v) },
                    None => unsafe { std::env::remove_var("MARE_HOME") },
                }
            })
            .await;
    }

    #[tokio::test]
    async fn pre_init_invocation_only_numeric_options_enforce_integer_domain() {
        tokio::task::LocalSet::new()
            .run_until(async {
                struct TempDir(std::path::PathBuf);
                impl Drop for TempDir {
                    fn drop(&mut self) {
                        let _ = std::fs::remove_dir_all(&self.0);
                    }
                }
                struct EnvGuard(&'static str, Option<std::ffi::OsString>);
                impl Drop for EnvGuard {
                    fn drop(&mut self) {
                        match self.1.take() {
                            Some(v) => unsafe { std::env::set_var(self.0, v) },
                            None => unsafe { std::env::remove_var(self.0) },
                        }
                    }
                }
                let dir = TempDir(std::env::temp_dir().join(format!("mare-opt-preinit-{}", std::process::id())));
                let _ = std::fs::remove_dir_all(&dir.0);
                std::fs::create_dir_all(dir.0.join("config")).unwrap();
                let _g_home = EnvGuard("MARE_HOME", std::env::var_os("MARE_HOME"));
                let _g_wd = EnvGuard("MARE_WATCHDOG_MS", std::env::var_os("MARE_WATCHDOG_MS"));
                let _g_mem = EnvGuard("MARE_LUA_MEMORY_MB", std::env::var_os("MARE_LUA_MEMORY_MB"));
                unsafe { std::env::set_var("MARE_HOME", &dir.0) };

                // 1. Valid CLI/HostOptions.config `0` applied before init.lua.
                unsafe {
                    std::env::remove_var("MARE_WATCHDOG_MS");
                    std::env::remove_var("MARE_LUA_MEMORY_MB");
                }
                let host_ok = Host::new(HostOptions {
                    cwd: dir.0.clone(),
                    mode: mare_plugin::Mode::Print,
                    config: json!({ "model": "faux/echo", "watchdog_ms": 0, "lua_memory_mb": 0 }),
                    load_init: false,
                    project_trusted: false,
                    args: json!({ "no_session": true }),
                    no_user_plugins: false,
                })
                .await
                .unwrap();
                assert_eq!(host_ok.kernel.config()["watchdog_ms"], json!(0));
                assert_eq!(host_ok.kernel.config()["lua_memory_mb"], json!(0));
                let w_ok: Vec<String> = host_ok.lua().load("return mare.config_warnings()").eval().unwrap();
                assert!(w_ok.is_empty(), "{w_ok:?}");
                host_ok.shutdown().await;

                // 2. Invalid non-integer / negative / > i64::MAX values via HostOptions.config and env vars
                //    must fall back cleanly pre-init and emit config warnings.
                unsafe {
                    std::env::set_var("MARE_WATCHDOG_MS", "18446744073709551615");
                    std::env::set_var("MARE_LUA_MEMORY_MB", "-5");
                }
                let host_bad = Host::new(HostOptions {
                    cwd: dir.0.clone(),
                    mode: mare_plugin::Mode::Print,
                    config: json!({ "model": "faux/echo", "watchdog_ms": 1000.0, "lua_memory_mb": 1e20 }),
                    load_init: false,
                    project_trusted: false,
                    args: json!({ "no_session": true }),
                    no_user_plugins: false,
                })
                .await
                .unwrap();
                let w_bad: Vec<String> = host_bad.lua().load("return mare.config_warnings()").eval().unwrap();
                assert!(w_bad.iter().any(|w| w.contains("watchdog_ms")), "expected watchdog_ms warning: {w_bad:?}");
                assert!(w_bad.iter().any(|w| w.contains("lua_memory_mb")), "expected lua_memory_mb warning: {w_bad:?}");
                host_bad.shutdown().await;
            })
            .await;
    }

    #[tokio::test]
    async fn nested_options_set_via_spawn_inside_mixed_batch_refuses_and_post_batch_spawn_succeeds() {
        tokio::task::LocalSet::new()
            .run_until(async {
                struct TempDir(std::path::PathBuf);
                impl Drop for TempDir {
                    fn drop(&mut self) {
                        let _ = std::fs::remove_dir_all(&self.0);
                    }
                }
                let dir = TempDir(std::env::temp_dir().join(format!("mare-opt-spawn-nested-{}", std::process::id())));
                let _ = std::fs::remove_dir_all(&dir.0);
                let cfg_dir = dir.0.join("config");
                std::fs::create_dir_all(cfg_dir.join("plugins")).unwrap();
                std::fs::write(
                    cfg_dir.join("plugins/coldplug.lua"),
                    r#"return {
                        name = "coldplug",
                        inject = { "options" },
                        config_schema = {
                            live_flag = { type = "boolean", default = true, apply = "live", desc = "live switch" },
                        },
                        apply = function(ctx)
                            ctx:on("option/apply", function(ev)
                                if ev.name == "plugins.coldplug.live_flag" and ev.value == false and not ev.restore then
                                    local ok1, err1 = pcall(function()
                                        return ctx.options:set({ border = "direct-nested" })
                                    end)
                                    local h_in = mare.task.spawn(function()
                                        return pcall(function()
                                            return ctx.options:set({ border = "spawn-nested" })
                                        end)
                                    end)
                                    local ok2, err2 = h_in:wait()
                                    mare._nested_results = { ok1 = ok1, err1 = tostring(err1), ok2 = ok2, err2 = tostring(err2) }
                                    mare._after_handle = mare.task.spawn(function()
                                        while not mare._release_after do
                                            mare.task.sleep(5)
                                        end
                                        return pcall(function()
                                            return ctx.options:set({ border = "after-batch" })
                                        end)
                                    end)
                                end
                            end)
                        end,
                    }"#,
                )
                .unwrap();
                std::fs::write(
                    cfg_dir.join("init.lua"),
                    "mare.setup { model = 'faux/echo', border = 'rounded' }\n",
                )
                .unwrap();
                let prev_home = std::env::var_os("MARE_HOME");
                unsafe { std::env::set_var("MARE_HOME", &dir.0) };

                let host = Host::new(HostOptions {
                    cwd: dir.0.clone(),
                    mode: mare_plugin::Mode::Print,
                    config: json!({}),
                    load_init: true,
                    project_trusted: false,
                    args: json!({ "no_session": true }),
                    no_user_plugins: false,
                })
                .await
                .unwrap();

                let values: Map<String, J> = serde_json::from_value(json!({
                    "border": "batch-ok",
                    "plugins.coldplug.live_flag": false,
                }))
                .unwrap();
                match set_with_service_caller(
                    &host.kernel,
                    &values,
                    false,
                    |_svc, _m, _v| async { Ok::<(), anyhow::Error>(()) },
                    |e| e.to_string(),
                )
                .await
                {
                    Ok(_) => {}
                    Err(SetError::InvalidArguments(msg)) => panic!("outer mixed batch failed: {msg}"),
                    Err(SetError::ReloadFailed { message, .. }) => panic!("unexpected ReloadFailed: {message}"),
                    Err(SetError::Internal(e) | SetError::Service(e)) => panic!("unexpected error: {e:#}"),
                }

                let (ok1, err1, ok2, err2): (bool, String, bool, String) = host
                    .lua()
                    .load("return mare._nested_results.ok1, mare._nested_results.err1, mare._nested_results.ok2, mare._nested_results.err2")
                    .eval()
                    .unwrap();
                assert!(!ok1, "direct nested ctx.options:set must fail");
                assert!(err1.contains("nested options.set is not permitted"), "{err1}");
                assert!(!ok2, "spawned nested ctx.options:set during batch must fail");
                assert!(err2.contains("nested options.set is not permitted"), "{err2}");

                let (after_ok, after_err): (bool, Value) = host
                    .lua()
                    .load("mare._release_after = true; local ok, err = mare._after_handle:wait(); return ok, err")
                    .eval_async()
                    .await
                    .unwrap();
                assert!(after_ok, "post-batch spawned ctx.options:set must succeed: {after_err:?}");
                assert_eq!(host.kernel.config()["border"], json!("after-batch"));

                host.shutdown().await;
                match prev_home {
                    Some(v) => unsafe { std::env::set_var("MARE_HOME", v) },
                    None => unsafe { std::env::remove_var("MARE_HOME") },
                }
            })
            .await;
    }

    #[tokio::test]
    async fn rollback_preserves_concurrent_plugins_runtime_base_and_clear_supersession() {
        tokio::task::LocalSet::new()
            .run_until(async {
                struct TempDir(std::path::PathBuf);
                impl Drop for TempDir {
                    fn drop(&mut self) {
                        let _ = std::fs::remove_dir_all(&self.0);
                    }
                }
                let dir = TempDir(std::env::temp_dir().join(format!("mare-opt-rb-plugins-{}", std::process::id())));
                let _ = std::fs::remove_dir_all(&dir.0);
                let cfg_dir = dir.0.join("config");
                std::fs::create_dir_all(cfg_dir.join("plugins")).unwrap();
                std::fs::write(
                    cfg_dir.join("plugins/coldplug.lua"),
                    r#"return {
                        name = "coldplug",
                        config_schema = {
                            live_flag = { type = "boolean", default = true, apply = "live", desc = "live switch" },
                        },
                        apply = function(ctx)
                            ctx:on("option/apply", function(ev)
                                if ev.name == "plugins.coldplug.live_flag" and ev.value == false and not ev.restore then
                                    if mare._mode == "concurrency" then
                                        mare.o.plugins.concurrency = 4
                                        error("refuse after concurrent plugins.concurrency write")
                                    elseif mare._mode == "clear" then
                                        mare.config_clear("plugins")
                                        error("refuse after concurrent config_clear")
                                    end
                                end
                            end)
                        end,
                    }"#,
                )
                .unwrap();
                std::fs::write(
                    cfg_dir.join("init.lua"),
                    "mare.setup { model = 'faux/echo', plugins = { timeout = 120, concurrency = 2 } }\n",
                )
                .unwrap();
                let prev_home = std::env::var_os("MARE_HOME");
                unsafe { std::env::set_var("MARE_HOME", &dir.0) };

                let host = Host::new(HostOptions {
                    cwd: dir.0.clone(),
                    mode: mare_plugin::Mode::Print,
                    config: json!({}),
                    load_init: true,
                    project_trusted: false,
                    args: json!({ "no_session": true }),
                    no_user_plugins: false,
                })
                .await
                .unwrap();

                // 1) Concurrent write to a sibling key (`mare.o.plugins.concurrency = 4`) while
                //    `runtime_base.plugins` was initially `nil`: rollback of `plugins.timeout` must
                //    succeed, `concurrency` must remain `4`, and `runtime_base.plugins` must stay intact
                //    so a subsequent `mare.config_clear("plugins")` reverts `concurrency` back to `2`.
                host.lua().load("mare._mode = 'concurrency'").exec().unwrap();
                let values_a: Map<String, J> = serde_json::from_value(json!({
                    "plugins.timeout": 60,
                    "plugins.coldplug.live_flag": false,
                }))
                .unwrap();
                let err_a = set_with_service_caller(
                    &host.kernel,
                    &values_a,
                    false,
                    |_svc, _m, _v| async { Ok::<(), anyhow::Error>(()) },
                    |e| e.to_string(),
                )
                .await
                .err()
                .expect("batch A must fail");
                match err_a {
                    SetError::InvalidArguments(msg) => {
                        assert!(!msg.contains("rollback unconfirmed:"), "timeout rollback was confirmed: {msg}");
                    }
                    SetError::ReloadFailed { message, .. } => panic!("unexpected ReloadFailed: {message}"),
                    SetError::Internal(e) | SetError::Service(e) => panic!("unexpected error: {e:#}"),
                }
                assert_eq!(host.lua().load("return mare.o.plugins.timeout").eval::<i64>().unwrap(), 120);
                assert_eq!(host.lua().load("return mare.o.plugins.concurrency").eval::<i64>().unwrap(), 4);

                host.lua().load("mare.config_clear('plugins')").exec().unwrap();
                assert_eq!(host.lua().load("return mare.o.plugins.concurrency").eval::<i64>().unwrap(), 2);

                // 2) `mare.config_clear("plugins")` inside `plugin_writes` supersedes an in-flight
                //    `plugins.timeout` write, so rollback must NOT restore the stale pre-batch `99`.
                host.lua().load("mare.o.plugins.timeout = 99; mare._mode = 'clear'").exec().unwrap();
                let values_b: Map<String, J> = serde_json::from_value(json!({
                    "plugins.timeout": 60,
                    "plugins.coldplug.live_flag": false,
                }))
                .unwrap();
                let err_b = set_with_service_caller(
                    &host.kernel,
                    &values_b,
                    false,
                    |_svc, _m, _v| async { Ok::<(), anyhow::Error>(()) },
                    |e| e.to_string(),
                )
                .await
                .err()
                .expect("batch B must fail");
                match err_b {
                    SetError::InvalidArguments(msg) => {
                        assert!(msg.contains("rollback unconfirmed:"), "{msg}");
                        assert!(msg.contains("plugins.timeout"), "{msg}");
                    }
                    SetError::ReloadFailed { message, .. } => panic!("unexpected ReloadFailed: {message}"),
                    SetError::Internal(e) | SetError::Service(e) => panic!("unexpected error: {e:#}"),
                }
                assert_eq!(host.lua().load("return mare.o.plugins.timeout").eval::<i64>().unwrap(), 120);

                host.shutdown().await;
                match prev_home {
                    Some(v) => unsafe { std::env::set_var("MARE_HOME", v) },
                    None => unsafe { std::env::remove_var("MARE_HOME") },
                }
            })
            .await;
    }

    #[tokio::test]
    async fn succeeding_mixed_batch_skips_stale_announcement_for_superseded_core_option() {
        tokio::task::LocalSet::new()
            .run_until(async {
                struct TempDir(std::path::PathBuf);
                impl Drop for TempDir {
                    fn drop(&mut self) {
                        let _ = std::fs::remove_dir_all(&self.0);
                    }
                }
                let dir = TempDir(std::env::temp_dir().join(format!("mare-opt-superseded-ok-{}", std::process::id())));
                let _ = std::fs::remove_dir_all(&dir.0);
                let cfg_dir = dir.0.join("config");
                std::fs::create_dir_all(cfg_dir.join("plugins")).unwrap();
                std::fs::write(
                    cfg_dir.join("plugins/coldplug.lua"),
                    r#"return {
                        name = "coldplug",
                        config_schema = {
                            live_flag = { type = "boolean", default = true, apply = "live", desc = "live switch" },
                        },
                        apply = function(ctx)
                            ctx:on("option/apply", function(ev)
                                if ev.name == "plugins.coldplug.live_flag" and ev.value == false and not ev.restore then
                                    mare.o.border = "lua-newer"
                                end
                            end)
                        end,
                    }"#,
                )
                .unwrap();
                std::fs::write(cfg_dir.join("init.lua"), "mare.setup { model = 'faux/echo', border = 'rounded' }\n")
                    .unwrap();
                let prev_home = std::env::var_os("MARE_HOME");
                unsafe { std::env::set_var("MARE_HOME", &dir.0) };

                let host = Host::new(HostOptions {
                    cwd: dir.0.clone(),
                    mode: mare_plugin::Mode::Print,
                    config: json!({}),
                    load_init: true,
                    project_trusted: false,
                    args: json!({ "no_session": true }),
                    no_user_plugins: false,
                })
                .await
                .unwrap();

                let (_h, mut ev_cursor) = host.kernel.open_headless_cursor(std::sync::Arc::new(|name| {
                    (name == "option/changed")
                        .then_some(mare_kernel::HeadlessSelection { required: true, selected: true })
                }));

                let values: Map<String, J> = serde_json::from_value(json!({
                    "border": "batch-ok",
                    "plugins.coldplug.live_flag": false,
                }))
                .unwrap();
                assert!(
                    set_with_service_caller(
                        &host.kernel,
                        &values,
                        false,
                        |_svc, _m, _v| async { Ok::<(), anyhow::Error>(()) },
                        |e| e.to_string(),
                    )
                    .await
                    .is_ok(),
                    "mixed batch must succeed"
                );

                for _ in 0..8 {
                    tokio::task::yield_now().await;
                }
                let mut border_vals = Vec::new();
                while let Some(rec) = ev_cursor.try_recv() {
                    if let mare_kernel::HeadlessRecord::Event(ev) = rec.record
                        && ev.payload.get("name").and_then(J::as_str) == Some("border")
                    {
                        border_vals.push(ev.payload["value"].as_str().unwrap_or_default().to_owned());
                    }
                }
                assert_eq!(border_vals, vec!["lua-newer"]);
                assert_eq!(host.kernel.config()["border"], json!("lua-newer"));

                host.shutdown().await;
                match prev_home {
                    Some(v) => unsafe { std::env::set_var("MARE_HOME", v) },
                    None => unsafe { std::env::remove_var("MARE_HOME") },
                }
            })
            .await;
    }

    #[tokio::test]
    async fn pure_plugin_config_run_inside_worker_refuses_core_options_set_and_avoids_gate_deadlock() {
        tokio::task::LocalSet::new()
            .run_until(async {
                struct TempDir(std::path::PathBuf);
                impl Drop for TempDir {
                    fn drop(&mut self) {
                        let _ = std::fs::remove_dir_all(&self.0);
                    }
                }
                let dir = TempDir(std::env::temp_dir().join(format!("mare-opt-cfgtxn-{}", std::process::id())));
                let _ = std::fs::remove_dir_all(&dir.0);
                let cfg_dir = dir.0.join("config");
                std::fs::create_dir_all(cfg_dir.join("plugins")).unwrap();
                std::fs::write(
                    cfg_dir.join("plugins/coldplug.lua"),
                    r#"return {
                        name = "coldplug",
                        inject = { "options" },
                        config_schema = {
                            live_flag = { type = "boolean", default = true, apply = "live", desc = "live switch" },
                        },
                        apply = function(ctx)
                            ctx:on("option/apply", function(ev)
                                if mare._probe_apply and ev.name == "plugins.coldplug.live_flag" and ev.value == false and not ev.restore then
                                    mare._probe_apply = false
                                    mare._entered = true
                                    while not mare._release do
                                        mare.task.sleep(5)
                                    end
                                    local ok1, err1 = pcall(function()
                                        return ctx.options:set({ border = "direct-in-apply" })
                                    end)
                                    local h_in = mare.task.spawn(function()
                                        return pcall(function()
                                            return ctx.options:set({ border = "spawn-in-apply" })
                                        end)
                                    end)
                                    local ok2, err2 = h_in:wait()
                                    mare._pure_apply_results = {
                                        ok1 = ok1,
                                        err1 = tostring(err1),
                                        ok2 = ok2,
                                        err2 = tostring(err2),
                                    }
                                    mare._after_handle = mare.task.spawn(function()
                                        while not mare._release_after do
                                            mare.task.sleep(5)
                                        end
                                        return pcall(function()
                                            return ctx.options:set({ border = "after-write" })
                                        end)
                                    end)
                                end
                            end)
                            ctx:on("option/changed", function(ev)
                                if mare._test_changed_set and ev.name == "plugins.coldplug.live_flag" then
                                    mare._test_changed_set = false
                                    local ok3, err3 = pcall(function()
                                        return ctx.options:set({ border = "from-changed" })
                                    end)
                                    mare._changed_result = { ok = ok3, err = tostring(err3) }
                                end
                            end)
                        end,
                    }"#,
                )
                .unwrap();
                std::fs::write(
                    cfg_dir.join("init.lua"),
                    "mare.setup { model = 'faux/echo', border = 'rounded' }\n",
                )
                .unwrap();
                let prev_home = std::env::var_os("MARE_HOME");
                unsafe { std::env::set_var("MARE_HOME", &dir.0) };

                let host = Host::new(HostOptions {
                    cwd: dir.0.clone(),
                    mode: mare_plugin::Mode::Print,
                    config: json!({}),
                    load_init: true,
                    project_trusted: false,
                    args: json!({ "no_session": true }),
                    no_user_plugins: false,
                })
                .await
                .unwrap();

                host.lua().load("mare._probe_apply = true; mare._test_changed_set = true").exec().unwrap();

                // Batch B: pure `plugin_writes` inside `start_worker` (`touches_core_or_llm == false`).
                let k_b = host.kernel.clone();
                let batch_b = tokio::task::spawn_local(async move {
                    let values_b: Map<String, J> =
                        serde_json::from_value(json!({ "plugins.coldplug.live_flag": false })).unwrap();
                    set_with_service_caller(
                        &k_b,
                        &values_b,
                        false,
                        |_svc, _m, _v| async { Ok::<(), anyhow::Error>(()) },
                        |e| e.to_string(),
                    )
                    .await
                });

                let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
                loop {
                    if host.lua().load("return mare._entered == true").eval::<bool>().unwrap() {
                        break;
                    }
                    assert!(tokio::time::Instant::now() < deadline, "Batch B must enter option/apply");
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }

                // Batch A: mixed batch acquiring `options_write_gate` and queuing behind Batch B in `config_submit`.
                let k_a = host.kernel.clone();
                let batch_a = tokio::task::spawn_local(async move {
                    let values_a: Map<String, J> = serde_json::from_value(json!({
                        "border": "mixed-a",
                        "plugins.coldplug.live_flag": true,
                    }))
                    .unwrap();
                    set_with_service_caller(
                        &k_a,
                        &values_a,
                        false,
                        |_svc, _m, _v| async { Ok::<(), anyhow::Error>(()) },
                        |e| e.to_string(),
                    )
                    .await
                });
                tokio::task::yield_now().await;
                assert!(!batch_a.is_finished(), "Batch A must be queued behind Batch B in config_submit");

                // Release Batch B: its re-entrant core `options.set` calls must refuse immediately without
                // deadlocking against Batch A's `options_write_gate`.
                host.lua().load("mare._release = true").exec().unwrap();

                let res_b = tokio::time::timeout(std::time::Duration::from_secs(5), batch_b)
                    .await
                    .expect("Batch B must finish without gate deadlock")
                    .unwrap();
                assert!(res_b.is_ok(), "Batch B must finish cleanly");
                let res_a = tokio::time::timeout(std::time::Duration::from_secs(5), batch_a)
                    .await
                    .expect("Batch A must finish without gate deadlock")
                    .unwrap();
                assert!(res_a.is_ok(), "Batch A must commit cleanly");

                let (ok1, err1, ok2, err2): (bool, String, bool, String) = host
                    .lua()
                    .load("return mare._pure_apply_results.ok1, mare._pure_apply_results.err1, mare._pure_apply_results.ok2, mare._pure_apply_results.err2")
                    .eval()
                    .unwrap();
                assert!(!ok1, "direct core options.set inside pure-plugin option/apply must fail");
                assert!(
                    err1.contains("options.set inside option/apply of an active config write is not permitted"),
                    "{err1}"
                );
                assert!(!ok2, "spawned core options.set inside pure-plugin option/apply must fail");
                assert!(
                    err2.contains("options.set inside option/apply of an active config write is not permitted"),
                    "{err2}"
                );

                // `option/changed` callback (`announce`) is NOT inside `config_run`, so `options.set` succeeds.
                let changed_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
                loop {
                    if host.lua().load("return mare._changed_result ~= nil").eval::<bool>().unwrap() {
                        break;
                    }
                    assert!(tokio::time::Instant::now() < changed_deadline, "option/changed callback must run");
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
                let (changed_ok, changed_err): (bool, String) =
                    host.lua().load("return mare._changed_result.ok, mare._changed_result.err").eval().unwrap();
                assert!(changed_ok, "option/changed options.set must succeed: {changed_err}");

                // Detached task spawned during `option/apply` runs cleanly after `config_run` exits.
                let (after_ok, after_err): (bool, Value) = host
                    .lua()
                    .load("mare._release_after = true; return mare._after_handle:wait()")
                    .eval_async()
                    .await
                    .unwrap();
                assert!(after_ok, "post-write spawned options.set must succeed: {after_err:?}");
                assert_eq!(host.kernel.config()["border"], json!("after-write"));

                host.shutdown().await;
                match prev_home {
                    Some(v) => unsafe { std::env::set_var("MARE_HOME", v) },
                    None => unsafe { std::env::remove_var("MARE_HOME") },
                }
            })
            .await;
    }

    #[tokio::test]
    async fn concurrent_whole_plugins_and_manager_subfield_writes_supersede_rollback() {
        tokio::task::LocalSet::new()
            .run_until(async {
                struct TempDir(std::path::PathBuf);
                impl Drop for TempDir {
                    fn drop(&mut self) {
                        let _ = std::fs::remove_dir_all(&self.0);
                    }
                }
                let dir = TempDir(std::env::temp_dir().join(format!("mare-opt-plugins-root-{}", std::process::id())));
                let _ = std::fs::remove_dir_all(&dir.0);
                let cfg_dir = dir.0.join("config");
                std::fs::create_dir_all(cfg_dir.join("plugins")).unwrap();
                std::fs::write(
                    cfg_dir.join("plugins/coldplug.lua"),
                    r#"return {
                        name = "coldplug",
                        config_schema = {
                            live_flag = { type = "boolean", default = true, apply = "live", desc = "live switch" },
                        },
                        apply = function(ctx)
                            ctx:on("option/apply", function(ev)
                                if ev.name == "plugins.coldplug.live_flag" and ev.value == false and not ev.restore then
                                    if mare._mode == "subfield" then
                                        mare.o.plugins.sources[1] = "concurrent/repo"
                                        error("refuse after nested plugins.sources write")
                                    elseif mare._mode == "whole" then
                                        mare.o.plugins = { timeout = 99 }
                                        error("refuse after whole plugins write")
                                    end
                                end
                            end)
                        end,
                    }"#,
                )
                .unwrap();
                std::fs::write(
                    cfg_dir.join("init.lua"),
                    "mare.setup { model = 'faux/echo', plugins = { timeout = 120, sources = { 'base/repo' } } }\n",
                )
                .unwrap();
                let prev_home = std::env::var_os("MARE_HOME");
                unsafe { std::env::set_var("MARE_HOME", &dir.0) };

                let host = Host::new(HostOptions {
                    cwd: dir.0.clone(),
                    mode: mare_plugin::Mode::Print,
                    config: json!({}),
                    load_init: true,
                    project_trusted: false,
                    args: json!({ "no_session": true }),
                    no_user_plugins: false,
                })
                .await
                .unwrap();

                // 1. Nested table-valued manager subfield write: `mare.o.plugins.sources[1] = ...`
                //    must bump `write_seq["plugins.sources"]` so rollback does not clobber it.
                host.lua().load("mare._mode = 'subfield'").exec().unwrap();
                let values_sub: Map<String, J> = serde_json::from_value(json!({
                    "plugins.sources": ["batch/repo"],
                    "plugins.coldplug.live_flag": false,
                }))
                .unwrap();
                let err_sub = set_with_service_caller(
                    &host.kernel,
                    &values_sub,
                    false,
                    |_svc, _m, _v| async { Ok::<(), anyhow::Error>(()) },
                    |e| e.to_string(),
                )
                .await
                .err()
                .expect("subfield batch must fail");
                match err_sub {
                    SetError::InvalidArguments(msg) => {
                        assert!(msg.contains("rollback unconfirmed:"), "{msg}");
                        assert!(msg.contains("plugins.sources"), "{msg}");
                    }
                    SetError::ReloadFailed { message, .. } => panic!("unexpected ReloadFailed: {message}"),
                    SetError::Internal(e) | SetError::Service(e) => panic!("unexpected error: {e:#}"),
                }
                assert_eq!(
                    host.lua().load("return mare.o.plugins.sources[1]").eval::<String>().unwrap(),
                    "concurrent/repo"
                );
                assert_eq!(host.kernel.config()["plugins"]["sources"], json!(["concurrent/repo"]));

                // 2. Whole-root `mare.o.plugins = { timeout = 99 }` must bump every manager `plugins.<k>`
                //    write_seq so rollback of `plugins.timeout` does not clobber it.
                host.lua().load("mare._mode = 'whole'").exec().unwrap();
                let values_whole: Map<String, J> = serde_json::from_value(json!({
                    "plugins.timeout": 60,
                    "plugins.coldplug.live_flag": false,
                }))
                .unwrap();
                let err_whole = set_with_service_caller(
                    &host.kernel,
                    &values_whole,
                    false,
                    |_svc, _m, _v| async { Ok::<(), anyhow::Error>(()) },
                    |e| e.to_string(),
                )
                .await
                .err()
                .expect("whole batch must fail");
                match err_whole {
                    SetError::InvalidArguments(msg) => {
                        assert!(msg.contains("rollback unconfirmed:"), "{msg}");
                        assert!(msg.contains("plugins.timeout"), "{msg}");
                    }
                    SetError::ReloadFailed { message, .. } => panic!("unexpected ReloadFailed: {message}"),
                    SetError::Internal(e) | SetError::Service(e) => panic!("unexpected error: {e:#}"),
                }
                assert_eq!(host.lua().load("return mare.o.plugins.timeout").eval::<i64>().unwrap(), 99);
                assert_eq!(host.kernel.config()["plugins"]["timeout"], json!(99));

                host.shutdown().await;
                match prev_home {
                    Some(v) => unsafe { std::env::set_var("MARE_HOME", v) },
                    None => unsafe { std::env::remove_var("MARE_HOME") },
                }
            })
            .await;
    }
}
